//! Finding, starting and connecting to the daemon. `<program> daemon start`
//! uses this, and so does any command that auto-starts the daemon
//! ([`connect_or_start`]). [`check_build`] replaces a daemon started by
//! another (older) build when it is idle.
//!
//! The daemon is the CLI's own binary: `<program> daemon run --detached
//! --socket <socket>`, in its own process group (so a Ctrl-C in the
//! terminal doesn't reach it), with stdin/stdout on `/dev/null` and stderr
//! appended to the log next to the socket.

use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Context;
use windlass_protocol::{
    BuildInfo, Client, ClientError, ClientInfo, InitializeResult, Outcome, WireEvent,
    connect_or_spawn_with, prepare_socket_dir, replace_if_outdated,
};

use crate::CliApp;

/// How long [`connect_or_start`] waits for a freshly spawned daemon.
pub const START_TIMEOUT: Duration = Duration::from_secs(5);

/// How long each step of replacing an outdated daemon may take: the old one
/// may take several seconds to wind down before its replacement can take
/// the lock and answer.
pub const RESTART_TIMEOUT: Duration = Duration::from_secs(15);

/// How the daemon is spawned.
#[derive(Debug, Clone, Default)]
pub struct SpawnOptions {
    /// The binary to run; defaults to the current executable, through
    /// [`CliApp::stable_exe`].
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
    /// never lingers as a zombie in a long-lived parent).
    pub exited: Arc<OnceLock<ExitStatus>>,
}

/// This build, as the daemon it would start sees itself. Computed once per
/// process ([`BuildInfo::current_for`]): if an upgrade replaces the binary
/// while it runs, it still knows it is the old build.
pub fn local_build(app: &CliApp) -> BuildInfo {
    BuildInfo::current_for(&app.identity)
}

/// Starts `<program> daemon run --detached --socket <socket>` in the
/// background and returns at once (it does not wait for the socket).
pub fn spawn_daemon(
    app: &CliApp,
    socket: &Path,
    options: &SpawnOptions,
) -> io::Result<SpawnedDaemon> {
    let exe = match &options.exe {
        Some(exe) => exe.clone(),
        None => (app.stable_exe)(&std::env::current_exe()?),
    };
    prepare_socket_dir(socket)?;
    let log = windlass_daemon::log_path(socket);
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
        .name(format!("{}-daemon-reaper", app.identity.name))
        .spawn(move || {
            if let Ok(status) = child.wait() {
                let _ = reaped.set(status);
            }
        })?;
    Ok(SpawnedDaemon { pid, exited })
}

/// Connects to a running daemon and initializes the connection as the CLI
/// ([`CliApp::client_info`]). `None` if nothing is listening on `socket`.
pub async fn connect<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
) -> anyhow::Result<Option<(Client<E>, InitializeResult)>> {
    connect_as(socket, app.client_info()).await
}

/// [`connect`], initializing the connection as `client` (the CLI with a
/// client root, say: [`CliApp::client_info_at`]).
pub async fn connect_as<E: WireEvent>(
    socket: &Path,
    client: ClientInfo,
) -> anyhow::Result<Option<(Client<E>, InitializeResult)>> {
    let connection = match Client::connect(socket).await {
        Ok(connection) => connection,
        Err(ClientError::Connect { .. }) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let init = connection
        .initialize(client)
        .await
        .context("the daemon refused the handshake")?;
    Ok(Some((connection, init)))
}

/// A connection from [`connect_or_start`].
#[derive(Debug)]
pub struct Connected<E> {
    pub client: Client<E>,
    pub init: InitializeResult,
    /// The daemon this call started, if it wasn't already running (or
    /// replaced an outdated one).
    pub spawned: Option<SpawnedDaemon>,
    /// What [`check_build`] found; [`Outcome::Current`] for a daemon this
    /// call started.
    pub outcome: Outcome,
}

/// Connects to the daemon on `socket`, starting it first if nothing
/// answers, and initializes the connection as the CLI. Waits up to
/// [`START_TIMEOUT`] for a new daemon.
pub async fn connect_or_start<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    options: &SpawnOptions,
) -> anyhow::Result<Connected<E>> {
    connect_or_start_as(app, socket, options, app.client_info()).await
}

