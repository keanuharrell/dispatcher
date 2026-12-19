//! Quarry (codename) on the Windlass kernel: what makes the generic
//! protocol, daemon and MCP crates Quarry's.
//!
//! - [`QUARRY`]: the [`AppIdentity`] (socket `quarry.sock` in the `quarry`
//!   directory, `QUARRY_*` variables, keychain service and MCP server name
//!   `quarry`). Never Dispatcher's socket, lock or log.
//! - [`run`] / [`run_blocking`]: the per-user daemon (`quarry daemon run`)
//!   on `windlass-daemon`: lock, socket, idle exit, upgrades, and an
//!   interactive approval broker, so an agent's write waits for
//!   `quarry approvals` instead of failing.
//! - [`mcp`]: Quarry's [`McpProduct`](windlass_mcp::McpProduct), for
//!   `quarry mcp`.
//! - [`CallDefaults`]: a [`Backend`] wrapper that fills in a call's
//!   workspace and forwards the caller's `QUARRY_SECRET_*` variables, which
//!   a daemon serving every workspace of the user needs.
//!
//! A spike (docs/plans/windlass.md, W2-D); kernel friction goes in
//! docs/plans/quarry-friction.md.

pub mod mcp;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use quarry_core::{
    ApprovalBroker, KnownWorkspaces, Options, Quarry, QuarryEvent, Registry, WORKSPACE_ACTIONS,
    WORKSPACE_FIELD, WorkspaceHandle,
};
use serde_json::Value;
use windlass_core::action::{
    ActionError, ActionSpec, AuditSink, Invocation, Job, JobId, RegistryError,
};
use windlass_core::secrets::{CallerSecretEnv, SecretStore};
use windlass_daemon::DaemonApp;
use windlass_protocol::{AppIdentity, Backend, EventStream, RegistryBackend};

/// Where the known workspaces live: `$QUARRY_WORKSPACES_FILE`, else
/// `<user config dir>/quarry/workspaces.json`.
pub fn known_workspaces_path() -> Option<std::path::PathBuf> {
    std::env::var_os(QUARRY.env_var("WORKSPACES_FILE"))
        .filter(|p| !p.is_empty())
        .map(Into::into)
        .or_else(|| dirs::config_dir().map(|d| d.join(QUARRY.config_dir).join("workspaces.json")))
}

/// The known workspaces this process uses ([`known_workspaces_path`]); in
/// memory (nothing approved) without a config dir.
pub fn known_workspaces() -> Arc<KnownWorkspaces> {
    Arc::new(match known_workspaces_path() {
        Some(path) => KnownWorkspaces::file(path),
        None => KnownWorkspaces::memory(),
    })
}

