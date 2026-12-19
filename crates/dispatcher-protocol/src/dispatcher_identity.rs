//! Dispatcher's [`AppIdentity`], and the shims that keep the API from before
//! identities working for Dispatcher callers (`docs/plans/windlass.md`,
//! principle 3).

#[cfg(unix)]
use std::io;
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;

#[cfg(unix)]
use dispatcher_core::action::CancellationToken;
#[cfg(unix)]
use tokio::net::UnixListener;
use windlass_protocol::AppIdentity;
#[cfg(unix)]
use windlass_protocol::{ServerConfig, serve_with_config};

#[cfg(unix)]
use crate::Backend;

/// Dispatcher's identity: the names and paths it has always used. A release
/// build is one compiled with `DISPATCHER_RELEASE_BUILD=1`, which only the
/// release workflow sets (ARCHITECTURE.md §2b, "Upgrades").
pub const DISPATCHER: AppIdentity = AppIdentity::new(
    "dispatcher",
    "Dispatcher",
    "DISPATCHER",
    env!("CARGO_PKG_VERSION"),
)
.with_release_build_env(option_env!("DISPATCHER_RELEASE_BUILD"));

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

/// [`serve_with_config`] with Dispatcher's defaults
/// ([`ServerConfig::new`] for [`DISPATCHER`]).
#[cfg(unix)]
pub async fn serve(
    listener: UnixListener,
    backend: Arc<dyn Backend>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    serve_with_config(listener, backend, shutdown, ServerConfig::new(&DISPATCHER)).await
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
        assert_eq!(
            DISPATCHER.release_build,
            option_env!("DISPATCHER_RELEASE_BUILD") == Some("1")
        );
    }

    /// Dispatcher's socket paths (computed from given values; the
    /// environment-driven cases are in `dispatcher-daemon`'s
    /// `tests/identity.rs`).
    #[cfg(unix)]
    mod paths {
        #![allow(clippy::unwrap_used)]

        use super::*;
        use windlass_protocol::{MAX_SOCKET_PATH_BYTES, SOCKET_FILE};

        #[test]
        fn explicit_path_wins() {
            let path = DISPATCHER
                .socket_path_from(Some("/x/d.sock".into()), None, None, "/tmp".into())
                .unwrap();
            assert_eq!(path, PathBuf::from("/x/d.sock"));
        }

        #[test]
        fn platform_default() {
            let path = DISPATCHER
                .socket_path_from(
                    None,
                    Some("/run/user/1000".into()),
                    Some("/Users/me".into()),
                    "/tmp".into(),
                )
                .unwrap();
            let expected = if cfg!(target_os = "macos") {
                "/Users/me/Library/Application Support/dispatcher/daemon.sock"
            } else {
                "/run/user/1000/dispatcher/daemon.sock"
            };
            assert_eq!(path, PathBuf::from(expected));
        }

        #[test]
        fn long_paths_fall_back_to_temp() {
            let long = format!("/{}", "a".repeat(120));
            let path = DISPATCHER
                .socket_path_from(
                    None,
                    Some(long.clone().into()),
                    Some(long.into()),
                    "/tmp".into(),
                )
                .unwrap();
            assert!(path.starts_with("/tmp"), "{}", path.display());
            assert!(path.ends_with(SOCKET_FILE));
            assert!(path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
        }

        #[test]
        fn rejects_overlong_explicit_path() {
            let long = format!("/{}", "a".repeat(200));
            assert!(
                DISPATCHER
                    .socket_path_from(Some(long.into()), None, None, "/tmp".into())
                    .is_err()
            );
        }
    }
}
