//! [`AppIdentity`]: every product-specific name the protocol, the daemon
//! and the MCP layer need. Kernel code takes one and never spells a product
//! name itself; each product defines its own value as a `const`.

use std::path::PathBuf;

/// The default [`AppIdentity::socket_file`].
pub const SOCKET_FILE: &str = "daemon.sock";

/// The names and paths that make a daemon, its socket and its clients one
/// product's. `const`-constructible, so a product defines its identity as a
/// `const`:
///
/// ```
/// use windlass_protocol::AppIdentity;
///
/// const NOTES: AppIdentity =
///     AppIdentity::new("notes", "Notes", "NOTES", env!("CARGO_PKG_VERSION"))
///         .with_release_build_env(option_env!("NOTES_RELEASE_BUILD"));
/// assert_eq!(NOTES.socket_env(), "NOTES_SOCKET");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct AppIdentity {
    /// Lowercase machine name: the server name reported in `initialize` and
    /// `daemon.status`, and the daemon's thread names (`<name>-daemon`).
    pub name: &'static str,
    /// The name people read in messages and window titles; also the title
    /// the product's MCP server reports.
    pub display_name: &'static str,
    /// The per-user directory name: under `~/Library/Application Support`
    /// on macOS and `$XDG_RUNTIME_DIR` elsewhere for the socket, and
    /// `<temp dir>/<config_dir>-<uid>` as the fallback. Config files (the
    /// MCP client's server list) live in `<user config dir>/<config_dir>`.
    pub config_dir: &'static str,
    /// Prefix of every environment variable: `<prefix>_SOCKET`,
    /// `<prefix>_TEST_BUILD_ID`, `<prefix>_MCP_CONFIG`, ...
    pub env_prefix: &'static str,
    /// Prefix of the OS keychain services the product's secrets live in.
    pub keychain_service: &'static str,
    /// The socket's file name inside [`config_dir`](Self::config_dir). The
    /// lock, log and token files are named after it (`daemon.lock`, ...).
    pub socket_file: &'static str,
    /// The name the product's MCP server reports to MCP clients.
    pub mcp_server_name: &'static str,
    /// The product's version, reported in the handshake and to MCP
    /// clients, and compared on upgrades (ARCHITECTURE.md §2b, "Upgrades").
    pub version: &'static str,
    /// Whether this is a release build of the product: a release build
    /// from a clean checkout has the bare commit as its build id
    /// ([`build_info`](crate::build_info)). The product decides, usually
    /// from a variable its release workflow sets at compile time
    /// ([`with_release_build_env`](Self::with_release_build_env)). Default
    /// `false`.
    pub release_build: bool,
}

impl AppIdentity {
    /// An identity named `name` everywhere (config dir, keychain service,
    /// MCP server name), with the socket file `daemon.sock`. Adjust the rest
    /// with the `with_*` methods.
    pub const fn new(
        name: &'static str,
        display_name: &'static str,
        env_prefix: &'static str,
        version: &'static str,
    ) -> Self {
        Self {
            name,
            display_name,
            config_dir: name,
            env_prefix,
            keychain_service: name,
            socket_file: SOCKET_FILE,
            mcp_server_name: name,
            version,
            release_build: false,
        }
    }

    pub const fn with_config_dir(mut self, config_dir: &'static str) -> Self {
        self.config_dir = config_dir;
        self
    }

    pub const fn with_keychain_service(mut self, keychain_service: &'static str) -> Self {
        self.keychain_service = keychain_service;
        self
    }

    pub const fn with_socket_file(mut self, socket_file: &'static str) -> Self {
        self.socket_file = socket_file;
        self
    }

    pub const fn with_mcp_server_name(mut self, mcp_server_name: &'static str) -> Self {
        self.mcp_server_name = mcp_server_name;
        self
    }

    pub const fn with_release_build(mut self, release_build: bool) -> Self {
        self.release_build = release_build;
        self
    }

    /// Marks a release build when `value` is `Some("1")`: pass
    /// `option_env!("<PREFIX>_RELEASE_BUILD")`, so the variable is read when
    /// the product's crate compiles (cargo rebuilds it when the variable
    /// changes).
    pub const fn with_release_build_env(self, value: Option<&'static str>) -> Self {
        let release = match value {
            Some(v) => matches!(v.as_bytes(), [b'1']),
            None => false,
        };
        self.with_release_build(release)
    }

    /// The environment variable `<prefix>_<suffix>`.
    pub fn env_var(&self, suffix: &str) -> String {
        format!("{}_{suffix}", self.env_prefix)
    }

    /// Overrides [`default_socket_path`](Self::default_socket_path) when set
    /// to a non-empty value: `<prefix>_SOCKET`.
    pub fn socket_env(&self) -> String {
        self.env_var("SOCKET")
    }

    /// Debug builds only: overrides the build id (`<prefix>_TEST_BUILD_ID`).
    pub fn test_build_id_env(&self) -> String {
        self.env_var("TEST_BUILD_ID")
    }

    /// Debug builds only: overrides the version (`<prefix>_TEST_VERSION`).
    pub fn test_version_env(&self) -> String {
        self.env_var("TEST_VERSION")
    }

    /// The prefix of the secret variables a client may forward to the
    /// daemon: `<PREFIX>_SECRET_`.
    pub fn secret_env_prefix(&self) -> String {
        self.env_var("SECRET_")
    }

