//! The OS keychain as a `SecretStore`, and the store `quarry` uses.
//!
//! A copy of dispatcher-host's `KeychainSecretStore`, which Quarry can't use
//! (it may depend only on the kernel), with one change: entries are named
//! `quarry:<workspace id>` / `connections/<name>`, where the kernel's
//! `SecretKey::service()` would say `dispatcher:<workspace id>`.
//!
//! `QUARRY_SECRETS` picks the store: `keychain` (default; then
//! `QUARRY_PASSWORD_*` variables), `env` (variables only) or `memory`
//! (nothing persists; tests).

use std::fmt;
use std::sync::Arc;

use dispatcher_core::secrets::{
    ChainSecretStore, MemorySecretStore, Secret, SecretError, SecretKey, SecretStore,
};
use keyring_core::{CredentialStore, Entry, Error as KeyringError};
use quarry_core::secrets::EnvPasswords;
use tokio::runtime::{Handle, RuntimeFlavor};

/// Picks the store: see the module docs.
pub const SECRETS_ENV: &str = "QUARRY_SECRETS";

/// The secret store for this process.
pub fn secret_store() -> Arc<dyn SecretStore> {
    let env: Arc<dyn SecretStore> = Arc::new(EnvPasswords::new());
    match std::env::var(SECRETS_ENV).ok().as_deref() {
        Some("memory") => Arc::new(MemorySecretStore::new()),
        Some("env") => env,
        _ => match KeychainStore::platform() {
            Ok(keychain) => Arc::new(ChainSecretStore::new(vec![Arc::new(keychain), env])),
            Err(e) => {
                eprintln!(
                    "quarry: the OS keychain is unavailable ({e}); passwords come only from \
                     QUARRY_PASSWORD_* variables"
                );
                env
            }
        },
    }
}

#[derive(Clone)]
pub struct KeychainStore {
    store: Arc<CredentialStore>,
}

impl KeychainStore {
    pub fn platform() -> Result<Self, SecretError> {
        blocking(platform_store)
            .map(|store| Self { store })
            .map_err(|e| backend("cannot open the OS keychain", &e))
    }

    fn entry(&self, key: &SecretKey) -> Result<Entry, SecretError> {
        let service = format!("quarry:{}", key.workspace_id);
        Entry::new_in_store(&self.store, &service, &key.account())
            .map_err(|e| backend("invalid keychain entry", &e))
    }
}

impl fmt::Debug for KeychainStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeychainStore")
            .field("vendor", &self.store.vendor())
            .finish()
    }
}

impl SecretStore for KeychainStore {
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

/// Only `Display`: keyring encoding errors carry raw bytes in `Debug`.
fn backend(context: &str, error: &KeyringError) -> SecretError {
    SecretError::Backend(format!("{context}: {error}"))
}

/// Blocking keychain work without breaking the caller's runtime (see
/// dispatcher-host's `keychain::blocking`).
fn blocking<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    match Handle::try_current().map(|h| h.runtime_flavor()) {
        Ok(RuntimeFlavor::MultiThread) => tokio::task::block_in_place(f),
        Ok(_) => std::thread::scope(|scope| match scope.spawn(f).join() {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }),
        Err(_) => f(),
    }
}
