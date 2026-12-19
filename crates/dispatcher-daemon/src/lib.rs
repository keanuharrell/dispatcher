//! The per-user Dispatcher daemon (ARCHITECTURE.md §2b): serves a [`Host`]
//! on the protocol socket, watches open workspaces for external edits,
//! cleans up finished jobs and exits when idle.
//!
//! ```no_run
//! use dispatcher_daemon::{DaemonConfig, run_blocking};
//!
//! let config = DaemonConfig::from_env()?;
//! run_blocking(config)?;
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```
//!
//! # Lifecycle
//!
//! 1. Create the socket directory (mode 0700).
//! 2. Take the single-instance lock (`<socket stem>.lock`, `daemon.lock` for
//!    the default socket). If another daemon holds it, fail with
//!    [`DaemonError::AlreadyRunning`] without touching its socket.
//! 3. Remove a stale socket file, bind, make the socket mode 0600.
//! 4. Serve until SIGINT/SIGTERM, a client's `daemon.shutdown` (or
//!    `daemon.shutdown_if_idle` while idle), the idle timeout (no clients and
//!    no running jobs for [`DaemonConfig::idle_timeout`]), or, for a
//!    [replaceable](DaemonConfig::replaceable) daemon, its executable
//!    changing while it is idle.
//! 5. Stop accepting, cancel in-flight requests (the protocol server does
//!    this), cancel running jobs, close the external MCP servers (stdio
//!    servers are stopped, then killed), close the browser bridge and the
//!    browser sessions (ARCHITECTURE.md §8d), remove the socket file.
//!
//! Next to its socket the daemon serves the browser bridge
//! (`<socket stem>.browser.sock`, ARCHITECTURE.md §8c), which the Chrome
//! extension reaches through `dispatch browser native-host`.
//!
//! [`run_blocking`] enables the host's MCP clients: the servers in
//! `mcp.toml` connect in the background after the start, and their tools
//! become `mcp.<server>.<tool>` actions.
//!
//! With [`DaemonConfig::mcp_http`] set, the daemon also serves MCP over
//! streamable HTTP on a loopback address, behind a bearer token
//! ([`mcp_http`]).

mod lock;
mod logging;
pub mod mcp_http;
mod watcher;

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dispatcher_core::action::{CancellationToken, JobState};
use dispatcher_host::{ApprovalMode, FileAudit, Host, HostBuilder, HostError};
use dispatcher_protocol::build_info::{self, fingerprint};
use dispatcher_protocol::{
    AppIdentity, Backend, BusyProbe, DISPATCHER, ServerConfig, ServerStats, prepare_socket_dir,
    serve_with_config,
};
use tokio::net::UnixListener;
use tokio::task::JoinSet;

use crate::lock::{InstanceLock, LockError};
pub use crate::logging::{LogTarget, MAX_LOG_BYTES, RotatingFile, init_logging};
pub use crate::mcp_http::{DEFAULT_MCP_HTTP_ADDR, McpHttpConfig, mcp_token_path};

/// Default [`DaemonConfig::idle_timeout`]: 30 minutes.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Default [`DaemonConfig::job_retention`]: one hour.
pub const DEFAULT_JOB_RETENTION: Duration = Duration::from_secs(60 * 60);
/// Default [`DaemonConfig::debounce`].
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(100);

/// Default [`DaemonConfig::exe_poll`].
pub const DEFAULT_EXE_POLL: Duration = Duration::from_secs(2);

/// How long running jobs get to wind down after being cancelled on exit.
const JOB_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// How long a starting daemon retries a held lock while no socket is there.
/// A daemon removes its socket as soon as it stops serving, then winds down
/// (jobs get 2 s, MCP servers and browsers a few more) before it lets go of
/// the lock; its replacement waits that out instead of failing.
const LOCK_GRACE: Duration = Duration::from_secs(10);

/// Daemon settings. Build with [`DaemonConfig::new`] or
/// [`DaemonConfig::from_env`], then adjust fields.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DaemonConfig {
    /// The product the daemon serves: its server name, version, build-id
    /// overrides and thread names come from here.
    pub identity: AppIdentity,
    /// The socket path. The lock and log files live next to it.
    pub socket: PathBuf,
    /// Exit after this long with no connected clients and no running jobs.
    /// `None`: never.
    pub idle_timeout: Option<Duration>,
    /// Finished jobs are forgotten this long after they finish.
    pub job_retention: Duration,
    /// Watch open workspaces for external edits.
    pub watch: bool,
    /// File events are batched this long before being applied.
    pub debounce: Duration,
    /// Exit cleanly on SIGINT and SIGTERM. Tests turn this off.
    pub handle_signals: bool,
    /// Serve MCP over streamable HTTP. `None` (the default): don't.
    pub mcp_http: Option<McpHttpConfig>,
    /// A client of another build may replace this daemon when it is idle
    /// (`daemon.shutdown_if_idle`), and the daemon exits by itself, once
    /// idle, when [`exe`](Self::exe) changes on disk. Only for daemons
    /// started on demand with default settings (`dispatch daemon run
    /// --detached`); a foreground daemon or one with custom options always
    /// reports itself busy, since its replacement wouldn't have them.
    /// Default `false`.
    pub replaceable: bool,
    /// The executable, reported in the handshake (and its build id derived
    /// from it). Default: the current executable.
    pub exe: Option<PathBuf>,
    /// How often a replaceable daemon checks [`exe`](Self::exe).
    pub exe_poll: Duration,
    /// Tests only: a slow shutdown, held open by the test. Once the socket
    /// is gone and the daemon has wound down, it keeps its lock while this
    /// file exists (at most 60 s), so a test can watch a
    /// replacement wait for it and then let go by removing the file.
    #[doc(hidden)]
    pub exit_gate: Option<PathBuf>,
}