    /// The name of the daemon's runtime threads: `<name>-daemon`.
    pub fn daemon_thread_name(&self) -> String {
        format!("{}-daemon", self.name)
    }

    /// Variable that marks the product's CLI as run by a coding agent
    /// (`agent` or `agent:<name>`): `<prefix>_CALLER`.
    pub fn caller_env(&self) -> String {
        self.env_var("CALLER")
    }

    /// The per-user state directory: the OS state directory (else the local
    /// data directory) plus [`config_dir`](Self::config_dir). `None` when
    /// the OS has neither.
    pub fn state_dir(&self) -> Option<PathBuf> {
        dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .map(|d| d.join(self.config_dir))
    }

    /// The audit log: `<state dir>/audit.jsonl`
    /// ([`state_dir`](Self::state_dir)).
    pub fn audit_path(&self) -> Option<PathBuf> {
        self.state_dir().map(|d| d.join("audit.jsonl"))
    }

    /// `$<prefix>_<env_suffix>` when set and not empty.
    pub fn env_path(&self, env_suffix: &str) -> Option<PathBuf> {
        std::env::var_os(self.env_var(env_suffix))
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }

    /// A per-user config file: `$<prefix>_<env_suffix>` when set and not
    /// empty, else `<user config dir>/<config dir>/<file>`. `None` when
    /// neither exists.
    pub fn config_file(&self, env_suffix: &str, file: &str) -> Option<PathBuf> {
        self.env_path(env_suffix)
            .or_else(|| dirs::config_dir().map(|d| d.join(self.config_dir).join(file)))
    }

    /// A per-user state file: `$<prefix>_<env_suffix>` when set and not
    /// empty, else `<state dir>/<file>` ([`state_dir`](Self::state_dir)).
    pub fn state_file(&self, env_suffix: &str, file: &str) -> Option<PathBuf> {
        self.env_path(env_suffix)
            .or_else(|| self.state_dir().map(|d| d.join(file)))
    }

    /// The user's policy file (approval rules): `$<prefix>_POLICY_FILE`,
    /// else `<user config dir>/<config dir>/policy.toml`.
    pub fn policy_path(&self) -> Option<PathBuf> {
        self.config_file("POLICY_FILE", "policy.toml")
    }

    /// The audit log with its override: `$<prefix>_AUDIT_LOG`, else
    /// [`audit_path`](Self::audit_path).
    pub fn audit_log_path(&self) -> Option<PathBuf> {
        self.state_file("AUDIT_LOG", "audit.jsonl")
    }

    /// The user's approved roots (`windlass_core::known_roots::KnownRoots`):
    /// `$<prefix>_KNOWN_ROOTS` if set, else `<user config dir>/<config
    /// dir>/known-roots.json`, outside every root. `None` when the OS has
    /// no config directory.
    pub fn known_roots_path(&self) -> Option<PathBuf> {
        self.config_file("KNOWN_ROOTS", "known-roots.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OTHER: AppIdentity = AppIdentity::new("other", "Other", "OTHER", "1.2.3")
        .with_config_dir("other-app")
        .with_socket_file("o.sock");

    #[test]
    fn derived_names_follow_the_identity() {
        assert_eq!(OTHER.socket_env(), "OTHER_SOCKET");
        assert_eq!(OTHER.test_build_id_env(), "OTHER_TEST_BUILD_ID");
        assert_eq!(OTHER.test_version_env(), "OTHER_TEST_VERSION");
        assert_eq!(OTHER.daemon_thread_name(), "other-daemon");
        assert_eq!(OTHER.secret_env_prefix(), "OTHER_SECRET_");
        assert_eq!(OTHER.config_dir, "other-app");
        assert_eq!(OTHER.keychain_service, "other");
        assert_eq!(OTHER.mcp_server_name, "other");
        assert_eq!(OTHER.socket_file, "o.sock");
        assert_eq!(OTHER.caller_env(), "OTHER_CALLER");
        if let Some(dir) = OTHER.state_dir() {
            assert!(dir.ends_with("other-app"), "{}", dir.display());
            assert_eq!(OTHER.audit_path(), Some(dir.join("audit.jsonl")));
        }
        const { assert!(!OTHER.release_build) };
    }

    #[test]
    fn config_and_state_files() {
        // A prefix no environment sets.
        const UNSET: AppIdentity =
            AppIdentity::new("unset", "Unset", "WINDLASS_TEST_UNSET_9F2", "0.0.0");
        assert_eq!(UNSET.env_path("POLICY_FILE"), None);
        if let Some(dir) = dirs::config_dir() {
            assert_eq!(
                UNSET.policy_path(),
                Some(dir.join("unset").join("policy.toml"))
            );
            assert_eq!(
                UNSET.known_roots_path(),
                Some(dir.join("unset").join("known-roots.json"))
            );
        }
        assert_eq!(UNSET.audit_log_path(), UNSET.audit_path());
    }

    #[test]
    fn release_flag_from_the_environment() {
        const fn with(value: Option<&'static str>) -> bool {
            OTHER.with_release_build_env(value).release_build
        }
        assert!(with(Some("1")));
        assert!(!with(Some("0")));
        assert!(!with(Some("")));
        assert!(!with(Some("11")));
        assert!(!with(Some("true")));
        assert!(!with(None));
    }
}
