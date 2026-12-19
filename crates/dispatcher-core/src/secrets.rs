//! Secret values and where they are stored (ARCHITECTURE.md §5, Secrets).
//!
//! Workspace files only declare secret *names*; values come from a
//! [`SecretStore`]. The stores and types are the Windlass kernel's
//! ([`windlass_core::secrets`]); Dispatcher adds its names: keychain service
//! `dispatcher:<workspace_id>` ([`SecretKeyExt::service`]) and the
//! `DISPATCHER_SECRET_*` variables ([`EnvSecretStore`],
//! [`CallerSecretEnvExt`]). Core ships platform-free stores:
//! [`MemorySecretStore`] (tests, embedded use), [`EnvSecretStore`] (CI) and
//! [`ChainSecretStore`]. The host adds the OS keychain store (through
//! `keyring-core`) in front of the env store.

use std::collections::HashMap;
use std::sync::Arc;

pub use windlass_core::secrets::{
    CallerSecretEnv, ChainSecretStore, MemorySecretStore, Secret, SecretError, SecretKey,
    SecretStore,
};

/// The app part of Dispatcher's keychain service names.
pub const KEYCHAIN_APP: &str = "dispatcher";

/// Dispatcher's keychain naming for a [`SecretKey`].
pub trait SecretKeyExt {
    /// Keychain service: `dispatcher:<workspace_id>`.
    fn service(&self) -> String;
}

impl SecretKeyExt for SecretKey {
    fn service(&self) -> String {
        self.service_in(KEYCHAIN_APP)
    }
}

/// The `DISPATCHER_SECRET_*` variables as a [`CallerSecretEnv`], forwarded
/// with a call to the daemon so a secret resolves the same with or without
/// one (ARCHITECTURE.md §5, "Secret environment variables").
pub trait CallerSecretEnvExt: Sized {
    /// The `DISPATCHER_SECRET_*` variables of this process.
    fn from_process_env() -> Self;

    /// The `DISPATCHER_SECRET_*` entries of `vars`; others are ignored.
    fn from_vars<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>;

    /// An [`EnvSecretStore`] reading these variables.
    fn store(&self) -> EnvSecretStore;

    /// Only the `DISPATCHER_SECRET_*` entries. Apply it to whatever comes
    /// off the wire (the registry applies it again before a handler).
    fn dispatcher_only(self) -> Self;
}

impl CallerSecretEnvExt for CallerSecretEnv {
    fn from_process_env() -> Self {
        Self::from_process_env_with_prefix(EnvSecretStore::PREFIX)
    }

    fn from_vars<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self::with_prefix(EnvSecretStore::PREFIX, vars)
    }

    fn dispatcher_only(mut self) -> Self {
        self.retain_prefix(EnvSecretStore::PREFIX);
        self
    }

    fn store(&self) -> EnvSecretStore {
        EnvSecretStore::from_vars(
            self.iter()
                .map(|(k, v)| (k.to_owned(), v.expose().to_owned())),
        )
    }
}

/// Reads secrets from environment variables, for CI where there is no
/// keychain. Read-only.
///
/// The variable is `DISPATCHER_SECRET_<NAME>`, where `NAME` is the secret
/// name uppercased with every non-alphanumeric character replaced by `_`
/// (`api-key` reads `DISPATCHER_SECRET_API_KEY`). The workspace and
/// environment are not part of the variable name: CI runs one environment.
#[derive(Debug, Default)]
pub struct EnvSecretStore {
    /// `None` reads the process environment.
    fixed: Option<HashMap<String, String>>,
}

impl EnvSecretStore {
    /// Prefix of the variables this store reads.
    pub const PREFIX: &'static str = "DISPATCHER_SECRET_";

    /// Reads the process environment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the given variables instead of the process environment (tests).
    pub fn from_vars<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            fixed: Some(
                vars.into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
            ),
        }
    }

    /// The variable that holds the secret `name`.
    pub fn var_name(name: &str) -> String {
        let suffix: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("{}{suffix}", Self::PREFIX)
    }
}

