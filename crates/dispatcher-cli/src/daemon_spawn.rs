//! Finding, starting and connecting to the daemon. `dispatch daemon start`
//! uses this, and so does any command that auto-starts the daemon
//! ([`connect_or_start`]). [`check_build`] replaces a daemon started by
//! another (older) build when it is idle (ARCHITECTURE.md §2b, "Upgrades").
//!
//! The daemon is this same binary: `dispatch daemon run --detached`, in its
//! own process group (so a Ctrl-C in the terminal doesn't reach it), with
//! stdin/stdout on `/dev/null` and stderr appended to `daemon.log` next to
//! the socket (panics land there; `tracing` output goes to the same file).

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use dispatcher_protocol::{Client, connect_or_spawn_with, replace_if_outdated};
use windlass_protocol::{
    BuildInfo, ClientError, ClientInfo, ClientKind, InitializeResult, Outcome, prepare_socket_dir,
};

/// How long [`connect_or_start`] waits for a freshly spawned daemon.
pub const START_TIMEOUT: Duration = Duration::from_secs(5);

/// How long each step of replacing an outdated daemon may take: the old one
/// may take several seconds to wind down (jobs, MCP servers, browsers)
/// before its replacement can take the lock and answer.
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(15);

/// How the daemon is spawned.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    /// The binary to run; defaults to the current executable, through
    /// [`stabilize`](crate::stable_exe::stabilize) so a Homebrew install
    /// starts `<prefix>/bin/dispatch` rather than a versioned Cellar path.
    pub exe: Option<PathBuf>,
    /// Passed as `--idle-timeout` (seconds or `never`); `None` keeps the
    /// daemon's default.
    pub idle_timeout: Option<String>,
    /// Passed as that many `-v` flags.
    pub verbose: u8,
}

/// A daemon process started by [`spawn_daemon`].
#[derive(Debug, Clone)]
pub struct SpawnedDaemon {
    pub pid: u32,
    /// Set if the process has exited (a reaper thread waits on it, so it
    /// never lingers as a zombie in a long-lived parent such as the app).
    pub exited: Arc<OnceLock<ExitStatus>>,
}

/// The identity the CLI uses in `initialize`: `cli`, or `agent_cli` with
/// the harness as its name when a coding agent runs this `dispatch`
/// ([`crate::agent_caller`]), so the daemon applies the approval rules.
pub fn cli_client_info() -> ClientInfo {
    match crate::agent_caller::detected() {
        Some(agent) => ClientInfo::new(
            agent.harness.clone(),
            ClientKind::AgentCli,
            env!("CARGO_PKG_VERSION"),
        ),
        None => ClientInfo::new("dispatch-cli", ClientKind::Cli, env!("CARGO_PKG_VERSION")),
    }
}

/// This build, as the daemon it would start sees itself.
pub fn local_build() -> BuildInfo {
    BuildInfo::current_for(&dispatcher_protocol::DISPATCHER)
}

/// Starts `dispatch daemon run --detached --socket <socket>` in the
/// background and returns at once (it does not wait for the socket).
pub fn spawn_daemon(socket: &Path, options: &SpawnOptions) -> io::Result<SpawnedDaemon> {
    let exe = match &options.exe {
        Some(exe) => exe.clone(),
        None => crate::stable_exe::stabilize(&std::env::current_exe()?),
    };
    prepare_socket_dir(socket)?;
    let log = dispatcher_daemon::log_path(socket);
    let stderr = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log)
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
    let exited: Arc<OnceLock<ExitStatus>> = Arc::default();
    let reaped = Arc::clone(&exited);
    std::thread::Builder::new()
        .name("dispatcher-daemon-reaper".into())
        .spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = reaped.set(status);
            }
        })?;
    Ok(SpawnedDaemon { pid, exited })
}

