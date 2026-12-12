//! Secret values and where they are stored (ARCHITECTURE.md §5, Secrets).
//!
//! Workspace files only declare secret *names*; values come from a
//! [`SecretStore`]. Core ships platform-free stores: [`MemorySecretStore`]
//! (tests, embedded use), [`EnvSecretStore`] (CI) and [`ChainSecretStore`].
//! The host adds the OS keychain store (through `keyring-core`) in front of
//! the env store.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

/// A secret value. `Debug` and `Display` print `••••`; call
/// [`Secret::expose`] to get the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps a value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret value. Never log or display it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(••••)")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("••••")
    }
}

/// Identifies one secret value.
///
/// In the OS keychain it maps to service `dispatcher:<workspace_id>` and
/// account `<environment>/<name>` (see [`SecretKey::service`] and
/// [`SecretKey::account`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SecretKey {
    /// The workspace id from `dispatcher.toml`.
    pub workspace_id: String,
    /// The environment key (file stem), such as `dev`.
    pub environment: String,
    /// The secret's name as declared in the environment's `[secrets]`.
    pub name: String,
}

impl SecretKey {
    /// A key for a secret of one environment of one workspace.
    pub fn new(
        workspace_id: impl Into<String>,
        environment: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            environment: environment.into(),
            name: name.into(),
        }
    }

    /// Keychain service: `dispatcher:<workspace_id>`.
    pub fn service(&self) -> String {
        format!("dispatcher:{}", self.workspace_id)
    }

    /// Keychain account: `<environment>/<name>`.
    pub fn account(&self) -> String {
        format!("{}/{}", self.environment, self.name)
    }
}

/// Errors from a [`SecretStore`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    /// The store can't be written to (for example, environment variables).
    #[error("the {store} secret store is read-only")]
    ReadOnly {
        /// Which store.
        store: &'static str,
    },
    /// A chain has no writable store.
    #[error("no writable secret store is configured")]
    NoWritableStore,
    /// The backing store failed (keychain locked, access denied, ...). The
    /// message never contains a secret value.
    #[error("secret store error: {0}")]
    Backend(String),
}

/// Where secret values live. Implementations must never log values.
pub trait SecretStore: Send + Sync + fmt::Debug {
    /// The value for `key`, or `None` if none is stored.
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError>;

    /// Stores (or replaces) the value for `key`.
    fn set(&self, key: &SecretKey, value: &Secret) -> Result<(), SecretError>;

    /// Removes the value for `key`. Removing a missing value is not an error.
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError>;

    /// Whether a value is stored for `key`. Stores that can tell without
    /// reading the value (the OS keychain) override this, so a status
    /// screen never pulls secrets into memory.
    fn contains(&self, key: &SecretKey) -> Result<bool, SecretError> {
        Ok(self.get(key)?.is_some())
    }

    /// Whether `set` and `delete` can succeed. [`ChainSecretStore`] writes to
    /// the first writable store.
    fn is_writable(&self) -> bool {
        true
    }

    /// What this store is, for people: `keychain`, `environment variable`,
    /// `memory`. Shown by `secret.list` as where a value comes from.
    fn kind(&self) -> &'static str {
        "store"
    }

    /// Which store holds a value for `key` ([`kind`](Self::kind)), or `None`
    /// if none does. Like [`contains`](Self::contains), it never needs to
    /// read the value where the store can tell without.
    fn locate(&self, key: &SecretKey) -> Result<Option<&'static str>, SecretError> {
        Ok(self.contains(key)?.then(|| self.kind()))
    }

    /// This store as seen by one call whose client forwarded its own
    /// `DISPATCHER_SECRET_*` variables (ARCHITECTURE.md §5, "Secret
    /// environment variables"): `Some` replacement when the store reads the
    /// process environment, `None` when it is unaffected. A daemon serves
    /// many shells, so the caller's variables replace the daemon's own.
    fn scoped_to_caller(&self, _env: &CallerSecretEnv) -> Option<Arc<dyn SecretStore>> {
        None
    }
}

