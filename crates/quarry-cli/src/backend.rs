//! Where a command's actions run: the daemon over its socket, or a
//! registry in this process. Behavior is the same either way, except that
//! only the daemon can wait for an approval.
//!
//! Modelled on dispatcher-cli's `backend.rs` and `daemon_spawn.rs`, which
//! Quarry can't reuse: they live in Dispatcher's binary crate
//! (docs/plans/quarry-friction.md, F20).
//!
//! - Auto (default): embedded when `$CI` is set (and no agent runs us);
//!   else the daemon if one answers on the socket, else embedded. Never
//!   starts a daemon: a one-shot command must not leave a background
//!   process behind.
//! - `--daemon`: the daemon, started if needed.
//! - `--no-daemon`: embedded.
//!
//! A daemon of another build is replaced when it is outdated and idle
//! (`replace_if_outdated`); outdated and busy, Auto runs embedded.

use std::io;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use quarry_core::{Options, Registry, WorkspaceHandle};
use quarry_daemon::{CallDefaults, QUARRY, QuarryBackend};
use windlass_cli::{AgentDetector, Detection};
use windlass_core::action::AuditSink;
use windlass_core::file_audit::FileAudit;
use windlass_protocol::{
    BuildInfo, Client, ClientError, ClientInfo, ClientKind, InitializeResult, Outcome,
    RegistryBackend, connect_or_spawn_with, prepare_socket_dir, replace_if_outdated,
};

use crate::secrets;

/// Where the audit log goes, instead of `<state dir>/quarry/audit.jsonl`.
pub const AUDIT_ENV: &str = "QUARRY_AUDIT_LOG";

/// How long [`connect_or_start`] waits for a new daemon.
pub const START_TIMEOUT: Duration = Duration::from_secs(5);

/// How long each step of replacing an outdated daemon may take.
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(15);

/// Where actions run (`--daemon`, `--no-daemon`, or neither).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Auto,
    Daemon,
    Embedded,
}

impl Mode {
    pub fn from_flags(daemon: bool, no_daemon: bool) -> Self {
        match (daemon, no_daemon) {
            (true, _) => Self::Daemon,
            (_, true) => Self::Embedded,
            _ => Self::Auto,
        }
    }
}

/// A backend, and whether it is the daemon.
pub struct Opened {
    pub backend: Arc<QuarryBackend>,
    /// The daemon's pid, or `None` in-process.
    pub daemon: Option<u32>,
}

/// The coding agent running `quarry`, if any (`QUARRY_CALLER` or a
/// harness's own variables).
pub fn detected_agent() -> Option<Detection> {
    AgentDetector::for_identity(&QUARRY).detect_process()
}

/// The audit log: `$QUARRY_AUDIT_LOG`, else `<state dir>/quarry/audit.jsonl`.
pub fn audit_path() -> Option<PathBuf> {
    std::env::var_os(AUDIT_ENV)
        .map(PathBuf::from)
        .or_else(|| QUARRY.audit_path())
}

/// This process's audit log, opened on first use.
static AUDIT: OnceLock<Option<Arc<FileAudit>>> = OnceLock::new();

/// The audit sink both the CLI and the daemon use (`None` without a state
/// directory, or when the log can't be opened).
pub fn audit_sink() -> Option<Arc<dyn AuditSink>> {
    let audit = AUDIT.get_or_init(|| {
        let path = audit_path()?;
        match quarry_core::audit::file_audit(&path) {
            Ok(audit) => Some(Arc::new(audit)),
            Err(e) => {
                eprintln!("quarry: cannot open the audit log {}: {e}", path.display());
                None
            }
        }
    });
    audit.clone().map(|a| a as Arc<dyn AuditSink>)
}

/// Waits until every audit record is written: the log is written on a
/// background thread that exiting the process would cut short.
pub fn flush_audit() {
    if let Some(Some(audit)) = AUDIT.get() {
        audit.flush();
    }
}