/// Connects to a running daemon and initializes the connection. `None` if
/// nothing is listening on `socket`.
pub async fn connect(socket: &Path) -> anyhow::Result<Option<(Client, InitializeResult)>> {
    let client = match Client::connect(socket).await {
        Ok(client) => client,
        Err(ClientError::Connect { .. }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let init = client
        .initialize(cli_client_info())
        .await
        .context("the daemon refused the handshake")?;
    Ok(Some((client, init)))
}

/// A connection from [`connect_or_start`].
#[derive(Debug)]
pub struct Connected {
    pub client: Client,
    pub init: InitializeResult,
    /// The daemon this call started, if it wasn't already running (or
    /// replaced an outdated one).
    pub spawned: Option<SpawnedDaemon>,
    /// What [`check_build`] found; [`Outcome::Current`] for a daemon this
    /// call started.
    pub outcome: Outcome,
}

/// Connects to the daemon on `socket`, starting it first if nothing answers,
/// and initializes the connection. Waits up to [`START_TIMEOUT`] for a new
/// daemon. This is the auto-spawn path for every remote command.
pub async fn connect_or_start(socket: &Path, options: &SpawnOptions) -> anyhow::Result<Connected> {
    connect_or_start_as(socket, options, cli_client_info()).await
}

/// [`connect_or_start`], initializing the connection as `client` instead of
/// the CLI. `dispatch mcp` connects as `mcp` with the MCP client's name, so
/// the daemon's policy and audit see that client.
pub async fn connect_or_start_as(
    socket: &Path,
    options: &SpawnOptions,
    client: ClientInfo,
) -> anyhow::Result<Connected> {
    let mut spawned = None;
    // A daemon that is still winding down (its socket gone, its lock held)
    // delays the new one until it lets go: wait as long as a restart does.
    let budget = if dispatcher_daemon::lock_holder(socket).is_some() {
        RESTART_TIMEOUT
    } else {
        START_TIMEOUT
    };
    let connected = connect_or_spawn_with(
        socket,
        || {
            spawned = Some(spawn_daemon(socket, options)?);
            Ok(())
        },
        budget,
    )
    .await;
    let connection = match connected {
        Ok(connection) => connection,
        Err(e) => {
            let log = dispatcher_daemon::log_path(socket);
            let exited = spawned.as_ref().and_then(|s| s.exited.get().copied());
            return Err(match exited {
                Some(status) => anyhow::anyhow!(
                    "the daemon exited ({status}) before it was ready; see {}",
                    log.display()
                ),
                None => anyhow::Error::new(e).context(format!(
                    "the daemon didn't answer on {} within {}s; see {}",
                    socket.display(),
                    budget.as_secs(),
                    log.display()
                )),
            });
        }
    };
    let init = connection
        .initialize(client.clone())
        .await
        .context("the daemon refused the handshake")?;
    if spawned.is_some() {
        return Ok(Connected {
            client: connection,
            init,
            spawned,
            outcome: Outcome::Current,
        });
    }
    check_build(connection, init, socket, options, client).await
}

/// Replaces the daemon behind `client` if it is an older build and idle,
/// starting this build in its place ([`replace_if_outdated`]); otherwise
/// keeps the connection. Reporting the [`Outcome`] is the caller's job.
pub async fn check_build(
    client: Client,
    init: InitializeResult,
    socket: &Path,
    options: &SpawnOptions,
    info: ClientInfo,
) -> anyhow::Result<Connected> {
    let mut spawned = None;
    let checked = replace_if_outdated(
        client,
        init,
        socket,
        &local_build(),
        info,
        || {
            spawned = Some(spawn_daemon(socket, options)?);
            Ok(())
        },
        RESTART_TIMEOUT,
    )
    .await
    .with_context(|| {
        format!(
            "cannot restart the outdated daemon; see {}",
            dispatcher_daemon::log_path(socket).display()
        )
    })?;
    Ok(Connected {
        client: checked.client,
        init: checked.init,
        spawned,
        outcome: checked.outcome,
    })
}
