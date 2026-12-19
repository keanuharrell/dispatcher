//! An `Arc<dyn Backend>` for commands that invoke actions (ARCHITECTURE.md
//! §2b, "Embedded mode"): the daemon over its socket, or a [`Host`] in this
//! process. Behaviour is identical either way.

use dispatcher_core::secrets::CallerSecretEnvExt;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use dispatcher_core::action::{ActionError, ActionSpec, Invocation, Job, JobId};
use dispatcher_core::{CallerSecretEnv, EnvSecretStore};
use dispatcher_host::{ApprovalMode, Host, SecretStoreChoice};
use dispatcher_protocol::{Backend, EventStream};
use futures::future::BoxFuture;
use serde_json::Value;
use windlass_protocol::{BuildInfo, Freshness, InitializeResult, Outcome, ServerInfo};

use crate::daemon_spawn::{
    Connected, SpawnOptions, check_build, cli_client_info, connect, connect_or_start, local_build,
};

/// Selects the secret store of an embedded host, and of a daemon started by
/// `dispatch daemon run` (including auto-started ones, which inherit the
/// environment): `keychain` (the default: the OS keychain, then
/// `DISPATCHER_SECRET_*`), `env` (only `DISPATCHER_SECRET_*`, never touching
/// the keychain; for CI and tests) or `memory` (an empty in-process store;
/// tests of `secret.set`).
pub const SECRETS_ENV: &str = "DISPATCHER_SECRETS";

/// Where actions run (`--daemon`, `--no-daemon`, or neither).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Embedded when `$CI` is set. Otherwise the daemon if one answers on
    /// the socket (so the app sees CLI sends live), else embedded. Never
    /// starts a daemon: a one-shot command must not leave a background
    /// process behind.
    #[default]
    Auto,
    /// The daemon, started if needed (`--daemon`).
    Daemon,
    /// In this process (`--no-daemon`).
    Embedded,
}

impl BackendMode {
    /// The mode chosen by the global flags (clap makes them exclusive).
    pub fn from_flags(daemon: bool, no_daemon: bool) -> Self {
        match (daemon, no_daemon) {
            (true, _) => Self::Daemon,
            (_, true) => Self::Embedded,
            _ => Self::Auto,
        }
    }
}

/// What Auto mode does with a daemon that is an older build but busy
/// (Daemon mode always keeps it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BusyDaemon {
    /// Run the command in-process, like `--no-daemon`.
    #[default]
    RunInProcess,
    /// Keep using it, with a warning: the command reads state that lives in
    /// the daemon (jobs, browser sessions, MCP servers).
    Keep,
}

/// Which backend [`open_backend`] picked, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendKind {
    /// In this process.
    Embedded(EmbeddedReason),
    /// The daemon with this pid; `started` if this call spawned it.
    Daemon { pid: u32, started: bool },
}

impl BackendKind {
    pub fn is_daemon(&self) -> bool {
        matches!(self, Self::Daemon { .. })
    }

    /// `"embedded"` or `"daemon"`, for JSON output.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Embedded(_) => "embedded",
            Self::Daemon { .. } => "daemon",
        }
    }
}

/// Why [`open_backend`] ran actions in-process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedReason {
    /// `--no-daemon`.
    Requested,
    /// `$CI` is set.
    Ci,
    /// Auto mode and no daemon answered.
    NoDaemon,
    /// Auto mode, and the daemon is an older build but busy, so it wasn't
    /// restarted.
    OutdatedDaemon,
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Embedded(EmbeddedReason::Requested) => f.write_str("embedded (--no-daemon)"),
            Self::Embedded(EmbeddedReason::Ci) => f.write_str("embedded ($CI is set)"),
            Self::Embedded(EmbeddedReason::NoDaemon) => {
                f.write_str("embedded (no daemon running; not starting one)")
            }
            Self::Embedded(EmbeddedReason::OutdatedDaemon) => {
                f.write_str("embedded (the daemon is outdated and busy)")
            }
            Self::Daemon { pid, started: true } => write!(f, "daemon (pid {pid}, just started)"),
            Self::Daemon {
                pid,
                started: false,
            } => write!(f, "daemon (pid {pid})"),
        }
    }
}

/// A backend and what it is.
#[derive(Clone)]
pub struct OpenedBackend {
    pub backend: Arc<dyn Backend>,
    pub kind: BackendKind,
}

impl fmt::Debug for OpenedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedBackend")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

fn ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// A backend in `mode`. Must be called inside a tokio runtime (the remote
/// client spawns its connection tasks on it).
///
/// - Embedded: [`embedded_host`], with its own runtime.
/// - Daemon: [`connect_or_start`] on `socket`.
/// - Auto: embedded if `$CI` is set; else [`connect`] on `socket`, falling
///   back to embedded if nothing answers.
///
/// A daemon of another build goes through [`check_build`]: restarted when
/// outdated and idle; when outdated and busy, Auto runs embedded and Daemon
/// keeps it; a newer daemon is kept. Each case prints one line on stderr
/// ([`outcome_message`]).
///
/// Remote connections are already initialized as the `cli` caller. The
/// choice is logged at info level (`-v`).
pub async fn open_backend(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
) -> anyhow::Result<OpenedBackend> {
    open_backend_with(mode, socket, spawn, ApprovalMode::default()).await
}

