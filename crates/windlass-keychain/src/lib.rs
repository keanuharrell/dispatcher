//! The OS keychain as a Windlass [`SecretStore`].
//!
//! Built on `keyring-core` 1.x with one platform store per OS:
//! - macOS: `apple-native-keyring-store` (login keychain)
//! - Linux: `zbus-secret-service-keyring-store` (Secret Service over D-Bus)
//! - Windows: `windows-native-keyring-store` (Credential Manager)
//!
//! [`KeychainSecretStore`] holds its credential store explicitly and never
//! touches `keyring_core`'s process-wide default store, so tests inject
//! `keyring_core::mock::Store` with [`KeychainSecretStore::with_store`].
//!
//! Entries use service `<service>:<workspace_id>` and account
//! `<scope>/<name>` ([`SecretKey::service_in`], [`SecretKey::account`]),
//! where `<service>` is the product's keychain service (its identity's
//! `keychain_service`).
//!
//! This is its own crate so that `windlass-core` stays free of OS
//! dependencies.

use std::fmt;
use std::sync::Arc;

use keyring_core::{CredentialStore, Entry, Error as KeyringError};
use tokio::runtime::{Handle, RuntimeFlavor};
use windlass_core::secrets::{ChainSecretStore, Secret, SecretError, SecretKey, SecretStore};

/// A [`SecretStore`] backed by a `keyring-core` credential store: the OS
/// keychain in production, `keyring_core::mock::Store` in tests.
///
/// Every call may block (a D-Bus round trip, a keychain unlock prompt), so
/// it runs through [`blocking`]: on a multi-threaded tokio worker it uses
/// `block_in_place`, which also keeps the Linux store's own nested tokio
/// runtime from panicking.
#[derive(Clone)]
pub struct KeychainSecretStore {
    service: &'static str,
    store: Arc<CredentialStore>,
}

impl KeychainSecretStore {
    /// Files entries under `<service>:<workspace_id>` in `store`, e.g.
    /// `keyring_core::mock::Store::new()?`.
    pub fn with_store(service: &'static str, store: Arc<CredentialStore>) -> Self {
        Self { service, store }
    }

    /// The OS keychain of the current platform, filing entries under
    /// `<service>:<workspace_id>`. Fails if the platform store can't be
    /// initialized (for example, no D-Bus Secret Service on a headless
    /// Linux machine) or the OS has no supported keychain.
    pub fn platform(service: &'static str) -> Result<Self, SecretError> {
        blocking(platform_store)
            .map(|store| Self::with_store(service, store))
            .map_err(|e| backend("cannot open the OS keychain", &e))
    }

    /// The service prefix of this store's entries.
    pub fn service(&self) -> &'static str {
        self.service
    }

    fn entry(&self, key: &SecretKey) -> Result<Entry, SecretError> {
        Entry::new_in_store(&self.store, &key.service_in(self.service), &key.account())
            .map_err(|e| backend("invalid keychain entry", &e))
    }
}

impl fmt::Debug for KeychainSecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeychainSecretStore")
            .field("vendor", &self.store.vendor())
            .finish()
    }
}

impl SecretStore for KeychainSecretStore {
    fn kind(&self) -> &'static str {
        "keychain"
    }

    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        let entry = self.entry(key)?;
        match blocking(|| entry.get_password()) {
            Ok(value) => Ok(Some(Secret::new(value))),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(e) => Err(backend("cannot read from the keychain", &e)),
        }
    }

    /// Finds the item without reading its password.
    fn contains(&self, key: &SecretKey) -> Result<bool, SecretError> {
        let entry = self.entry(key)?;
        match blocking(|| entry.get_credential()) {
            Ok(_) => Ok(true),
            Err(KeyringError::NoEntry) => Ok(false),
            Err(e) => Err(backend("cannot read from the keychain", &e)),
        }
    }

    fn set(&self, key: &SecretKey, value: &Secret) -> Result<(), SecretError> {
        let entry = self.entry(key)?;
        blocking(|| entry.set_password(value.expose()))
            .map_err(|e| backend("cannot write to the keychain", &e))
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        let entry = self.entry(key)?;
        match blocking(|| entry.delete_credential()) {
            Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
            Err(e) => Err(backend("cannot delete from the keychain", &e)),
        }
    }
}

/// `[keychain, env]`, or `[env]` if `keychain` is an error: the usual store
/// of a product, with the pieces injectable for tests. `env` is the
/// product's environment store
/// ([`EnvSecretStore`](windlass_core::secrets::EnvSecretStore)), whose
/// variables start with `env_prefix`.
///
/// A missing keychain is normal on a headless machine (no D-Bus Secret
/// Service, a container), so it is logged at debug level only, with the
/// platform's error; it is not a warning on every command. Products tell the
/// user where it matters: a status screen (check the keychain result
/// themselves), and the error of a write, which fails with
/// [`SecretError::NoWritableStore`].
///
/// Never fails or panics: without a keychain, secrets are read-only.
pub fn secret_chain(
    keychain: Result<KeychainSecretStore, SecretError>,
    env: Arc<dyn SecretStore>,
    env_prefix: &str,
) -> ChainSecretStore {
    match keychain {
        Ok(keychain) => {
            tracing::debug!(store = ?keychain, "using the OS keychain for secrets");
            ChainSecretStore::new(vec![Arc::new(keychain), env])
        }
        Err(error) => {
            tracing::debug!(
                %error,
                "OS keychain unavailable; secrets come only from {env_prefix}* \
                 environment variables and cannot be saved"
            );
            ChainSecretStore::new(vec![env])
        }
    }
}

/// The current platform's credential store.
fn platform_store() -> keyring_core::Result<Arc<CredentialStore>> {
    #[cfg(target_os = "macos")]
    {
        let store: Arc<CredentialStore> = apple_native_keyring_store::keychain::Store::new()?;
        Ok(store)
    }
    #[cfg(target_os = "linux")]
    {
        let store: Arc<CredentialStore> = zbus_secret_service_keyring_store::Store::new()?;
        Ok(store)
    }
    #[cfg(target_os = "windows")]
    {
        let store: Arc<CredentialStore> = windows_native_keyring_store::Store::new()?;
        Ok(store)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(KeyringError::NotSupportedByStore(
            "no OS keychain is supported on this platform".into(),
        ))
    }
}

/// Maps a keyring error to [`SecretError::Backend`]. Encoding errors carry
/// the raw secret bytes in `Debug`, so only `Display` is used, and it never
/// includes them.
fn backend(context: &str, error: &KeyringError) -> SecretError {
    SecretError::Backend(format!("{context}: {error}"))
}

/// Runs blocking keychain work without stalling or breaking the caller's
/// tokio runtime, if any:
/// - multi-threaded runtime: `block_in_place` (the worker hands its other
///   tasks off first, and the closure runs outside the runtime context);
/// - current-thread runtime: a scoped thread, since `block_in_place` would
///   panic there and the Linux store must not run inside a runtime;
/// - no runtime: directly.
pub fn blocking<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        Ok(_) => std::thread::scope(|scope| match scope.spawn(f).join() {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }),
        Err(_) => f(),
    }
}