/// The user's policy file: `$QUARRY_POLICY_FILE`, else
/// `<user config dir>/quarry/policy.toml`. Its rules apply to agents
/// before Quarry's built-in ones (`quarry policy rules`).
pub fn policy_path() -> Option<std::path::PathBuf> {
    std::env::var_os(QUARRY.env_var("POLICY_FILE"))
        .filter(|p| !p.is_empty())
        .map(Into::into)
        .or_else(|| dirs::config_dir().map(|d| d.join(QUARRY.config_dir).join("policy.toml")))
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
    /// The user's policy file ([`policy_path`]).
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

/// Why the daemon couldn't start or stopped abnormally.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error(transparent)]
    Daemon(#[from] windlass_daemon::DaemonError<std::convert::Infallible>),
    #[error("cannot build Quarry's registry: {0}")]
    Registry(#[from] RegistryError),
    #[error("cannot start the tokio runtime: {0}")]
    Runtime(#[source] std::io::Error),
}

/// The daemon's registry: Quarry's actions and policy, no default
/// workspace, an interactive approval broker.
pub fn daemon_registry(options: DaemonOptions) -> Result<Arc<Registry>, RegistryError> {
    quarry_core::build(Options {
        workspace: WorkspaceHandle::named_only(),
        secrets: options.secrets,
        known: options.known,
        policy_file: options.policy_file,
        audit: options.audit,
        approvals: Some(ApprovalBroker::interactive()),
    })
}

/// What Quarry runs in the daemon: its registry, served as a
/// [`RegistryBackend`]. Nothing else yet (no file watcher, no MCP HTTP).
struct QuarryApp {
    registry: Arc<Registry>,
    backend: Arc<QuarryBackend>,
}

impl DaemonApp for QuarryApp {
    type Product = Quarry;
    type Error = std::convert::Infallible;

    fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    fn backend(&self) -> Arc<QuarryBackend> {
        Arc::clone(&self.backend)
    }
}

/// Runs the daemon until it is told to stop (signal, `daemon.shutdown`,
/// idle timeout). Must run on a tokio runtime; jobs spawn on it.
pub async fn run(config: DaemonConfig, options: DaemonOptions) -> Result<(), DaemonError> {
    let registry = daemon_registry(options)?;
    let backend: Arc<QuarryBackend> = Arc::new(RegistryBackend::tokio(Arc::clone(&registry)));
    windlass_daemon::run(config, QuarryApp { registry, backend }).await?;
    Ok(())
}

/// [`run`] on a new multi-threaded runtime. For `quarry daemon run`.
pub fn run_blocking(config: DaemonConfig, options: DaemonOptions) -> Result<(), DaemonError> {
    let runtime = windlass_daemon::runtime(&config.identity).map_err(DaemonError::Runtime)?;
    let result = runtime.block_on(run(config, options));
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// A [`Backend`] that completes each call the way a daemon needs it:
///
/// - the [`WORKSPACE_FIELD`] of [`WORKSPACE_ACTIONS`] is set to
///   [`workspace`](Self::workspace) when the input names none (the CLI and
///   `quarry mcp` pass the one around their current directory);
/// - `secret_env` (the caller's `QUARRY_SECRET_*` variables) goes with
///   every call that carries none, so a password variable set in the
///   user's shell resolves in the daemon as it would in-process.
pub struct CallDefaults {
    inner: Arc<QuarryBackend>,
    workspace: Option<String>,
    secret_env: Option<CallerSecretEnv>,
}

impl fmt::Debug for CallDefaults {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallDefaults")
            .field("workspace", &self.workspace)
            .field("secret_env", &self.secret_env)
            .finish_non_exhaustive()
    }
}

impl CallDefaults {
    pub fn new(inner: Arc<QuarryBackend>) -> Self {
        Self {
            inner,
            workspace: None,
            secret_env: None,
        }
    }

    /// Fill in this workspace (an absolute path).
    #[must_use]
    pub fn workspace(mut self, root: Option<String>) -> Self {
        self.workspace = root;
        self
    }

    /// Forward these secret variables.
    #[must_use]
    pub fn secret_env(mut self, env: Option<CallerSecretEnv>) -> Self {
        self.secret_env = env.filter(|e| !e.is_empty());
        self
    }

    /// This process's `QUARRY_SECRET_*` variables.
    pub fn process_secret_env() -> CallerSecretEnv {
        CallerSecretEnv::from_process_env_with_prefix(&QUARRY.secret_env_prefix())
    }

    fn complete(&self, mut invocation: Invocation) -> Invocation {
        if let Some(root) = &self.workspace
            && WORKSPACE_ACTIONS.contains(&invocation.action.as_str())
            && let Value::Object(input) = &mut invocation.input
            && !input.contains_key(WORKSPACE_FIELD)
        {
            input.insert(WORKSPACE_FIELD.to_owned(), Value::String(root.clone()));
        }
        if invocation.secret_env.is_none() && self.secret_env.is_some() {
            invocation = invocation.with_secret_env(self.secret_env.clone());
        }
        invocation
    }
}

impl Backend for CallDefaults {
    type Event = QuarryEvent;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.inner.invoke(self.complete(invocation))
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        self.inner.spawn_job(self.complete(invocation))
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        self.inner.jobs()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        self.inner.job(id)
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        self.inner.cancel_job(id)
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<QuarryEvent>, ActionError>> {
        self.inner.subscribe()
    }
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
        let registry = daemon_registry(DaemonOptions {
            secrets: Arc::new(windlass_core::secrets::MemorySecretStore::new()),
            known: Arc::new(KnownWorkspaces::memory()),
            policy_file: None,
            audit: None,
        })
        .unwrap();
        let mut with: Vec<String> = registry
            .specs()
            .into_iter()
            .filter(|s| s.input_schema["properties"].get(WORKSPACE_FIELD).is_some())
            .map(|s| s.id.as_str().to_owned())
            .collect();
        with.sort();
        assert_eq!(with, WORKSPACE_ACTIONS);
    }
}