/// The in-process registry, on the workspace `root` (if one was found).
/// No approval broker: an `ask` fails with `approval_required`.
pub fn embedded_registry(root: Option<&Path>) -> anyhow::Result<Arc<Registry>> {
    quarry_core::build(Options {
        workspace: root.map_or_else(WorkspaceHandle::none, WorkspaceHandle::new),
        secrets: secrets::secret_store(),
        known: quarry_daemon::known_workspaces(),
        policy_file: quarry_daemon::policy_path(),
        audit: audit_sink(),
        approvals: None,
    })
    .context("internal error: cannot build Quarry's registry")
}

fn ci() -> bool {
    std::env::var_os("CI").is_some_and(|v| !v.is_empty())
}

/// A backend in `mode`, on the workspace `root`. Inside a tokio runtime.
pub async fn open(
    mode: Mode,
    socket: &Path,
    root: Option<&Path>,
    verbose: u8,
) -> anyhow::Result<Opened> {
    let embedded = || -> anyhow::Result<Opened> {
        let registry = embedded_registry(root)?;
        Ok(Opened {
            backend: Arc::new(RegistryBackend::tokio(registry)),
            daemon: None,
        })
    };
    let spawn = SpawnOptions {
        verbose,
        ..SpawnOptions::default()
    };
    let connected = match mode {
        Mode::Embedded => return embedded(),
        // Cursor's agent terminals set `CI=1`: an agent still prefers the
        // user's daemon, where its approvals can be answered.
        Mode::Auto if ci() && detected_agent().is_none() => return embedded(),
        Mode::Auto => {
            let Some((client, init)) = connect(socket).await? else {
                return embedded();
            };
            let connected = match check_build(client, init, socket, &spawn, client_info()).await {
                Ok(connected) => connected,
                Err(error) => {
                    eprintln!("warning: {error:#}; running this command in-process");
                    return embedded();
                }
            };
            if let Outcome::Busy { busy } = &connected.outcome {
                eprintln!(
                    "notice: the daemon (pid {}) is outdated but busy ({}); running this \
                     command in-process. Restart it once it is idle with `quarry daemon stop`",
                    connected.init.server.pid,
                    busy.join(", ")
                );
                return embedded();
            }
            connected
        }
        Mode::Daemon => connect_or_start(socket, &spawn, client_info()).await?,
    };
    report(&connected);
    let pid = connected.init.server.pid;
    let backend = CallDefaults::new(Arc::new(connected.client))
        .workspace(root.map(|r| r.display().to_string()))
        .secret_env(Some(CallDefaults::process_secret_env()));
    Ok(Opened {
        backend: Arc::new(backend),
        daemon: Some(pid),
    })
}

/// How the daemon is spawned.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    /// Passed as `--idle-timeout`.
    pub idle_timeout: Option<String>,
    /// Passed as that many `-v`.
    pub verbose: u8,
}

/// Who the CLI is in `initialize`: `cli`, or `agent_cli` named after the
/// harness when a coding agent runs `quarry`, so the daemon applies the
/// approval policy.
pub fn client_info() -> ClientInfo {
    let version = env!("CARGO_PKG_VERSION");
    match detected_agent() {
        Some(agent) => ClientInfo::new(agent.harness, ClientKind::AgentCli, version),
        None => ClientInfo::new("quarry-cli", ClientKind::Cli, version),
    }
}

/// This build, as the daemon it would start sees itself.
pub fn local_build() -> BuildInfo {
    BuildInfo::current_for(&QUARRY)
}