/// [`open_backend`], with `approvals` as the embedded host's approval mode.
/// `dispatch agent --no-daemon` passes [`ApprovalMode::Interactive`] when it
/// can prompt on the terminal, so it answers its agent's approvals itself.
pub async fn open_backend_with(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    approvals: ApprovalMode,
) -> anyhow::Result<OpenedBackend> {
    open_backend_full(mode, socket, spawn, approvals, BusyDaemon::default()).await
}

/// [`open_backend_with`], choosing what Auto mode does with an outdated but
/// busy daemon.
pub async fn open_backend_full(
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    approvals: ApprovalMode,
    busy: BusyDaemon,
) -> anyhow::Result<OpenedBackend> {
    let embedded = |reason| -> anyhow::Result<OpenedBackend> {
        Ok(OpenedBackend {
            backend: Arc::new(embedded_host_with(approvals)?),
            kind: BackendKind::Embedded(reason),
        })
    };
    let opened = match mode {
        BackendMode::Embedded => embedded(EmbeddedReason::Requested)?,
        // Cursor's agent terminals set `CI=1`: an agent's call still
        // prefers the user's daemon, where its approvals can be answered.
        BackendMode::Auto if ci() && crate::agent_caller::detected().is_none() => {
            embedded(EmbeddedReason::Ci)?
        }
        BackendMode::Auto => match connect(socket).await {
            Ok(Some((client, init))) => {
                let connected =
                    match check_build(client, init, socket, spawn, cli_client_info()).await {
                        Ok(connected) => connected,
                        // The old daemon may be gone already: carry on
                        // without one rather than fail the command.
                        Err(error) => {
                            eprintln!("warning: {error:#}; running this command in-process");
                            return finish(socket, embedded(EmbeddedReason::NoDaemon)?);
                        }
                    };
                let bypass = busy == BusyDaemon::RunInProcess
                    && matches!(connected.outcome, Outcome::Busy { .. });
                report(&connected, bypass);
                if bypass {
                    embedded(EmbeddedReason::OutdatedDaemon)?
                } else {
                    daemon(connected)
                }
            }
            Ok(None) => embedded(EmbeddedReason::NoDaemon)?,
            Err(error) => {
                tracing::warn!(%error, socket = %socket.display(), "the daemon socket answered but the handshake failed; running embedded");
                embedded(EmbeddedReason::NoDaemon)?
            }
        },
        BackendMode::Daemon => {
            let connected = connect_or_start(socket, spawn).await?;
            report(&connected, false);
            daemon(connected)
        }
    };
    finish(socket, opened)
}

fn finish(socket: &Path, opened: OpenedBackend) -> anyhow::Result<OpenedBackend> {
    tracing::info!(socket = %socket.display(), "backend: {}", opened.kind);
    Ok(match crate::agent_caller::detected() {
        Some(agent) => {
            tracing::info!(harness = %agent.harness, variable = agent.variable.as_str(), "running as an agent caller");
            let embedded = !opened.kind.is_daemon();
            OpenedBackend {
                backend: Arc::new(crate::agent_caller::AgentCliBackend::new(
                    opened.backend,
                    agent.caller(),
                    embedded,
                )),
                kind: opened.kind,
            }
        }
        None => opened,
    })
}

fn daemon(connected: Connected) -> OpenedBackend {
    OpenedBackend {
        kind: BackendKind::Daemon {
            pid: connected.init.server.pid,
            started: connected.spawned.is_some(),
        },
        backend: Arc::new(ForwardSecretEnv::new(connected.client)),
    }
}

/// A daemon connection that sends this shell's `DISPATCHER_SECRET_*`
/// variables with every invocation, so they win over the daemon's own
/// environment and a secret resolves exactly as it would in-process
/// (ARCHITECTURE.md §5, "Secret environment variables"). The values travel
/// only over the user's private socket and are never logged.
#[derive(Debug)]
pub struct ForwardSecretEnv<B> {
    inner: B,
    env: CallerSecretEnv,
}

impl<B> ForwardSecretEnv<B> {
    /// Forwards this process's variables.
    pub fn new(inner: B) -> Self {
        Self::with_env(inner, CallerSecretEnv::from_process_env())
    }

    pub fn with_env(inner: B, env: CallerSecretEnv) -> Self {
        Self { inner, env }
    }

    fn attach(&self, invocation: Invocation) -> Invocation {
        if invocation.secret_env.is_some() {
            return invocation;
        }
        let env = self.env.clone();
        invocation.with_secret_env(Some(env))
    }
}

