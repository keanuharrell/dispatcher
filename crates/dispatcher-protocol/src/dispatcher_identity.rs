//! Dispatcher's [`AppIdentity`], and the shims that keep the API from before
//! identities working for Dispatcher callers (`docs/plans/windlass.md`,
//! principle 3). This is the only place in the crate that names the
//! product; when the generic code moves to `windlass-protocol` (wave 2),
//! this module stays with Dispatcher.

#[cfg(unix)]
use std::io;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;

#[cfg(unix)]
use dispatcher_core::action::CancellationToken;
#[cfg(unix)]
use tokio::net::UnixListener;

#[cfg(unix)]
use crate::Backend;
use crate::build_info::BuildInfo;
use crate::identity::AppIdentity;
#[cfg(unix)]
use crate::server::{ServerConfig, serve_with_config};

/// Dispatcher's identity: the names and paths it has always used.
pub const DISPATCHER: AppIdentity = AppIdentity::new(
    "dispatcher",
    "Dispatcher",
    "DISPATCHER",
    env!("CARGO_PKG_VERSION"),
);

/// [`DISPATCHER`]'s [`AppIdentity::socket_env`], as a constant (clap's `env`
/// attribute wants one).
pub const SOCKET_PATH_ENV: &str = "DISPATCHER_SOCKET";

/// [`DISPATCHER`]'s [`AppIdentity::test_build_id_env`].
pub const TEST_BUILD_ID_ENV: &str = "DISPATCHER_TEST_BUILD_ID";

/// [`DISPATCHER`]'s [`AppIdentity::test_version_env`].
pub const TEST_VERSION_ENV: &str = "DISPATCHER_TEST_VERSION";

/// Dispatcher's per-user socket path: [`DISPATCHER`]'s
/// [`AppIdentity::default_socket_path`].
#[cfg(unix)]
pub fn default_socket_path() -> io::Result<PathBuf> {
    DISPATCHER.default_socket_path()
}

impl BuildInfo {
    /// Dispatcher's build of this process: [`BuildInfo::current_for`]
    /// [`DISPATCHER`].
    pub fn current() -> Self {
        Self::current_for(&DISPATCHER)
    }

    /// Dispatcher's build at `exe`: [`BuildInfo::for_exe_with`]
    /// [`DISPATCHER`].
    pub fn for_exe(exe: Option<PathBuf>) -> Self {
        Self::for_exe_with(&DISPATCHER, exe)
    }
}

/// [`ServerConfig::new`] for [`DISPATCHER`].
#[cfg(unix)]
impl Default for ServerConfig {
    fn default() -> Self {
        Self::new(&DISPATCHER)
    }
}

/// [`serve_with_config`] with Dispatcher's defaults
/// ([`ServerConfig::default`]).
#[cfg(unix)]
pub async fn serve(
    listener: UnixListener,
    backend: Arc<dyn Backend>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    serve_with_config(listener, backend, shutdown, ServerConfig::default()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The constants are what the identity derives.
    #[test]
    fn constants_match_the_identity() {
        assert_eq!(DISPATCHER.socket_env(), SOCKET_PATH_ENV);
        assert_eq!(DISPATCHER.test_build_id_env(), TEST_BUILD_ID_ENV);
        assert_eq!(DISPATCHER.test_version_env(), TEST_VERSION_ENV);
        assert_eq!(DISPATCHER.daemon_thread_name(), "dispatcher-daemon");
        assert_eq!(
            DISPATCHER.secret_env_prefix(),
            dispatcher_core::secrets::EnvSecretStore::PREFIX
        );
        assert_eq!(DISPATCHER.config_dir, "dispatcher");
        assert_eq!(DISPATCHER.socket_file, "daemon.sock");
        assert_eq!(DISPATCHER.keychain_service, "dispatcher");
        assert_eq!(DISPATCHER.mcp_server_name, "dispatcher");
        assert_eq!(DISPATCHER.version, env!("CARGO_PKG_VERSION"));
    }
}