/// Starts `quarry daemon run --detached --socket <socket>` in its own
/// process group, stderr appended to the log next to the socket, and
/// returns at once.
pub fn spawn_daemon(socket: &Path, options: &SpawnOptions) -> io::Result<u32> {
    use std::os::unix::fs::OpenOptionsExt;
    let exe = std::env::current_exe()?;
    prepare_socket_dir(socket)?;
    let stderr = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(quarry_daemon::log_path(socket))
        .map_or_else(|_| Stdio::null(), Stdio::from);
    let mut command = Command::new(exe);
    command
        .args(["daemon", "run", "--detached", "--socket"])
        .arg(socket);
    if let Some(idle) = &options.idle_timeout {
        command.args(["--idle-timeout", idle]);
    }
    for _ in 0..options.verbose {
        command.arg("-v");
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr)
        .process_group(0)
        .spawn()?;
    let pid = child.id();
    // Reap it, so it never lingers as a zombie of a long-lived `quarry mcp`.
    std::thread::Builder::new()
        .name("quarry-daemon-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(pid)
}

/// Connects to a running daemon and initializes as the CLI. `None` if
/// nothing listens on `socket`.
pub async fn connect(
    socket: &Path,
) -> anyhow::Result<Option<(Client<quarry_core::QuarryEvent>, InitializeResult)>> {
    let client = match Client::connect(socket).await {
        Ok(client) => client,
        Err(ClientError::Connect { .. }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let init = client
        .initialize(client_info())
        .await
        .context("the daemon refused the handshake")?;
    Ok(Some((client, init)))
}

/// A connection from [`connect_or_start`] or [`check_build`].
#[derive(Debug)]
pub struct Connected {
    pub client: Client<quarry_core::QuarryEvent>,
    pub init: InitializeResult,
    /// Whether this call started the daemon (or replaced an outdated one).
    pub started: bool,
    pub outcome: Outcome,
}

/// Connects to the daemon, starting it if nothing answers, and initializes
/// the connection as `info`.
pub async fn connect_or_start(
    socket: &Path,
    options: &SpawnOptions,
    info: ClientInfo,
) -> anyhow::Result<Connected> {
    let mut started = false;
    // A daemon still winding down delays the new one: wait as long as a
    // restart does.
    let budget = if quarry_daemon::lock_holder(socket).is_some() {
        RESTART_TIMEOUT
    } else {
        START_TIMEOUT
    };
    let client = connect_or_spawn_with(
        socket,
        || {
            spawn_daemon(socket, options)?;
            started = true;
            Ok(())
        },
        budget,
    )
    .await
    .with_context(|| {
        format!(
            "the daemon didn't answer on {} within {}s; see {}",
            socket.display(),
            budget.as_secs(),
            quarry_daemon::log_path(socket).display()
        )
    })?;
    let init = client
        .initialize(info.clone())
        .await
        .context("the daemon refused the handshake")?;
    if started {
        return Ok(Connected {
            client,
            init,
            started,
            outcome: Outcome::Current,
        });
    }
    check_build(client, init, socket, options, info).await
}

/// Replaces the daemon behind `client` if it is an older build and idle.
pub async fn check_build(
    client: Client<quarry_core::QuarryEvent>,
    init: InitializeResult,
    socket: &Path,
    options: &SpawnOptions,
    info: ClientInfo,
) -> anyhow::Result<Connected> {
    let mut started = false;
    let checked = replace_if_outdated(
        client,
        init,
        socket,
        &local_build(),
        info,
        || {
            spawn_daemon(socket, options)?;
            started = true;
            Ok(())
        },
        RESTART_TIMEOUT,
    )
    .await
    .with_context(|| {
        format!(
            "cannot restart the outdated daemon; see {}",
            quarry_daemon::log_path(socket).display()
        )
    })?;
    Ok(Connected {
        client: checked.client,
        init: checked.init,
        started,
        outcome: checked.outcome,
    })
}

/// One stderr line for an upgrade or a mismatch, if any.
pub fn report(connected: &Connected) {
    let daemon = &connected.init.server;
    match &connected.outcome {
        Outcome::Current | Outcome::Busy { .. } => {}
        Outcome::Restarted { was } => eprintln!(
            "restarted the daemon (was {}, now {})",
            was.label(),
            daemon.label()
        ),
        Outcome::NotOlder(_) => eprintln!(
            "warning: the daemon (pid {}) runs another build ({}) than this quarry ({}) and it \
             isn't older; not restarting it (`quarry daemon stop` would)",
            daemon.pid,
            daemon.label(),
            local_build().label()
        ),
    }
}
