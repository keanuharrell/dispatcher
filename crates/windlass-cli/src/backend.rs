//! A backend for commands that invoke actions: the daemon over its socket,
//! or the product's in-process host. Behaviour is identical either way.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;
use windlass_core::Product;
use windlass_core::action::{ActionError, ActionSpec, Invocation, Job, JobId};
use windlass_core::secrets::CallerSecretEnv;
use windlass_protocol::{
    Backend, BuildInfo, EventStream, Freshness, InitializeResult, Outcome, ServerInfo, WireEvent,
};

use crate::CliApp;
use crate::agent_backend::AgentCliBackend;
use crate::spawn::{
    Connected, SpawnOptions, check_build, connect_as, connect_or_start_as, local_build,
};

/// A shared backend of events `E`.
pub type DynBackend<E> = Arc<dyn Backend<Event = E>>;

/// Where actions run (`--daemon`, `--no-daemon`, or neither).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendMode {
    /// Embedded when `$CI` is set. Otherwise the daemon if one answers on
    /// the socket (so the app sees CLI calls live), else embedded. Never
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
    /// The mode chosen by the global flags (exclusive).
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
    /// the daemon (jobs, sessions).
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
pub struct OpenedBackend<E> {
    pub backend: DynBackend<E>,
    pub kind: BackendKind,
}

impl<E> Clone for OpenedBackend<E> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            kind: self.kind.clone(),
        }
    }
}

impl<E> fmt::Debug for OpenedBackend<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedBackend")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

/// Whether `$CI` is set (and not empty).
pub fn ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// A backend in `mode`. Must be called inside a tokio runtime (the remote
/// client spawns its connection tasks on it).
///
/// - Embedded: `embedded()`, the product's in-process host.
/// - Daemon: [`connect_or_start`] on `socket`.
/// - Auto: embedded if `$CI` is set (unless a coding agent runs the CLI:
///   its approvals can only be answered in the daemon); else [`connect`]
///   on `socket`, falling back to embedded if nothing answers.
///
/// A daemon of another build goes through [`check_build`]: restarted when
/// outdated and idle; when outdated and busy, Auto runs embedded (or keeps
/// it, with [`BusyDaemon::Keep`]) and Daemon keeps it; a newer daemon is
/// kept. Each case prints one line on stderr ([`outcome_message`]).
///
/// A daemon connection forwards this shell's secret variables
/// ([`ForwardSecretEnv`]). When a coding agent runs the CLI, the backend
/// is wrapped in an [`AgentCliBackend`]. The choice is logged at info level.
pub async fn open_backend<P>(
    app: &CliApp,
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    busy: BusyDaemon,
    embedded: impl FnOnce() -> anyhow::Result<DynBackend<P::Event>>,
) -> anyhow::Result<OpenedBackend<P::Event>>
where
    P: Product,
    P::Event: WireEvent,
{
    open_backend_at::<P>(app, mode, socket, spawn, busy, None, embedded).await
}

