//! [`AppIdentity`]: every product-specific name the protocol and the daemon
//! need (the plan's "Identity" seam, `docs/plans/windlass.md`). The kernel
//! code paths take one and never spell a product name themselves; each
//! product defines its own value (Dispatcher's is
//! [`DISPATCHER`](crate::DISPATCHER)).

/// The default [`AppIdentity::socket_file`].
pub const SOCKET_FILE: &str = "daemon.sock";

/// The names and paths that make a daemon, its socket and its clients one
/// product's. `const`-constructible, so a product defines its identity as a
/// `const`:
///
/// ```
/// use dispatcher_protocol::AppIdentity;
///
/// const QUARRY: AppIdentity =
///     AppIdentity::new("quarry", "Quarry", "QUARRY", env!("CARGO_PKG_VERSION"));
/// assert_eq!(QUARRY.socket_env(), "QUARRY_SOCKET");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct AppIdentity {
    /// Lowercase machine name: the server name reported in `initialize` and
    /// `daemon.status`, and the daemon's thread names (`<name>-daemon`).
    pub name: &'static str,
    /// The name people read in messages and window titles.
    pub display_name: &'static str,
    /// The per-user directory name: under `~/Library/Application Support`
    /// on macOS and `$XDG_RUNTIME_DIR` elsewhere for the socket, and
    /// `<temp dir>/<config_dir>-<uid>` as the fallback.
    pub config_dir: &'static str,
    /// Prefix of every environment variable: `<prefix>_SOCKET`,
    /// `<prefix>_TEST_BUILD_ID`, ...
    pub env_prefix: &'static str,
    /// Prefix of the OS keychain services the product's secrets live in.
    pub keychain_service: &'static str,
    /// The socket's file name inside [`config_dir`](Self::config_dir). The
    /// lock, log and token files are named after it (`daemon.lock`, ...).
    pub socket_file: &'static str,
    /// The name the product's MCP server reports to MCP clients.
    pub mcp_server_name: &'static str,
    /// The product's version, reported in the handshake and compared on
    /// upgrades (ARCHITECTURE.md §2b, "Upgrades").
    pub version: &'static str,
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
    }
}
