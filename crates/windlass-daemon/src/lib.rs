//! The Windlass daemon lifecycle (ARCHITECTURE.md §2b): one per-user daemon
//! per product, serving a [`Backend`] on the protocol socket, cleaning up
//! finished jobs and exiting when idle. What the daemon serves, and what
//! else it runs, is the product's: a [`DaemonApp`].
//!
//! # Lifecycle
//!
//! 1. Create the socket directory (mode 0700).
//! 2. Take the single-instance lock (`<socket stem>.lock`, `daemon.lock` for
//!    the default socket). If another daemon holds it, fail with
//!    [`DaemonError::AlreadyRunning`] without touching its socket. A held
//!    lock with nothing serving the socket (a daemon winding down) is
//!    retried for a few seconds.
//! 3. [`DaemonApp::start`]: the app binds what it serves besides the socket.
//!    An error fails the start.
//! 4. Remove a stale socket file, bind, make the socket mode 0600.
//! 5. Serve until SIGINT/SIGTERM, a client's `daemon.shutdown` (or
//!    `daemon.shutdown_if_idle` while idle), the idle timeout (no clients and
//!    no running work for [`DaemonConfig::idle_timeout`]), or, for a
//!    [replaceable](DaemonConfig::replaceable) daemon, its executable
//!    changing while it is idle. The app's tasks
//!    ([`DaemonApp::spawn_tasks`]) run meanwhile.
//! 6. Stop accepting, cancel in-flight requests (the protocol server does
//!    this), remove the socket file, stop the tasks, cancel running jobs,
//!    then [`DaemonApp::stop`], and release the lock.
//!
//! # Busy
//!
//! One definition of busy backs `daemon.shutdown_if_idle` and the
//! executable watch: other connections and queued or running jobs (counted
//! by the protocol server), pending approvals, the app's
//! [`busy`](DaemonApp::busy) work, and why the daemon must not be replaced
//! at all ([`pinned`](DaemonApp::pinned), or a daemon that isn't
//! [replaceable](DaemonConfig::replaceable)).

mod lock;
mod logging;
mod registry_app;

use std::error::Error as StdError;
use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::UnixListener;
use tokio::task::JoinSet;
use windlass_core::Product;
use windlass_core::action::{ApprovalBroker, CancellationToken, JobState, Registry};
use windlass_protocol::build_info::{self, fingerprint};
use windlass_protocol::{
    AppIdentity, Backend, BusyProbe, ServerConfig, ServerStats, WireEvent, prepare_socket_dir,
    serve_with_config,
};

use crate::lock::{InstanceLock, LockError};
pub use crate::logging::{LogTarget, MAX_LOG_BYTES, RotatingFile, init_logging};
pub use crate::registry_app::{RegistryApp, RegistryAppError};

/// Default [`DaemonConfig::idle_timeout`]: 30 minutes.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Default [`DaemonConfig::job_retention`]: one hour.
pub const DEFAULT_JOB_RETENTION: Duration = Duration::from_secs(60 * 60);
/// Default [`DaemonConfig::exe_poll`].
pub const DEFAULT_EXE_POLL: Duration = Duration::from_secs(2);

/// How long running jobs get to wind down after being cancelled on exit.
const JOB_CANCEL_GRACE: Duration = Duration::from_secs(2);

/// How long a starting daemon retries a held lock while no socket is there.
/// A daemon removes its socket as soon as it stops serving, then winds down
/// (jobs get 2 s, the app's own services a few more) before it lets go of
/// the lock; its replacement waits that out instead of failing.
const LOCK_GRACE: Duration = Duration::from_secs(10);

/// The busy reason of a daemon that isn't [replaceable](DaemonConfig::replaceable).
pub const STARTED_BY_HAND: &str = "it was started by hand (foreground or custom options)";