impl DaemonConfig {
    /// Defaults for Dispatcher's daemon on `socket`: [`for_identity`]
    /// [`DISPATCHER`].
    ///
    /// [`for_identity`]: Self::for_identity
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self::for_identity(DISPATCHER, socket)
    }

    /// Defaults for `identity`'s daemon on `socket`.
    pub fn for_identity(identity: AppIdentity, socket: impl Into<PathBuf>) -> Self {
        Self {
            identity,
            socket: socket.into(),
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            job_retention: DEFAULT_JOB_RETENTION,
            watch: true,
            debounce: DEFAULT_DEBOUNCE,
            handle_signals: true,
            mcp_http: None,
            replaceable: false,
            exe: std::env::current_exe().ok(),
            exe_poll: DEFAULT_EXE_POLL,
            exit_gate: None,
        }
    }

    /// Dispatcher's defaults on its per-user socket: [`from_env_for`]
    /// [`DISPATCHER`].
    ///
    /// [`from_env_for`]: Self::from_env_for
    pub fn from_env() -> io::Result<Self> {
        Self::from_env_for(DISPATCHER)
    }

    /// `identity`'s defaults on its per-user socket
    /// ([`AppIdentity::default_socket_path`], which honours its
    /// [`socket_env`](AppIdentity::socket_env)).
    pub fn from_env_for(identity: AppIdentity) -> io::Result<Self> {
        identity
            .default_socket_path()
            .map(|socket| Self::for_identity(identity, socket))
    }

    /// The single-instance lock file: the socket path with a `.lock`
    /// extension (`daemon.lock` for the default socket).
    pub fn lock_path(&self) -> PathBuf {
        lock_path(&self.socket)
    }

    /// The detached daemon's log file: the socket path with a `.log`
    /// extension (`daemon.log`).
    pub fn log_path(&self) -> PathBuf {
        log_path(&self.socket)
    }
}

/// The lock file for a daemon on `socket`; see [`DaemonConfig::lock_path`].
pub fn lock_path(socket: &Path) -> PathBuf {
    socket.with_extension("lock")
}

/// The log file for a daemon on `socket`; see [`DaemonConfig::log_path`].
pub fn log_path(socket: &Path) -> PathBuf {
    socket.with_extension("log")
}

/// The pid holding the lock of a daemon on `socket` (`Some(None)` if the
/// holder wrote none), or `None` if no daemon holds it: none runs, and none
/// is still winding down after removing its socket.
pub fn lock_holder(socket: &Path) -> Option<Option<u32>> {
    lock::holder(&lock_path(socket))
}

