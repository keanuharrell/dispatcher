//! Quarry on the Windlass kernel: what makes the generic
//! protocol, daemon and MCP crates Quarry's.
//!
//! - [`QUARRY`]: the [`AppIdentity`] (socket `quarry.sock` in the `quarry`
//!   directory, `QUARRY_*` variables, keychain service and MCP server name
//!   `quarry`). Never Dispatcher's socket, lock or log.
//! - [`daemon_registry`]: what the per-user daemon (`quarry daemon run`,
//!   the kernel's `windlass_cli::daemon::run_foreground`) serves, with an
//!   interactive approval broker, so an agent's write waits for
//!   `quarry approvals` instead of failing.
//! - [`mcp`]: Quarry's [`McpProduct`](windlass_mcp::McpProduct), for
//!   `quarry mcp` and, with `--mcp-http`, the daemon's MCP HTTP endpoint
//!   ([`DEFAULT_MCP_HTTP_ADDR`]).
//!
//! A daemon serves every workspace of the user: clients name theirs as the
//! client root of their connection (`ClientInfo::root`), and forward their
//! `QUARRY_SECRET_*` variables (`windlass_cli::backend::ForwardSecretEnv`).
//!
//! A spike (docs/plans/windlass.md, W2-D); kernel friction goes in
//! docs/plans/quarry-friction.md.

pub mod mcp;

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use quarry_core::{
    ApprovalBroker, KnownWorkspaces, Options, QuarryEvent, Registry, WorkspaceHandle,
};
use windlass_core::action::{AuditSink, RegistryError};
use windlass_core::secrets::SecretStore;
use windlass_protocol::{AppIdentity, Backend};

pub use windlass_mcp::http_token::{McpHttpConfig, mcp_token_path, read_token};

/// Where `quarry daemon run --mcp-http` listens by default: Dispatcher's
/// daemon has 7377.
pub const DEFAULT_MCP_HTTP_ADDR: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7378);

/// Where the known workspaces live: `$QUARRY_WORKSPACES_FILE`, else
/// `<user config dir>/quarry/workspaces.json`.
pub fn known_workspaces_path() -> Option<std::path::PathBuf> {
    QUARRY.config_file("WORKSPACES_FILE", "workspaces.json")
}

/// The known workspaces this process uses ([`known_workspaces_path`]); in
/// memory (nothing approved) without a config dir.
pub fn known_workspaces() -> Arc<KnownWorkspaces> {
    Arc::new(match known_workspaces_path() {
        Some(path) => KnownWorkspaces::file(path),
        None => KnownWorkspaces::memory(),
    })
}

pub use windlass_daemon::{
    DEFAULT_IDLE_TIMEOUT, DaemonConfig, LogTarget, init_logging, lock_holder, lock_path, log_path,
};

/// Quarry's identity. A release build is one compiled with
/// `QUARRY_RELEASE_BUILD=1` (no release flow exists yet).
pub const QUARRY: AppIdentity =
    AppIdentity::new("quarry", "Quarry", "QUARRY", env!("CARGO_PKG_VERSION"))
        .with_socket_file("quarry.sock")
        .with_release_build_env(option_env!("QUARRY_RELEASE_BUILD"));

/// A backend whose events are Quarry's.
pub type QuarryBackend = dyn Backend<Event = QuarryEvent>;

/// What the daemon's registry is built from: everything but the workspace
/// (a daemon serves every workspace; each call names its own) and the
/// approval broker (always interactive).
pub struct DaemonOptions {
    pub secrets: Arc<dyn SecretStore>,
    /// The workspaces the user approved for agents.
    pub known: Arc<KnownWorkspaces>,
    /// The user's policy file (`QUARRY.policy_path()`).
    pub policy_file: Option<std::path::PathBuf>,
    pub audit: Option<Arc<dyn AuditSink>>,
}

impl fmt::Debug for DaemonOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonOptions")
            .field("secrets", &self.secrets)
            .field("known", &self.known.path())
            .field("policy_file", &self.policy_file)
            .field("audit", &self.audit.is_some())
            .finish()
    }
}

/// The daemon's registry: Quarry's actions and policy, no default
/// workspace (each call names its own, or its connection's client root
/// does), an interactive approval broker.
pub fn daemon_registry(options: &DaemonOptions) -> Result<Arc<Registry>, RegistryError> {
    quarry_core::build(Options {
        workspace: WorkspaceHandle::named_only(),
        secrets: Arc::clone(&options.secrets),
        known: Arc::clone(&options.known),
        policy_file: options.policy_file.clone(),
        audit: options.audit.clone(),
        approvals: Some(ApprovalBroker::interactive()),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn identity() {
        assert_eq!(QUARRY.name, "quarry");
        assert_eq!(QUARRY.config_dir, "quarry");
        assert_eq!(QUARRY.env_prefix, "QUARRY");
        assert_eq!(QUARRY.keychain_service, "quarry");
        assert_eq!(QUARRY.mcp_server_name, "quarry");
        assert_eq!(QUARRY.socket_file, "quarry.sock");
        assert_eq!(QUARRY.socket_env(), "QUARRY_SOCKET");
        assert_eq!(
            QUARRY.secret_env_prefix(),
            quarry_core::secrets::EnvSecretStore::PREFIX
        );
        let path = QUARRY
            .socket_path_from(None, None, Some("/Users/me".into()), "/tmp".into())
            .unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(
                path,
                std::path::PathBuf::from(
                    "/Users/me/Library/Application Support/quarry/quarry.sock"
                )
            );
        }
        assert_eq!(
            lock_path(&path).file_name().unwrap(),
            "quarry.lock",
            "never Dispatcher's daemon.lock"
        );
    }

    /// `WORKSPACE_ACTIONS` is exactly the actions whose input has a
    /// `workspace` property.
    #[test]
    fn workspace_actions_match_the_schemas() {
        let registry = daemon_registry(&DaemonOptions {
            secrets: Arc::new(windlass_core::secrets::MemorySecretStore::new()),
            known: Arc::new(KnownWorkspaces::memory()),
            policy_file: None,
            audit: None,
        })
        .unwrap();
        let mut with: Vec<String> = registry
            .specs()
            .into_iter()
            .filter(|s| {
                s.input_schema["properties"]
                    .get(quarry_core::WORKSPACE_FIELD)
                    .is_some()
            })
            .map(|s| s.id.as_str().to_owned())
            .collect();
        with.sort();
        assert_eq!(with, quarry_core::WORKSPACE_ACTIONS);
    }
}