/// What a product runs in its daemon, besides the socket server: the
/// registry and backend it serves, its own background work, and what it
/// starts and stops with the daemon. Methods take `&self`: the daemon
/// shares the app between its tasks.
pub trait DaemonApp: Send + Sync + 'static {
    /// The product: its registry's jobs and approval broker are the
    /// daemon's work.
    type Product: Product<Event: WireEvent>;

    /// What [`start`](Self::start) fails with; reported as
    /// [`DaemonError::App`].
    type Error: StdError + Send + Sync + 'static;

    /// The registry the daemon serves.
    fn registry(&self) -> &Arc<Registry<Self::Product>>;

    /// The backend served on the socket (usually the product's host over
    /// [`registry`](Self::registry)).
    fn backend(&self) -> Arc<dyn Backend<Event = <Self::Product as Product>::Event>>;

    /// After the lock is taken and before the socket is bound: bind what
    /// the app serves besides the socket. An error fails the start before
    /// the socket is touched.
    fn start(&self, socket: &Path) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let _ = socket;
        async { Ok(()) }
    }

    /// Spawns the app's background tasks on `tasks` (on the current
    /// runtime). Each must end once `stop` is cancelled; the daemon waits
    /// for them before [`stop`](Self::stop).
    fn spawn_tasks(&self, tasks: &mut JoinSet<()>, stop: &CancellationToken) {
        let _ = (tasks, stop);
    }

    /// Work in progress besides jobs and approvals (each a short phrase,
    /// such as `"a capture"`): it keeps the daemon from exiting idle or
    /// being replaced. Default: none.
    fn busy(&self) -> Vec<String> {
        Vec::new()
    }

    /// Why the daemon must never be replaced, whatever it is doing (it
    /// serves something a replacement wouldn't), or `None`. Reported in
    /// place of [`STARTED_BY_HAND`]. Default: `None`.
    fn pinned(&self) -> Option<String> {
        None
    }

    /// The last step before the lock is released: the socket is gone, the
    /// tasks have ended and running jobs were cancelled. Close what
    /// [`start`](Self::start) opened.
    fn stop(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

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
    /// Exit after this long with no connected clients and no running work.
    /// `None`: never.
    pub idle_timeout: Option<Duration>,
    /// Finished jobs are forgotten this long after they finish.
    pub job_retention: Duration,
    /// Exit cleanly on SIGINT and SIGTERM. Tests turn this off.
    pub handle_signals: bool,
    /// A client of another build may replace this daemon when it is idle
    /// (`daemon.shutdown_if_idle`), and the daemon exits by itself, once
    /// idle, when [`exe`](Self::exe) changes on disk. Only for daemons
    /// started on demand with default settings; a foreground daemon or one
    /// with custom options always reports itself busy, since its
    /// replacement wouldn't have them. Default `false`.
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
    /// How long an approval raised while nobody can answer waits before it
    /// is denied. `None`: the broker's own setting (5 seconds unless the
    /// product changed it). In debug builds
    /// `<PREFIX>_TEST_NO_RESPONDER_MS` overrides both, so tests of "nobody
    /// is watching" stay fast.
    pub no_responder_timeout: Option<Duration>,
}

impl DaemonConfig {
    /// Defaults for `identity`'s daemon on `socket`.
    pub fn new(identity: AppIdentity, socket: impl Into<PathBuf>) -> Self {
        Self {
            identity,
            socket: socket.into(),
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            job_retention: DEFAULT_JOB_RETENTION,
            handle_signals: true,
            replaceable: false,
            exe: std::env::current_exe().ok(),
            exe_poll: DEFAULT_EXE_POLL,
            exit_gate: None,
            no_responder_timeout: None,
        }
    }