impl<B: Backend> windlass_protocol::Backend for ForwardSecretEnv<B> {
    type Event = dispatcher_core::events::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.inner.invoke(self.attach(invocation))
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        self.inner.spawn_job(self.attach(invocation))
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

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        self.inner.subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.inner.open_workspaces()
    }
}

fn report(connected: &Connected, bypassed: bool) {
    let local = local_build();
    if let Some(message) = outcome_message(&connected.outcome, &connected.init, &local, bypassed) {
        eprintln!("{message}");
    }
}

/// The one stderr line for what [`check_build`] found, if any. `init` is
/// the connection it returned (the new daemon after a restart); `bypassed`
/// says whether a busy daemon is bypassed (the command runs in-process) or
/// kept.
pub fn outcome_message(
    outcome: &Outcome,
    init: &InitializeResult,
    local: &BuildInfo,
    bypassed: bool,
) -> Option<String> {
    let daemon = &init.server;
    match outcome {
        Outcome::Current => None,
        Outcome::Restarted { was } => Some(format!(
            "restarted the daemon (was {}, now {})",
            was.label(),
            daemon.label()
        )),
        Outcome::Busy { busy } => {
            let what = format!(
                "the daemon (pid {}) is outdated ({}; this dispatch is {}) but busy ({})",
                daemon.pid,
                daemon.label(),
                local.label(),
                busy.join(", ")
            );
            Some(if bypassed {
                format!(
                    "notice: {what}; running this command in-process. Restart it once it is \
                     idle with `dispatch daemon stop`"
                )
            } else {
                format!(
                    "warning: {what}; using it anyway. Restart it later with `dispatch daemon stop`"
                )
            })
        }
        Outcome::NotOlder(freshness) => Some(not_older_message(*freshness, daemon, local)),
    }
}

fn not_older_message(freshness: Freshness, daemon: &ServerInfo, local: &BuildInfo) -> String {
    let ours = local
        .exe
        .as_ref()
        .map_or_else(|| "?".to_owned(), |p| p.display().to_string());
    let theirs = daemon
        .exe
        .as_ref()
        .map_or_else(|| "?".to_owned(), |p| p.display().to_string());
    if freshness == Freshness::Newer {
        let on_path = first_on_path("dispatch")
            .map_or_else(|| "none".to_owned(), |p| p.display().to_string());
        format!(
            "warning: the daemon ({}, {theirs}) is newer than this dispatch ({}, {ours}); \
             not restarting it. First dispatch on PATH: {on_path}",
            daemon.label(),
            local.label(),
        )
    } else {
        format!(
            "warning: the daemon runs another build ({}, {theirs}) than this dispatch ({}, \
             {ours}) and it isn't older; not restarting it (`dispatch daemon stop` would)",
            daemon.label(),
            local.label(),
        )
    }
}

/// The first `name` on `$PATH`.
fn first_on_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// The in-process host: the default one, except for the secret store
/// ([`secrets_from_env`]).
pub fn embedded_host() -> anyhow::Result<Host> {
    embedded_host_with(ApprovalMode::default())
}

/// [`embedded_host`] with an approval mode.
pub fn embedded_host_with(approvals: ApprovalMode) -> anyhow::Result<Host> {
    let mut builder = Host::builder().approvals(approvals);
    if let Some(path) = dispatcher_host::known_workspaces_path() {
        builder = builder.known_workspaces_file(path);
    }
    if let Some(choice) = secrets_from_env()? {
        builder = builder.secrets(choice);
    }
    if let (Some(exe), Ok(socket)) = (
        native_host_exe(),
        dispatcher_protocol::DISPATCHER.default_socket_path(),
    ) {
        builder = builder.native_host(exe, socket);
    }
    Ok(builder.build()?)
}

/// This `dispatch`, as a path that survives upgrades: what a
/// native-messaging host installed by `browser.host.install` runs.
pub fn native_host_exe() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(crate::stable_exe::stabilize(
        &exe.canonicalize().unwrap_or(exe),
    ))
}

/// The secret store `$DISPATCHER_SECRETS` asks for: `None` for the default
/// chain (`keychain`, empty or unset), `env` for `DISPATCHER_SECRET_*` only,
/// `memory` for an empty in-process store (tests of the write path). Both
/// keep the process away from the OS keychain.
pub fn secrets_from_env() -> anyhow::Result<Option<SecretStoreChoice>> {
    match std::env::var(SECRETS_ENV).as_deref() {
        Ok("env") => Ok(Some(SecretStoreChoice::Custom(Arc::new(
            EnvSecretStore::new(),
        )))),
        Ok("memory") => Ok(Some(SecretStoreChoice::Memory)),
        Ok("keychain") | Ok("") | Err(_) => Ok(None),
        Ok(other) => {
            anyhow::bail!("{SECRETS_ENV} must be `keychain`, `env` or `memory`, not {other:?}")
        }
    }
}