impl SecretStore for EnvSecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        let var = Self::var_name(&key.name);
        let value = match &self.fixed {
            Some(vars) => vars.get(&var).cloned(),
            None => std::env::var(&var).ok(),
        };
        // An empty variable usually means an unconfigured CI secret: report
        // it missing rather than send an empty credential.
        Ok(value.filter(|v| !v.is_empty()).map(Secret::from))
    }

    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::ReadOnly {
            store: "environment",
        })
    }

    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::ReadOnly {
            store: "environment",
        })
    }

    fn is_writable(&self) -> bool {
        false
    }

    fn kind(&self) -> &'static str {
        "environment variable"
    }

    fn scoped_to_caller(&self, env: &CallerSecretEnv) -> Option<Arc<dyn SecretStore>> {
        Some(Arc::new(env.store()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> SecretKey {
        SecretKey::new("ws", "dev", name)
    }

    #[test]
    fn secret_is_redacted() {
        let s = Secret::new("hunter2");
        assert_eq!(format!("{s}"), "••••");
        assert_eq!(format!("{s:?}"), "Secret(••••)");
        assert_eq!(s.expose(), "hunter2");
    }

    #[test]
    fn keychain_mapping() {
        let k = SecretKey::new("6f1c", "dev", "token");
        assert_eq!(k.service(), "dispatcher:6f1c");
        assert_eq!(k.account(), "dev/token");
    }

    #[test]
    fn memory_store_round_trips() {
        let store = MemorySecretStore::new();
        assert_eq!(store.get(&key("a")).unwrap(), None);
        store.set(&key("a"), &Secret::new("1")).unwrap();
        assert_eq!(store.get(&key("a")).unwrap(), Some(Secret::new("1")));
        // Scoped by environment.
        assert_eq!(store.get(&SecretKey::new("ws", "prod", "a")).unwrap(), None);
        store.delete(&key("a")).unwrap();
        store.delete(&key("a")).unwrap();
        assert_eq!(store.get(&key("a")).unwrap(), None);
    }

    #[test]
    fn env_store_maps_names_and_is_read_only() {
        assert_eq!(
            EnvSecretStore::var_name("api-key.v2"),
            "DISPATCHER_SECRET_API_KEY_V2"
        );
        assert_eq!(EnvSecretStore::var_name("tökén"), "DISPATCHER_SECRET_T_K_N");
        let store = EnvSecretStore::from_vars([("DISPATCHER_SECRET_API_KEY", "k")]);
        assert_eq!(store.get(&key("api_key")).unwrap(), Some(Secret::new("k")));
        assert_eq!(store.get(&key("api-key")).unwrap(), Some(Secret::new("k")));
        assert_eq!(store.get(&key("other")).unwrap(), None);
        let empty = EnvSecretStore::from_vars([("DISPATCHER_SECRET_TOKEN", "")]);
        assert_eq!(empty.get(&key("token")).unwrap(), None);
        assert!(matches!(
            store.set(&key("x"), &Secret::new("v")),
            Err(SecretError::ReadOnly { .. })
        ));
        assert!(store.delete(&key("x")).is_err());
    }

    #[test]
    fn chain_reads_first_hit_and_writes_first_writable() {
        let env: Arc<dyn SecretStore> = Arc::new(EnvSecretStore::from_vars([
            ("DISPATCHER_SECRET_A", "from-env"),
            ("DISPATCHER_SECRET_B", "env-b"),
        ]));
        let mem = Arc::new(MemorySecretStore::new().with(key("a"), "from-mem"));
        let chain = ChainSecretStore::new(vec![env.clone(), mem.clone()]);
        assert_eq!(chain.get(&key("a")).unwrap(), Some(Secret::new("from-env")));
        assert_eq!(chain.get(&key("b")).unwrap(), Some(Secret::new("env-b")));
        assert_eq!(chain.get(&key("c")).unwrap(), None);

        chain.set(&key("c"), &Secret::new("new")).unwrap();
        assert_eq!(mem.get(&key("c")).unwrap(), Some(Secret::new("new")));
        chain.delete(&key("c")).unwrap();
        assert_eq!(mem.get(&key("c")).unwrap(), None);

        assert_eq!(
            chain.locate(&key("a")).unwrap(),
            Some("environment variable")
        );
        assert_eq!(chain.locate(&key("c")).unwrap(), None);
        mem.set(&key("m"), &Secret::new("x")).unwrap();
        assert_eq!(chain.locate(&key("m")).unwrap(), Some("memory"));

        let read_only = ChainSecretStore::new(vec![env]);
        assert!(!read_only.is_writable());
        assert_eq!(
            read_only.set(&key("c"), &Secret::new("x")),
            Err(SecretError::NoWritableStore)
        );
    }

    #[test]
    fn caller_env_replaces_the_process_environment() {
        let daemon: Arc<dyn SecretStore> = Arc::new(EnvSecretStore::from_vars([
            ("DISPATCHER_SECRET_TOKEN", "daemon"),
            ("DISPATCHER_SECRET_ONLY_DAEMON", "d"),
        ]));
        let mem: Arc<dyn SecretStore> =
            Arc::new(MemorySecretStore::new().with(key("kept"), "from-mem"));
        let chain = ChainSecretStore::new(vec![mem, daemon]);
        let caller =
            CallerSecretEnv::from_vars([("DISPATCHER_SECRET_TOKEN", "caller"), ("PATH", "/bin")]);
        assert_eq!(
            caller.names().collect::<Vec<_>>(),
            ["DISPATCHER_SECRET_TOKEN"]
        );
        let scoped = chain.scoped_to_caller(&caller).unwrap();
        assert_eq!(
            scoped.get(&key("token")).unwrap(),
            Some(Secret::new("caller"))
        );
        // The daemon's own variables are gone, other stores stay.
        assert_eq!(scoped.get(&key("only_daemon")).unwrap(), None);
        assert_eq!(
            scoped.get(&key("kept")).unwrap(),
            Some(Secret::new("from-mem"))
        );
        // Stores that don't read the environment are unaffected.
        assert!(MemorySecretStore::new().scoped_to_caller(&caller).is_none());
    }

    #[test]
    fn caller_env_hides_values() {
        let caller = CallerSecretEnv::from_vars([("DISPATCHER_SECRET_TOKEN", "hunter2")]);
        let debug = format!("{caller:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("DISPATCHER_SECRET_TOKEN"), "{debug}");
        let json = serde_json::to_value(&caller).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "DISPATCHER_SECRET_TOKEN": "hunter2" })
        );
        let back: CallerSecretEnv = serde_json::from_value(json).unwrap();
        assert_eq!(back, caller);
    }
}