/// [`open_backend`] for a command that runs in the workspace `root`: a
/// daemon connection names it as its client root
/// ([`CliApp::client_info_at`]), so the daemon's handlers see it as
/// `ActionContext::client_root`. Give the in-process backend the same root
/// (`RegistryBackend::with_client_root`), and actions read
/// `cx.client_root()` whichever ran them.
pub async fn open_backend_at<P>(
    app: &CliApp,
    mode: BackendMode,
    socket: &Path,
    spawn: &SpawnOptions,
    busy: BusyDaemon,
    root: Option<&Path>,
    embedded: impl FnOnce() -> anyhow::Result<DynBackend<P::Event>>,
) -> anyhow::Result<OpenedBackend<P::Event>>
where
    P: Product,
    P::Event: WireEvent,
{
    let info = app.client_info_at(root);
    enum Choice<E> {
        Embedded(EmbeddedReason),
        Daemon(Box<Connected<E>>),
    }
    let choice = match mode {
        BackendMode::Embedded => Choice::Embedded(EmbeddedReason::Requested),
        // Cursor's agent terminals set `CI=1`: an agent's call still
        // prefers the user's daemon, where its approvals can be answered.
        BackendMode::Auto if ci() && app.detected().is_none() => {
            Choice::Embedded(EmbeddedReason::Ci)
        }
        BackendMode::Auto => match connect_as::<P::Event>(socket, info.clone()).await {
            Ok(Some((client, init))) => {
                match check_build(app, client, init, socket, spawn, info).await {
                    Ok(connected) => {
                        let bypass = busy == BusyDaemon::RunInProcess
                            && matches!(connected.outcome, Outcome::Busy { .. });
                        report(app, &connected, bypass);
                        if bypass {
                            Choice::Embedded(EmbeddedReason::OutdatedDaemon)
                        } else {
                            Choice::Daemon(Box::new(connected))
                        }
                    }
                    // The old daemon may be gone already: carry on
                    // without one rather than fail the command.
                    Err(error) => {
                        eprintln!("warning: {error:#}; running this command in-process");
                        Choice::Embedded(EmbeddedReason::NoDaemon)
                    }
                }
            }
            Ok(None) => Choice::Embedded(EmbeddedReason::NoDaemon),
            Err(error) => {
                tracing::warn!(%error, socket = %socket.display(), "the daemon socket answered but the handshake failed; running embedded");
                Choice::Embedded(EmbeddedReason::NoDaemon)
            }
        },
        BackendMode::Daemon => {
            let connected = connect_or_start_as(app, socket, spawn, info).await?;
            report(app, &connected, false);
            Choice::Daemon(Box::new(connected))
        }
    };
    let opened = match choice {
        Choice::Embedded(reason) => OpenedBackend {
            backend: embedded()?,
            kind: BackendKind::Embedded(reason),
        },
        Choice::Daemon(connected) => daemon(app, *connected),
    };
    tracing::info!(socket = %socket.display(), "backend: {}", opened.kind);
    Ok(match app.detected() {
        Some(agent) => {
            tracing::info!(harness = %agent.harness, variable = agent.variable.as_str(), "running as an agent caller");
            let embedded = !opened.kind.is_daemon();
            OpenedBackend {
                backend: Arc::new(AgentCliBackend::<P>::new(
                    app.clone(),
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

fn daemon<E: WireEvent>(app: &CliApp, connected: Connected<E>) -> OpenedBackend<E> {
    OpenedBackend {
        kind: BackendKind::Daemon {
            pid: connected.init.server.pid,
            started: connected.spawned.is_some(),
        },
        backend: Arc::new(ForwardSecretEnv::new(
            connected.client,
            &app.identity.secret_env_prefix(),
        )),
    }
}

/// A daemon connection that sends this shell's secret variables
/// (`<PREFIX>_SECRET_*`) with every invocation, so they win over the
/// daemon's own environment and a secret resolves exactly as it would
/// in-process. The values travel only over the user's private socket and
/// are never logged.
#[derive(Debug)]
pub struct ForwardSecretEnv<B> {
    inner: B,
    env: CallerSecretEnv,
}

impl<B> ForwardSecretEnv<B> {
    /// Forwards this process's variables starting with `prefix`.
    pub fn new(inner: B, prefix: &str) -> Self {
        Self::with_env(inner, CallerSecretEnv::from_process_env_with_prefix(prefix))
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

impl<B: Backend> Backend for ForwardSecretEnv<B> {
    type Event = B::Event;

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

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Self::Event>, ActionError>> {
        self.inner.subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.inner.open_workspaces()
    }
}

fn report<E>(app: &CliApp, connected: &Connected<E>, bypassed: bool) {
    let local = local_build(app);
    if let Some(message) =
        outcome_message(app, &connected.outcome, &connected.init, &local, bypassed)
    {
        eprintln!("{message}");
    }
}

/// The one stderr line for what [`check_build`] found, if any. `init` is
/// the connection it returned (the new daemon after a restart); `bypassed`
/// says whether a busy daemon is bypassed (the command runs in-process) or
/// kept.
pub fn outcome_message(
    app: &CliApp,
    outcome: &Outcome,
    init: &InitializeResult,
    local: &BuildInfo,
    bypassed: bool,
) -> Option<String> {
    let program = app.program;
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
                "the daemon (pid {}) is outdated ({}; this {program} is {}) but busy ({})",
                daemon.pid,
                daemon.label(),
                local.label(),
                busy.join(", ")
            );
            Some(if bypassed {
                format!(
                    "notice: {what}; running this command in-process. Restart it once it is \
                     idle with `{program} daemon stop`"
                )
            } else {
                format!(
                    "warning: {what}; using it anyway. Restart it later with `{program} daemon stop`"
                )
            })
        }
        Outcome::NotOlder(freshness) => Some(not_older_message(app, *freshness, daemon, local)),
    }
}

fn not_older_message(
    app: &CliApp,
    freshness: Freshness,
    daemon: &ServerInfo,
    local: &BuildInfo,
) -> String {
    let program = app.program;
    let ours = local
        .exe
        .as_ref()
        .map_or_else(|| "?".to_owned(), |p| p.display().to_string());
    let theirs = daemon
        .exe
        .as_ref()
        .map_or_else(|| "?".to_owned(), |p| p.display().to_string());
    if freshness == Freshness::Newer {
        let on_path =
            first_on_path(program).map_or_else(|| "none".to_owned(), |p| p.display().to_string());
        format!(
            "warning: the daemon ({}, {theirs}) is newer than this {program} ({}, {ours}); \
             not restarting it. First {program} on PATH: {on_path}",
            daemon.label(),
            local.label(),
        )
    } else {
        format!(
            "warning: the daemon runs another build ({}, {theirs}) than this {program} ({}, \
             {ours}) and it isn't older; not restarting it (`{program} daemon stop` would)",
            daemon.label(),
            local.label(),
        )
    }
}

/// The first `name` on `$PATH`.
fn first_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}