    /// `identity`'s defaults on its per-user socket
    /// ([`AppIdentity::default_socket_path`], which honours its
    /// [`socket_env`](AppIdentity::socket_env)).
    pub fn from_env(identity: AppIdentity) -> io::Result<Self> {
        identity
            .default_socket_path()
            .map(|socket| Self::new(identity, socket))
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

/// Debug builds only: `<PREFIX>_TEST_NO_RESPONDER_MS` (milliseconds), see
/// [`DaemonConfig::no_responder_timeout`].
fn test_no_responder_timeout(identity: &AppIdentity) -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var(identity.env_var("TEST_NO_RESPONDER_MS"))
        .ok()
        .and_then(|ms| ms.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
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

/// A multi-threaded tokio runtime for `identity`'s daemon, its threads
/// named [`AppIdentity::daemon_thread_name`].
pub fn runtime(identity: &AppIdentity) -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name(identity.daemon_thread_name())
        .build()
}

/// Why the daemon couldn't start or stopped abnormally. `E` is the app's
/// [`DaemonApp::Error`].
#[derive(Debug, thiserror::Error)]
pub enum DaemonError<E: StdError + 'static> {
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
    /// The app failed to start ([`DaemonApp::start`]).
    #[error(transparent)]
    App(E),
}

/// Runs the daemon until it is told to stop (signal, `daemon.shutdown`, idle
/// timeout). Must run on a tokio runtime; the app's backend should spawn on
/// it too.
pub async fn run<A: DaemonApp>(config: DaemonConfig, app: A) -> Result<(), DaemonError<A::Error>> {
    let app = Arc::new(app);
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
    app.start(&socket).await.map_err(DaemonError::App)?;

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

    let shutdown = CancellationToken::new();
    let reason: Arc<OnceLock<&'static str>> = Arc::default();
    let stats = ServerStats::new();
    // Approvals raised while no window or approvals watcher is connected
    // fail after a few seconds instead of waiting for minutes.
    if let Some(broker) = approvals(&*app) {
        let stats = stats.clone();
        broker.set_responder_probe(Arc::new(move || stats.approval_responders() > 0));
        if let Some(timeout) =
            test_no_responder_timeout(&config.identity).or(config.no_responder_timeout)
        {
            broker.set_no_responder_timeout(timeout);
        }
    }
    let stop_tasks = CancellationToken::new();
    let mut tasks = JoinSet::new();
    app.spawn_tasks(&mut tasks, &stop_tasks);
    tasks.spawn(collect_jobs(
        Arc::clone(&app),
        config.job_retention,
        stop_tasks.clone(),
    ));
    if let Some(timeout) = config.idle_timeout {
        tasks.spawn(idle_timer(
            Arc::clone(&app),
            stats.clone(),
            timeout,
            Stopper::new(&shutdown, &reason),
            stop_tasks.clone(),
        ));
    }
    if config.replaceable
        && let Some(exe) = config.exe.clone()
    {
        tasks.spawn(exe_watch(
            Arc::clone(&app),
            stats.clone(),
            config.replaceable,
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
        busy: Some(busy_probe(Arc::clone(&app), config.replaceable)),
        ..ServerConfig::new(&config.identity)
    };
    let served = serve_with_config(listener, app.backend(), shutdown, server_config).await;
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
    cancel_jobs(&*app).await;
    app.stop().await;
    if let Some(gate) = &config.exit_gate {
        hold_exit_gate(gate).await;
    }
    drop(lock);
    tracing::info!("daemon stopped");
    served.map_err(DaemonError::Serve)
}

/// The registry's approval broker, if it has one.
fn approvals<A: DaemonApp>(app: &A) -> Option<Arc<ApprovalBroker<A::Product>>> {
    app.registry()
        .services()
        .get::<ApprovalBroker<A::Product>>()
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

/// Why the daemon can't be replaced now, besides connections and jobs:
/// pending approvals, the app's work, and why it is pinned. The one
/// definition of busy behind both `daemon.shutdown_if_idle` and
/// [`exe_watch`].
fn busy_reasons<A: DaemonApp>(app: &A, replaceable: bool) -> Vec<String> {
    let mut busy = Vec::new();
    let pending = approvals(app).map_or(0, |a| a.pending().len());
    if pending > 0 {
        busy.push(format!(
            "{pending} pending approval{}",
            if pending == 1 { "" } else { "s" }
        ));
    }
    busy.extend(app.busy());
    if let Some(pinned) = app.pinned() {
        busy.push(pinned);
    } else if !replaceable {
        busy.push(STARTED_BY_HAND.to_owned());
    }
    busy
}

/// [`busy_reasons`] for the protocol server, which counts connections and
/// jobs itself.
fn busy_probe<A: DaemonApp>(app: Arc<A>, replaceable: bool) -> BusyProbe {
    BusyProbe::new(move || busy_reasons(&*app, replaceable))
}

fn live_jobs<A: DaemonApp>(app: &A) -> bool {
    app.registry()
        .job_manager()
        .jobs()
        .iter()
        .any(|j| matches!(j.state, JobState::Queued | JobState::Running))
}

/// Nothing uses the daemon: no connection that pins it (an idle proxy that
/// reconnects by itself doesn't), no queued or running job, no
/// [`busy_reasons`].
fn idle<A: DaemonApp>(app: &A, stats: &ServerStats, replaceable: bool) -> bool {
    stats.pinning_clients() == 0 && !live_jobs(app) && busy_reasons(app, replaceable).is_empty()
}

/// Queued or running jobs, or the app's own work in progress.
fn has_live_work<A: DaemonApp>(app: &A) -> bool {
    live_jobs(app) || !app.busy().is_empty()
}

/// Stops the daemon once nobody is connected and no work runs for
/// `timeout`.
async fn idle_timer<A: DaemonApp>(
    app: Arc<A>,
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
        if stats.clients() > 0 || has_live_work(&*app) {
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
async fn exe_watch<A: DaemonApp>(
    app: Arc<A>,
    stats: ServerStats,
    replaceable: bool,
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
        if !changed || !idle(&*app, &stats, replaceable) {
            continue;
        }
        // Drain first, then check again: no work can start in between.
        stats.set_draining(true);
        if idle(&*app, &stats, replaceable) {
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
async fn collect_jobs<A: DaemonApp>(app: Arc<A>, retention: Duration, stop: CancellationToken) {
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
        let removed = app
            .registry()
            .job_manager()
            .remove_finished_before(now_ms.saturating_sub(retention_ms));
        if removed > 0 {
            tracing::debug!(removed, "forgot finished jobs");
        }
    }
}

/// Cancels queued and running jobs and gives them a moment to wind down.
async fn cancel_jobs<A: DaemonApp>(app: &A) {
    let jobs = app.registry().job_manager();
    let live: Vec<_> = jobs
        .jobs()
        .into_iter()
        .filter(|j| matches!(j.state, JobState::Queued | JobState::Running))
        .collect();
    if live.is_empty() {
        return;
    }
    for job in &live {
        jobs.cancel(&job.id);
    }
    tracing::info!(
        jobs = live.len(),
        "cancelled running jobs because the daemon is exiting"
    );
    let deadline = tokio::time::Instant::now() + JOB_CANCEL_GRACE;
    while has_live_work(app) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