/// The `DISPATCHER_SECRET_*` variables of a client's environment, forwarded
/// with a call to the daemon so a secret resolves the same with or without
/// one (the daemon's own environment is ignored for that call).
///
/// Values are [`Secret`]s: `Debug` lists only the variable names. The type
/// serializes as a plain `{ name: value }` map on the wire; never log it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallerSecretEnv(BTreeMap<String, Secret>);

impl CallerSecretEnv {
    /// The `DISPATCHER_SECRET_*` variables of this process.
    pub fn from_process_env() -> Self {
        Self::from_vars(
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        )
    }

    /// The `DISPATCHER_SECRET_*` entries of `vars`; others are ignored.
    pub fn from_vars<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self(
            vars.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .filter(|(k, _)| k.starts_with(EnvSecretStore::PREFIX))
                .map(|(k, v)| (k, Secret::new(v)))
                .collect(),
        )
    }

    /// Variable names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// An [`EnvSecretStore`] reading these variables.
    pub fn store(&self) -> EnvSecretStore {
        EnvSecretStore::from_vars(
            self.0
                .iter()
                .map(|(k, v)| (k.clone(), v.expose().to_owned())),
        )
    }
}

impl fmt::Debug for CallerSecretEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CallerSecretEnv")
            .field(&self.0.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl serde::Serialize for CallerSecretEnv {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v.expose())?;
        }
        map.end()
    }
}

impl<'de> serde::Deserialize<'de> for CallerSecretEnv {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = BTreeMap::<String, String>::deserialize(deserializer)?;
        Ok(Self::from_vars(map))
    }
}

/// An in-memory store, for tests and embedded use.
#[derive(Debug, Default)]
pub struct MemorySecretStore {
    values: Mutex<HashMap<SecretKey, Secret>>,
}

impl MemorySecretStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builder-style insert.
    pub fn with(self, key: SecretKey, value: impl Into<Secret>) -> Self {
        self.lock().insert(key, value.into());
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<SecretKey, Secret>> {
        // A panic while holding the lock can't leave the map half-updated.
        self.values.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SecretStore for MemorySecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        Ok(self.lock().get(key).cloned())
    }

    fn set(&self, key: &SecretKey, value: &Secret) -> Result<(), SecretError> {
        self.lock().insert(key.clone(), value.clone());
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.lock().remove(key);
        Ok(())
    }

    fn kind(&self) -> &'static str {
        "memory"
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

/// Several stores in order. Reads return the first hit; writes and deletes
/// go to the first writable store.
#[derive(Debug, Default)]
pub struct ChainSecretStore(pub Vec<Arc<dyn SecretStore>>);

impl ChainSecretStore {
    /// A chain of `stores`, highest priority first.
    pub fn new(stores: Vec<Arc<dyn SecretStore>>) -> Self {
        Self(stores)
    }

    fn writable(&self) -> Result<&Arc<dyn SecretStore>, SecretError> {
        self.0
            .iter()
            .find(|s| s.is_writable())
            .ok_or(SecretError::NoWritableStore)
    }
}

impl SecretStore for ChainSecretStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        for store in &self.0 {
            if let Some(value) = store.get(key)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    fn set(&self, key: &SecretKey, value: &Secret) -> Result<(), SecretError> {
        self.writable()?.set(key, value)
    }

    fn contains(&self, key: &SecretKey) -> Result<bool, SecretError> {
        for store in &self.0 {
            if store.contains(key)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.writable()?.delete(key)
    }

    fn is_writable(&self) -> bool {
        self.0.iter().any(|s| s.is_writable())
    }

    fn locate(&self, key: &SecretKey) -> Result<Option<&'static str>, SecretError> {
        for store in &self.0 {
            if let Some(kind) = store.locate(key)? {
                return Ok(Some(kind));
            }
        }
        Ok(None)
    }

    fn scoped_to_caller(&self, env: &CallerSecretEnv) -> Option<Arc<dyn SecretStore>> {
        let mut changed = false;
        let stores = self
            .0
            .iter()
            .map(|store| match store.scoped_to_caller(env) {
                Some(scoped) => {
                    changed = true;
                    scoped
                }
                None => Arc::clone(store),
            })
            .collect();
        changed.then(|| Arc::new(Self(stores)) as Arc<dyn SecretStore>)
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