/// Why the daemon couldn't start or stopped abnormally.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// Another daemon holds the lock for this socket.
    #[error(
        "a daemon is already running on {}{}",
        socket.display(),
        pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
    )]
    AlreadyRunning { socket: PathBuf, pid: Option<u32> },
    #[error("cannot prepare the socket directory for {}: {source}", socket.display())]
    SocketDir {
        socket: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot take the daemon lock {}: {source}", path.display())]
    Lock {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot listen on {}: {source}", socket.display())]
    Bind {
        socket: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the socket server failed: {0}")]
    Serve(#[source] io::Error),
    #[error("cannot start the tokio runtime: {0}")]
    Runtime(#[source] io::Error),
    #[error(transparent)]
    Host(#[from] HostError),
    /// The MCP HTTP endpoint couldn't start (bad address, token file, bind).
    #[error("cannot serve MCP over HTTP: {0}")]
    McpHttp(String),
}

/// Runs the daemon until it is told to stop (signal, `daemon.shutdown`, idle
/// timeout). `host` should spawn on the current runtime
/// (`HostBuilder::with_handle`).
pub async fn run(config: DaemonConfig, host: Host) -> Result<(), DaemonError> {
    let socket = config.socket.clone();
    prepare_socket_dir(&socket).map_err(|source| DaemonError::SocketDir {
        socket: socket.clone(),
        source,
    })?;
    let lock = match acquire_lock(&config.lock_path(), &socket).await {
        Ok(lock) => lock,
        Err(LockError::Held(pid)) => return Err(DaemonError::AlreadyRunning { socket, pid }),
        Err(LockError::Io(source)) => {
            return Err(DaemonError::Lock {
                path: config.lock_path(),
                source,
            });
        }
    };
    // Before touching the socket, so a bad address fails the start cleanly.
    let mcp_listener = match &config.mcp_http {
        Some(mcp) => Some(bind_mcp_http(mcp).await?),
        None => None,
    };

    // The browser bridge, in the same private directory, before the daemon
    // socket: once the daemon answers, the bridge is ready. Failing to
    // serve it (a socket path too long) only disables the browser features.
    let bridge = match dispatcher_browser::serve(host.registry(), &socket) {
        Some(Ok(server)) => Some(server),
        Some(Err(e)) => {
            tracing::warn!(error = %e, "cannot serve the browser bridge; the extension can't connect");
            None
        }
        None => None,
    };

    // We hold the lock, so a socket file here belongs to a daemon that died.
    if fs::symlink_metadata(&socket).is_ok() {
        tracing::info!(socket = %socket.display(), "removing stale socket");
        fs::remove_file(&socket).map_err(|source| DaemonError::Bind {
            socket: socket.clone(),
            source,
        })?;
    }
    let bind_err = |source| DaemonError::Bind {
        socket: socket.clone(),
        source,
    };
    let listener = UnixListener::bind(&socket).map_err(bind_err)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).map_err(bind_err)?;
    let build_id = build_info::build_id(&config.identity, config.exe.as_deref());
    tracing::info!(
        pid = std::process::id(),
        version = config.identity.version,
        build = %build_id,
        exe = ?config.exe,
        replaceable = config.replaceable,
        socket = %socket.display(),
        lock = %lock.path().display(),
        idle_timeout = ?config.idle_timeout,
        "daemon listening"
    );

    let role = Role {
        replaceable: config.replaceable,
        mcp_http: config.mcp_http.is_some(),
    };
    let shutdown = CancellationToken::new();
    let reason: Arc<OnceLock<&'static str>> = Arc::default();
    let stats = ServerStats::new();
    // Approvals raised while no window or `dispatch approvals watch` is
    // connected fail after a few seconds instead of waiting for minutes.
    if let Some(broker) = host.approvals() {
        let stats = stats.clone();
        broker.set_responder_probe(Arc::new(move || stats.approval_responders() > 0));
    }
    let stop_tasks = CancellationToken::new();
    let mut tasks = JoinSet::new();
    if config.watch {
        tasks.spawn(watcher::watch(
            host.clone(),
            config.debounce,
            stop_tasks.clone(),
        ));
    }
    tasks.spawn(collect_jobs(
        host.clone(),
        config.job_retention,
        stop_tasks.clone(),
    ));
    if let Some(timeout) = config.idle_timeout {
        tasks.spawn(idle_timer(
            host.clone(),
            stats.clone(),
            timeout,
            Stopper::new(&shutdown, &reason),
            stop_tasks.clone(),
        ));
    }
    if let Some((listener, token)) = mcp_listener {
        let backend: Arc<dyn Backend> = Arc::new(host.clone());
        let stop = stop_tasks.clone();
        tasks.spawn(async move {
            let shutdown = async move { stop.cancelled().await };
            let product = dispatcher_mcp::dispatcher::product();
            if let Err(e) =
                dispatcher_mcp::http::serve(product, listener, backend, token, shutdown).await
            {
                tracing::error!(error = %e, "the MCP HTTP server failed");
            }
        });
    }
    if config.replaceable
        && let Some(exe) = config.exe.clone()
    {
        tasks.spawn(exe_watch(
            host.clone(),
            stats.clone(),
            role,
            exe,
            config.exe_poll,
            Stopper::new(&shutdown, &reason),
            stop_tasks.clone(),
        ));
    }
    if config.handle_signals {
        tasks.spawn(signals(
            Stopper::new(&shutdown, &reason),
            stop_tasks.clone(),
        ));
    }

    let server_config = ServerConfig {
        stats,
        build_id: Some(build_id),
        exe: config.exe.clone(),
        busy: Some(busy_probe(host.clone(), role)),
        ..ServerConfig::new(&config.identity)
    };
    let backend: Arc<dyn Backend> = Arc::new(host.clone());
    let served = serve_with_config(listener, backend, shutdown, server_config).await;
    tracing::info!(
        reason = reason.get().copied().unwrap_or("daemon.shutdown"),
        "daemon shutting down"
    );
    // Gone at once, so clients see the daemon has stopped serving while it
    // winds down. A replacement can't bind before we release the lock below,
    // so this never removes another daemon's socket.
    if let Err(e) = fs::remove_file(&socket)
        && e.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(socket = %socket.display(), error = %e, "cannot remove the socket");
    }

    stop_tasks.cancel();
    while tasks.join_next().await.is_some() {}
    cancel_jobs(&host).await;
    dispatcher_mcp::client::shutdown(host.registry()).await;
    if let Some(bridge) = bridge {
        bridge.shutdown().await;
    }
    // Dispatcher-launched browsers (CDP sessions): closed, then killed.
    if let Some(browser) = dispatcher_browser::bridge(host.registry()) {
        browser.cdp().shutdown().await;
    }
    if let Some(gate) = &config.exit_gate {
        hold_exit_gate(gate).await;
    }
    drop(lock);
    tracing::info!("daemon stopped");
    served.map_err(DaemonError::Serve)
}

/// Checks the address, loads (or creates) the token and binds. Logs the
/// bound address, which tests and scripts read when binding port 0.
async fn bind_mcp_http(
    mcp: &McpHttpConfig,
) -> Result<(tokio::net::TcpListener, String), DaemonError> {
    dispatcher_mcp::http::check_loopback(mcp.bind).map_err(DaemonError::McpHttp)?;
    let token = mcp_http::load_or_create_token(&mcp.token_file).map_err(|e| {
        DaemonError::McpHttp(format!(
            "cannot read or create the token file {}: {e}",
            mcp.token_file.display()
        ))
    })?;
    let listener = tokio::net::TcpListener::bind(mcp.bind)
        .await
        .map_err(|e| DaemonError::McpHttp(format!("cannot listen on {}: {e}", mcp.bind)))?;
    let addr = listener
        .local_addr()
        .map_err(|e| DaemonError::McpHttp(e.to_string()))?;
    tracing::info!(
        %addr,
        url = %dispatcher_mcp::http::url(addr),
        token_file = %mcp.token_file.display(),
        "mcp http listening"
    );
    Ok((listener, token))
}

/// The host every daemon runs: interactive approvals, the JSONL audit log at
/// `dispatcher_host::default_audit_path`, and MCP clients for the servers in
/// `mcp.toml`. Callers may still adjust it (the CLI swaps the secret store
/// for tests) before building; keeping one builder stops daemon variants
/// from drifting apart.
pub fn daemon_host_builder(handle: tokio::runtime::Handle) -> HostBuilder {
    let mut builder = Host::builder()
        .with_handle(handle)
        .approvals(ApprovalMode::Interactive)
        .mcp_clients(true);
    if let Some(path) = dispatcher_host::known_workspaces_path() {
        builder = builder.known_workspaces_file(path);
    }
    match FileAudit::open_default() {
        Ok(audit) => {
            tracing::info!(path = %audit.path().display(), "auditing agent and MCP invocations");
            builder.audit(audit)
        }
        Err(e) => {
            tracing::warn!(error = %e, "cannot open the audit log; auditing is off");
            builder
        }
    }
}

/// Builds a multi-threaded tokio runtime and a [`daemon_host_builder`] host
/// on it, then runs the daemon. For `dispatch daemon run`.
pub fn run_blocking(config: DaemonConfig) -> Result<(), DaemonError> {
    run_blocking_with(config, |builder| builder)
}

/// [`run_blocking`], letting the caller adjust the daemon host builder first.
pub fn run_blocking_with(
    config: DaemonConfig,
    adjust: impl FnOnce(HostBuilder) -> HostBuilder,
) -> Result<(), DaemonError> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name(config.identity.daemon_thread_name())
        .build()
        .map_err(DaemonError::Runtime)?;
    let host = adjust(daemon_host_builder(runtime.handle().clone())).build()?;
    let result = runtime.block_on(run(config, host));
    // Blocking tasks (a slow reload) must not hold up exit forever.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// Cancels the server's token and records why, once.
#[derive(Clone)]
struct Stopper {
    shutdown: CancellationToken,
    reason: Arc<OnceLock<&'static str>>,
}

impl Stopper {
    fn new(shutdown: &CancellationToken, reason: &Arc<OnceLock<&'static str>>) -> Self {
        Self {
            shutdown: shutdown.clone(),
            reason: Arc::clone(reason),
        }
    }

    fn stop(&self, reason: &'static str) {
        let _ = self.reason.set(reason);
        self.shutdown.cancel();
    }
}

/// Takes the instance lock. A held lock is retried for [`LOCK_GRACE`] as
/// long as nothing answers on `socket` (its holder is exiting, or still
/// starting); a holder that serves the socket means a daemon is running:
/// fail at once.
async fn acquire_lock(path: &Path, socket: &Path) -> Result<InstanceLock, LockError> {
    let deadline = tokio::time::Instant::now() + LOCK_GRACE;
    let mut waiting = false;
    loop {
        match InstanceLock::acquire(path) {
            Err(LockError::Held(pid))
                if tokio::time::Instant::now() < deadline && !serving(socket).await =>
            {
                if !waiting {
                    waiting = true;
                    tracing::info!(?pid, "waiting for the previous daemon to exit");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            other => return other,
        }
    }
}

/// Whether a daemon answers on `socket`. No file means none does, and so
/// does a file nobody listens on: an exiting daemon stops listening a
/// moment before it removes its socket (a client that saw the connection
/// refused may already have started a replacement), and a daemon that died
/// leaves the file behind. Any other error counts as serving, so a start
/// that can't tell fails at once rather than waiting.
async fn serving(socket: &Path) -> bool {
    match tokio::net::UnixStream::connect(socket).await {
        Ok(_) => true,
        Err(e) => !matches!(
            e.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
        ),
    }
}

/// The most a [`DaemonConfig::exit_gate`] holds the lock, so a test that
/// dies mid-way doesn't leave a daemon behind forever.
const EXIT_GATE_MAX: Duration = Duration::from_secs(60);

/// Waits while `gate` exists, for at most [`EXIT_GATE_MAX`].
async fn hold_exit_gate(gate: &Path) {
    tracing::info!(gate = %gate.display(), "holding the lock until the exit gate is removed");
    let deadline = tokio::time::Instant::now() + EXIT_GATE_MAX;
    while fs::symlink_metadata(gate).is_ok() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// What a daemon's settings say about replacing it.
#[derive(Debug, Clone, Copy)]
struct Role {
    replaceable: bool,
    mcp_http: bool,
}

/// Why the daemon can't be replaced now, besides connections and jobs:
/// pending approvals, browser work, and its [`Role`]. The one definition of
/// busy behind both `daemon.shutdown_if_idle` and [`exe_watch`].
fn busy_reasons(host: &Host, role: Role) -> Vec<String> {
    let mut busy = Vec::new();
    let pending = host.approvals().map_or(0, |a| a.pending().len());
    if pending > 0 {
        busy.push(format!(
            "{pending} pending approval{}",
            if pending == 1 { "" } else { "s" }
        ));
    }
    if dispatcher_browser::bridge(host.registry()).is_some_and(|b| b.busy()) {
        busy.push("a browser session or capture".to_owned());
    }
    if role.mcp_http {
        busy.push("serving MCP over HTTP".to_owned());
    } else if !role.replaceable {
        busy.push("it was started by hand (foreground or custom options)".to_owned());
    }
    busy
}

/// [`busy_reasons`] for the protocol server, which counts connections and
/// jobs itself.
fn busy_probe(host: Host, role: Role) -> BusyProbe {
    BusyProbe::new(move || busy_reasons(&host, role))
}

/// Nothing uses the daemon: no connection that pins it (an idle `dispatch
/// mcp` proxy, which reconnects by itself, doesn't), no queued or running
/// job, no [`busy_reasons`].
fn idle(host: &Host, stats: &ServerStats, role: Role) -> bool {
    stats.pinning_clients() == 0
        && !host
            .jobs()
            .iter()
            .any(|j| matches!(j.state, JobState::Queued | JobState::Running))
        && busy_reasons(host, role).is_empty()
}

fn has_live_jobs(host: &Host) -> bool {
    host.jobs()
        .iter()
        .any(|j| matches!(j.state, JobState::Queued | JobState::Running))
        // A browser capture in progress, or a running browser session, is
        // work too.
        || dispatcher_browser::bridge(host.registry()).is_some_and(|b| b.busy())
}

/// Stops the daemon once nobody is connected and no job runs for `timeout`.
async fn idle_timer(
    host: Host,
    stats: ServerStats,
    timeout: Duration,
    stopper: Stopper,
    stop: CancellationToken,
) {
    let check = (timeout / 4).clamp(Duration::from_millis(10), Duration::from_secs(1));
    let mut idle_since: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(check) => {}
        }
        if stats.clients() > 0 || has_live_jobs(&host) {
            idle_since = None;
            continue;
        }
        let since = *idle_since.get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() >= timeout {
            tracing::info!(?timeout, "no clients and no running jobs; exiting");
            stopper.stop("idle timeout");
            return;
        }
    }
}

/// Stops a replaceable daemon once its executable changed on disk (an
/// upgrade replaced or removed it) and nothing uses the daemon ([`idle`]).
/// The next client then starts the new binary.
async fn exe_watch(
    host: Host,
    stats: ServerStats,
    role: Role,
    exe: PathBuf,
    every: Duration,
    stopper: Stopper,
    stop: CancellationToken,
) {
    let original = fingerprint(&exe);
    let mut changed = false;
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        if !changed {
            changed = fingerprint(&exe) != original;
            if changed {
                tracing::info!(exe = %exe.display(), "the executable changed; exiting once idle");
            }
        }
        if !changed || !idle(&host, &stats, role) {
            continue;
        }
        // Drain first, then check again: no work can start in between.
        stats.set_draining(true);
        if idle(&host, &stats, role) {
            stopper.stop("executable changed");
            return;
        }
        stats.set_draining(false);
    }
}

/// Stops the daemon on SIGINT or SIGTERM. SIGHUP is ignored: a daemon
/// started from a terminal must survive the terminal closing.
async fn signals(stopper: Stopper, stop: CancellationToken) {
    use tokio::signal::unix::{SignalKind, signal};
    let (mut int, mut term, mut hup) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
        signal(SignalKind::hangup()),
    ) {
        (Ok(int), Ok(term), Ok(hup)) => (int, term, hup),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
            tracing::warn!(error = %e, "cannot install signal handlers");
            return;
        }
    };
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            _ = int.recv() => return stopper.stop("SIGINT"),
            _ = term.recv() => return stopper.stop("SIGTERM"),
            _ = hup.recv() => tracing::info!("ignoring SIGHUP"),
        }
    }
}

/// Forgets finished jobs older than `retention`.
async fn collect_jobs(host: Host, retention: Duration, stop: CancellationToken) {
    let every = (retention / 4).clamp(Duration::from_millis(100), Duration::from_secs(300));
    loop {
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(every) => {}
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
        let removed = host
            .registry()
            .job_manager()
            .remove_finished_before(now_ms.saturating_sub(retention_ms));
        if removed > 0 {
            tracing::debug!(removed, "forgot finished jobs");
        }
    }
}

/// Cancels queued and running jobs and gives them a moment to wind down.
async fn cancel_jobs(host: &Host) {
    let live: Vec<_> = host
        .jobs()
        .into_iter()
        .filter(|j| matches!(j.state, JobState::Queued | JobState::Running))
        .collect();
    if live.is_empty() {
        return;
    }
    for job in &live {
        host.cancel_job(&job.id);
    }
    tracing::info!(
        jobs = live.len(),
        "cancelled running jobs because the daemon is exiting"
    );
    let deadline = tokio::time::Instant::now() + JOB_CANCEL_GRACE;
    while has_live_jobs(host) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