/// [`connect_or_start`], initializing the connection as `client` instead
/// of the CLI (an MCP proxy connects as `mcp` with its client's name).
pub async fn connect_or_start_as<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    options: &SpawnOptions,
    client: ClientInfo,
) -> anyhow::Result<Connected<E>> {
    let mut spawned = None;
    // A daemon that is still winding down (its socket gone, its lock held)
    // delays the new one until it lets go: wait as long as a restart does.
    let budget = if windlass_daemon::lock_holder(socket).is_some() {
        RESTART_TIMEOUT
    } else {
        START_TIMEOUT
    };
    let connected = connect_or_spawn_with(
        socket,
        || {
            spawned = Some(spawn_daemon(app, socket, options)?);
            Ok(())
        },
        budget,
    )
    .await;
    let connection = match connected {
        Ok(connection) => connection,
        Err(e) => {
            let log = windlass_daemon::log_path(socket);
            let exited = spawned.as_ref().and_then(|s| s.exited.get().copied());
            return Err(match exited {
                Some(status) => match last_error(&log, &app.error_prefix) {
                    Some(error) => anyhow::anyhow!(
                        "the daemon exited ({status}) before it was ready: {error}; see {}",
                        log.display()
                    ),
                    None => anyhow::anyhow!(
                        "the daemon exited ({status}) before it was ready; see {}",
                        log.display()
                    ),
                },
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
    check_build(app, connection, init, socket, options, client).await
}

/// The last line of the daemon's log that starts with `prefix` (what a
/// daemon that failed to start printed last: `run_main` writes
/// `<error prefix><error>` to stderr, which is the log), without it.
pub fn last_error(log: &Path, prefix: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 16 * 1024;
    let mut file = std::fs::File::open(log).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    String::from_utf8_lossy(&tail)
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(prefix))
        .map(|error| error.trim().to_owned())
        .filter(|error| !error.is_empty())
}

/// Replaces the daemon behind `client` if it is an older build and idle,
/// starting this build in its place ([`replace_if_outdated`]); otherwise
/// keeps the connection. Reporting the [`Outcome`] is the caller's job
/// ([`outcome_message`](crate::backend::outcome_message)).
pub async fn check_build<E: WireEvent>(
    app: &CliApp,
    client: Client<E>,
    init: InitializeResult,
    socket: &Path,
    options: &SpawnOptions,
    info: ClientInfo,
) -> anyhow::Result<Connected<E>> {
    let mut spawned = None;
    let checked = replace_if_outdated(
        client,
        init,
        socket,
        &local_build(app),
        info,
        || {
            spawned = Some(spawn_daemon(app, socket, options)?);
            Ok(())
        },
        RESTART_TIMEOUT,
    )
    .await
    .with_context(|| {
        format!(
            "cannot restart the outdated daemon; see {}",
            windlass_daemon::log_path(socket).display()
        )
    })?;
    Ok(Connected {
        client: checked.client,
        init: checked.init,
        spawned,
        outcome: checked.outcome,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_last_error_of_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        assert_eq!(last_error(&log, "error: "), None);
        std::fs::write(
            &log,
            "error: an old one\n2026-01-01T00:00:00Z  INFO daemon listening\nerror: no tokio \
             runtime is running here\n",
        )
        .unwrap();
        assert_eq!(
            last_error(&log, "error: ").as_deref(),
            Some("no tokio runtime is running here")
        );
        assert_eq!(last_error(&log, "notes: "), None);
        std::fs::write(&log, "INFO started\n").unwrap();
        assert_eq!(last_error(&log, "error: "), None);
    }
}
