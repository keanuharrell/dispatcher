//! The OS keychain as a [`SecretStore`] (ARCHITECTURE.md §5, Secrets): the
//! kernel's store ([`windlass_keychain`]) with Dispatcher's names.
//!
//! Entries use service `dispatcher:<workspace_id>` and account
//! `<environment>/<name>` ([`SecretKey::service_in`], [`SecretKey::account`]),
//! the service prefix being [`DISPATCHER`]'s `keychain_service`.
//!
//! [`SecretStore`]: dispatcher_core::secrets::SecretStore
//! [`SecretKey::service_in`]: dispatcher_core::secrets::SecretKey::service_in
//! [`SecretKey::account`]: dispatcher_core::secrets::SecretKey::account

use std::sync::{Arc, OnceLock};

use dispatcher_core::secrets::{ChainSecretStore, EnvSecretStore, SecretError};
use dispatcher_protocol::DISPATCHER;
use keyring_core::CredentialStore;
pub use windlass_keychain::KeychainSecretStore;

/// A keychain store with Dispatcher's service names over `store`
/// (`keyring_core::mock::Store` in tests).
pub fn keychain_with_store(store: Arc<CredentialStore>) -> KeychainSecretStore {
    KeychainSecretStore::with_store(DISPATCHER.keychain_service, store)
}

/// Dispatcher's entries in the OS keychain of the current platform.
///
/// Opened once per process: every store and check after the first reuses
/// the result (a failing D-Bus connection is not retried per command).
pub fn platform_keychain() -> Result<KeychainSecretStore, SecretError> {
    static PLATFORM: OnceLock<Result<KeychainSecretStore, SecretError>> = OnceLock::new();
    PLATFORM
        .get_or_init(|| KeychainSecretStore::platform(DISPATCHER.keychain_service))
        .clone()
}

/// Why the OS keychain can't be used in this process, or `None` if it can.
/// For a status line: the stores themselves never warn (see
/// [`secret_chain`]).
pub fn keychain_unavailable() -> Option<SecretError> {
    platform_keychain().err()
}

/// The default store: the OS keychain, then `DISPATCHER_SECRET_*` env vars.
///
/// If the keychain can't be initialized, logs it at debug level (not a
/// warning: see [`keychain_unavailable`] for status screens) and returns an
/// env-only (read-only) chain instead; it never fails or panics.
pub fn default_secret_store() -> ChainSecretStore {
    secret_chain(platform_keychain(), EnvSecretStore::new())
}

/// `[keychain, env]`, or `[env]` if `keychain` is an error.
/// [`default_secret_store`] with the pieces injectable, for tests.
pub fn secret_chain(
    keychain: Result<KeychainSecretStore, SecretError>,
    env: EnvSecretStore,
) -> ChainSecretStore {
    windlass_keychain::secret_chain(keychain, Arc::new(env), EnvSecretStore::PREFIX)
}
