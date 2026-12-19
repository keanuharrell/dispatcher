//! The secret store `quarry` uses: the kernel's keychain and environment
//! stores, with Quarry's names (items `quarry:<workspace id>` /
//! `connections/<name>`, variables `QUARRY_SECRET_*`).
//!
//! `QUARRY_SECRETS` picks the store: `keychain` (default; then
//! `QUARRY_SECRET_*` variables), `env` (variables only) or `memory`
//! (nothing persists; tests).

use std::sync::Arc;

use quarry_core::secrets::EnvSecretStore;
use quarry_daemon::QUARRY;
use windlass_core::secrets::{MemorySecretStore, SecretStore};
use windlass_keychain::{KeychainSecretStore, secret_chain};

/// Picks the store: see the module docs.
pub const SECRETS_ENV: &str = "QUARRY_SECRETS";

/// The secret store for this process.
pub fn secret_store() -> Arc<dyn SecretStore> {
    let env: Arc<dyn SecretStore> = Arc::new(EnvSecretStore::new());
    match std::env::var(SECRETS_ENV).ok().as_deref() {
        Some("memory") => Arc::new(MemorySecretStore::new()),
        Some("env") => env,
        _ => match KeychainSecretStore::platform(QUARRY.keychain_service) {
            Ok(keychain) => Arc::new(secret_chain(Ok(keychain), env, EnvSecretStore::PREFIX)),
            Err(e) => {
                eprintln!(
                    "quarry: the OS keychain is unavailable ({e}); passwords come only from \
                     QUARRY_SECRET_* variables"
                );
                env
            }
        },
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use keyring_core::Entry;
    use windlass_core::secrets::{Secret, SecretKey};

    use super::*;

    /// Passwords stay where earlier builds put them.
    #[test]
    fn keychain_items_keep_their_names() {
        let mock: Arc<keyring_core::CredentialStore> = keyring_core::mock::Store::new().unwrap();
        let store = KeychainSecretStore::with_store(QUARRY.keychain_service, Arc::clone(&mock));
        let key = SecretKey::new("ws-1", "connections", "app");
        store.set(&key, &Secret::new("pw")).unwrap();
        let item = Entry::new_in_store(&mock, "quarry:ws-1", "connections/app").unwrap();
        assert_eq!(item.get_password().unwrap(), "pw");
    }
}
