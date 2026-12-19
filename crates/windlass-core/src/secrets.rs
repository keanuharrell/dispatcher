//! Secret values and where they are stored.
//!
//! Files only declare secret *names*; values come from a [`SecretStore`].
//! The kernel ships platform-free stores: [`MemorySecretStore`] (tests,
//! embedded use) and [`ChainSecretStore`]. A product adds its OS keychain
//! store and a store reading its own environment variables.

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
/// In an OS keychain it maps to service `<app>:<workspace_id>` and account
/// `<environment>/<name>` (see [`SecretKey::service_in`] and
/// [`SecretKey::account`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SecretKey {
    /// The id of the workspace (the directory of files) that declares it.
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

    /// Keychain service for an app whose keychain entries start with
    /// `app`: `<app>:<workspace_id>`.
    pub fn service_in(&self, app: &str) -> String {
        format!("{app}:{}", self.workspace_id)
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

    /// This store as seen by one call whose client forwarded its own secret
    /// variables ([`CallerSecretEnv`]): `Some` replacement when the store
    /// reads the process environment, `None` when it is unaffected. A
    /// daemon serves many shells, so the caller's variables replace the
    /// daemon's own.
    fn scoped_to_caller(&self, _env: &CallerSecretEnv) -> Option<Arc<dyn SecretStore>> {
        None
    }
}

/// The secret variables of a client's environment (those whose names start
/// with the app's prefix), forwarded with a call to a daemon so a secret
/// resolves the same with or without one (the daemon's own environment is
/// ignored for that call).
///
/// Values are [`Secret`]s: `Debug` lists only the variable names. The type
/// serializes as a plain `{ name: value }` map on the wire; never log it.
/// Deserializing keeps every entry: the store that reads them looks up
/// only its own names.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CallerSecretEnv(BTreeMap<String, Secret>);

impl CallerSecretEnv {
    /// The variables of this process whose names start with `prefix`.
    pub fn from_process_env_with_prefix(prefix: &str) -> Self {
        Self::with_prefix(
            prefix,
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
        )
    }

    /// The entries of `vars` whose names start with `prefix`; others are
    /// ignored.
    pub fn with_prefix<K, V>(prefix: &str, vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        Self(
            vars.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, v)| (k, Secret::new(v)))
                .collect(),
        )
    }

    /// Drops every variable whose name doesn't start with `prefix`. What
    /// comes off the wire may hold anything a client sent; the registry
    /// applies the product's prefix before a handler sees it.
    pub fn retain_prefix(&mut self, prefix: &str) {
        self.0.retain(|name, _| name.starts_with(prefix));
    }

    /// Variable names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }

    /// Names and values, sorted by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Secret)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// The value of variable `name`, if forwarded.
    pub fn get(&self, name: &str) -> Option<&Secret> {
        self.0.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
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
        Ok(Self(
            map.into_iter().map(|(k, v)| (k, Secret::new(v))).collect(),
        ))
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
        assert_eq!(k.service_in("notes"), "notes:6f1c");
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

    /// A read-only store of fixed values, like an environment store.
    #[derive(Debug)]
    struct Fixed(&'static str, String);

    impl SecretStore for Fixed {
        fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
            Ok((key.name == self.0).then(|| Secret::new(self.1.clone())))
        }
        fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
            Err(SecretError::ReadOnly { store: "fixed" })
        }
        fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
            Err(SecretError::ReadOnly { store: "fixed" })
        }
        fn is_writable(&self) -> bool {
            false
        }
        fn kind(&self) -> &'static str {
            "fixed"
        }
        fn scoped_to_caller(&self, env: &CallerSecretEnv) -> Option<Arc<dyn SecretStore>> {
            let value = env.get("APP_SECRET_A")?.expose().to_owned();
            Some(Arc::new(Fixed("a", value)))
        }
    }

    #[test]
    fn chain_reads_first_hit_and_writes_first_writable() {
        let fixed: Arc<dyn SecretStore> = Arc::new(Fixed("a", "from-fixed".into()));
        let mem = Arc::new(MemorySecretStore::new().with(key("a"), "from-mem"));
        let chain = ChainSecretStore::new(vec![fixed.clone(), mem.clone()]);
        assert_eq!(
            chain.get(&key("a")).unwrap(),
            Some(Secret::new("from-fixed"))
        );
        assert_eq!(chain.get(&key("c")).unwrap(), None);

        chain.set(&key("c"), &Secret::new("new")).unwrap();
        assert_eq!(mem.get(&key("c")).unwrap(), Some(Secret::new("new")));
        chain.delete(&key("c")).unwrap();
        assert_eq!(mem.get(&key("c")).unwrap(), None);

        assert_eq!(chain.locate(&key("a")).unwrap(), Some("fixed"));
        mem.set(&key("m"), &Secret::new("x")).unwrap();
        assert_eq!(chain.locate(&key("m")).unwrap(), Some("memory"));

        let read_only = ChainSecretStore::new(vec![fixed]);
        assert!(!read_only.is_writable());
        assert_eq!(
            read_only.set(&key("c"), &Secret::new("x")),
            Err(SecretError::NoWritableStore)
        );
    }

    #[test]
    fn chains_scope_only_the_stores_that_read_the_environment() {
        let mem: Arc<dyn SecretStore> =
            Arc::new(MemorySecretStore::new().with(key("kept"), "from-mem"));
        let chain = ChainSecretStore::new(vec![mem, Arc::new(Fixed("a", "daemon".into()))]);
        let caller = CallerSecretEnv::with_prefix(
            "APP_SECRET_",
            [("APP_SECRET_A", "caller"), ("PATH", "/bin")],
        );
        assert_eq!(caller.names().collect::<Vec<_>>(), ["APP_SECRET_A"]);
        let scoped = chain.scoped_to_caller(&caller).unwrap();
        assert_eq!(scoped.get(&key("a")).unwrap(), Some(Secret::new("caller")));
        assert_eq!(
            scoped.get(&key("kept")).unwrap(),
            Some(Secret::new("from-mem"))
        );
        assert!(MemorySecretStore::new().scoped_to_caller(&caller).is_none());
    }

    #[test]
    fn caller_env_hides_values() {
        let caller = CallerSecretEnv::with_prefix("APP_SECRET_", [("APP_SECRET_TOKEN", "hunter2")]);
        let debug = format!("{caller:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("APP_SECRET_TOKEN"), "{debug}");
        let json = serde_json::to_value(&caller).unwrap();
        assert_eq!(json, serde_json::json!({ "APP_SECRET_TOKEN": "hunter2" }));
        let back: CallerSecretEnv = serde_json::from_value(json).unwrap();
        assert_eq!(back, caller);
    }

    #[test]
    fn retain_prefix_drops_foreign_variables() {
        let mut env: CallerSecretEnv = serde_json::from_value(serde_json::json!({
            "HOME": "/home/x",
            "AWS_SECRET_ACCESS_KEY": "aws",
            "APP_SECRET_X": "x",
        }))
        .unwrap();
        assert_eq!(env.names().count(), 3);
        env.retain_prefix("APP_SECRET_");
        assert_eq!(env.names().collect::<Vec<_>>(), ["APP_SECRET_X"]);
    }
}
