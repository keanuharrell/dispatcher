//! Quarry's secret stores are the kernel's, named for Quarry.
//!
//! - [`EnvSecretStore`]: `QUARRY_SECRET_<CONNECTION>` (the connection name
//!   uppercased, every other character `_`; empty counts as unset).
//!   Read-only, for CI and tests. Through a daemon, the client's own
//!   `QUARRY_SECRET_*` variables replace the daemon's.
//! - The OS keychain (`windlass-keychain`, in `quarry-cli`): items
//!   `quarry:<workspace id>` / `connections/<name>`.

use crate::product::Quarry;

/// Passwords from `QUARRY_SECRET_*` variables.
pub type EnvSecretStore = windlass_core::secrets::EnvSecretStore<Quarry>;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windlass_core::secrets::{SecretKey, SecretStore};

    use super::*;
    use crate::workspace::PASSWORD_SCOPE;

    #[test]
    fn variables_are_named_as_before() {
        assert_eq!(EnvSecretStore::PREFIX, "QUARRY_SECRET_");
        assert_eq!(
            EnvSecretStore::var_name("my-db.eu"),
            "QUARRY_SECRET_MY_DB_EU"
        );
        let store =
            EnvSecretStore::from_vars([("QUARRY_SECRET_APP", "pw"), ("QUARRY_SECRET_E", "")]);
        let key = |name: &str| SecretKey::new("ws", PASSWORD_SCOPE, name);
        assert_eq!(store.get(&key("app")).unwrap().unwrap().expose(), "pw");
        assert!(store.get(&key("e")).unwrap().is_none(), "empty is unset");
        assert!(!store.is_writable());
    }
}
