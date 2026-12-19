//! The per-user Dispatcher daemon (ARCHITECTURE.md §2b): the Windlass
//! daemon lifecycle (`windlass-daemon`: lock, socket, idle exit, job
//! cleanup, upgrades) serving a [`Host`], plus what is Dispatcher's: it
//! watches open workspaces for external edits, serves the browser bridge,
//! runs the external MCP servers' clients and, when asked, MCP over HTTP.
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
//! 3. Bind the MCP HTTP endpoint if asked for (a bad address fails the
//!    start), and serve the browser bridge.
//! 4. Remove a stale socket file, bind, make the socket mode 0600.
//! 5. Serve until SIGINT/SIGTERM, a client's `daemon.shutdown` (or
//!    `daemon.shutdown_if_idle` while idle), the idle timeout (no clients and
//!    no running jobs for [`DaemonConfig::idle_timeout`]), or, for a
//!    [replaceable](DaemonConfig::replaceable) daemon, its executable
//!    changing while it is idle.
//! 6. Stop accepting, cancel in-flight requests (the protocol server does
//!    this), remove the socket file, cancel running jobs, close the external
//!    MCP servers (stdio servers are stopped, then killed), close the
//!    browser bridge and the browser sessions (ARCHITECTURE.md §8d).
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

pub mod mcp_http;
mod watcher;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use dispatcher_browser::BridgeServer;
use dispatcher_core::action::{CancellationToken, Dispatcher, Registry};
use dispatcher_core::events::Event;
use dispatcher_host::{ApprovalMode, FileAudit, Host, HostBuilder, HostError};
use dispatcher_protocol::DISPATCHER;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use windlass_daemon::DaemonApp;
use windlass_protocol::AppIdentity;

pub use crate::mcp_http::{DEFAULT_MCP_HTTP_ADDR, McpHttpConfig, mcp_token_path};
pub use windlass_daemon::{
    DEFAULT_EXE_POLL, DEFAULT_IDLE_TIMEOUT, DEFAULT_JOB_RETENTION, LogTarget, MAX_LOG_BYTES,
    RotatingFile, init_logging, lock_holder, lock_path, log_path,
};

/// Default [`DaemonConfig::debounce`].
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(100);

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

impl From<windlass_daemon::DaemonError<DaemonError>> for DaemonError {
    fn from(error: windlass_daemon::DaemonError<DaemonError>) -> Self {
        use windlass_daemon::DaemonError as K;
        match error {
            K::AlreadyRunning { socket, pid } => Self::AlreadyRunning { socket, pid },
            K::SocketDir { socket, source } => Self::SocketDir { socket, source },
            K::Lock { path, source } => Self::Lock { path, source },
            K::Bind { socket, source } => Self::Bind { socket, source },
            K::Serve(source) => Self::Serve(source),
            K::App(error) => error,
        }
    }
}

/// Runs the daemon until it is told to stop (signal, `daemon.shutdown`, idle
/// timeout). `host` should spawn on the current runtime
/// (`HostBuilder::with_handle`).
pub async fn run(config: DaemonConfig, host: Host) -> Result<(), DaemonError> {
    let app = DispatcherApp {
        host,
        watch: config.watch,
        debounce: config.debounce,
        mcp_http: config.mcp_http.clone(),
        mcp_listener: Mutex::default(),
        bridge: Mutex::default(),
    };
    let mut lifecycle = windlass_daemon::DaemonConfig::new(config.identity, config.socket);
    lifecycle.idle_timeout = config.idle_timeout;
    lifecycle.job_retention = config.job_retention;
    lifecycle.handle_signals = config.handle_signals;
    lifecycle.replaceable = config.replaceable;
    lifecycle.exe = config.exe;
    lifecycle.exe_poll = config.exe_poll;
    lifecycle.exit_gate = config.exit_gate;
    windlass_daemon::run(lifecycle, app)
        .await
        .map_err(DaemonError::from)
}

/// What Dispatcher runs in the daemon besides the socket server: the file
/// watcher, the browser bridge (and the browsers it launched), the external
/// MCP servers' clients, and the MCP HTTP endpoint when asked for.
struct DispatcherApp {
    host: Host,
    watch: bool,
    debounce: Duration,
    mcp_http: Option<McpHttpConfig>,
    /// Bound in `start`, served by a task from `spawn_tasks`.
    mcp_listener: Mutex<Option<(TcpListener, String)>>,
    /// Served from `start` to `stop`.
    bridge: Mutex<Option<BridgeServer>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DaemonApp for DispatcherApp {
    type Product = Dispatcher;
    type Error = DaemonError;

    fn registry(&self) -> &Arc<Registry> {
        self.host.registry()
    }

    fn backend(&self) -> Arc<dyn windlass_protocol::Backend<Event = Event>> {
        Arc::new(self.host.clone())
    }

    async fn start(&self, socket: &Path) -> Result<(), DaemonError> {
        // Before touching the socket, so a bad address fails the start
        // cleanly.
        if let Some(mcp) = &self.mcp_http {
            let bound = bind_mcp_http(mcp).await?;
            *lock(&self.mcp_listener) = Some(bound);
        }
        // The browser bridge, in the same private directory, before the
        // daemon socket: once the daemon answers, the bridge is ready.
        // Failing to serve it (a socket path too long) only disables the
        // browser features.
        let bridge = match dispatcher_browser::serve(self.host.registry(), socket) {
            Some(Ok(server)) => Some(server),
            Some(Err(e)) => {
                tracing::warn!(error = %e, "cannot serve the browser bridge; the extension can't connect");
                None
            }
            None => None,
        };
        *lock(&self.bridge) = bridge;
        Ok(())
    }

    fn spawn_tasks(&self, tasks: &mut JoinSet<()>, stop: &CancellationToken) {
        if self.watch {
            tasks.spawn(watcher::watch(
                self.host.clone(),
                self.debounce,
                stop.clone(),
            ));
        }
        if let Some((listener, token)) = lock(&self.mcp_listener).take() {
            let backend: Arc<dyn dispatcher_protocol::Backend> = Arc::new(self.host.clone());
            let stop = stop.clone();
            tasks.spawn(async move {
                let shutdown = async move { stop.cancelled().await };
                let product = dispatcher_mcp::dispatcher::product();
                if let Err(e) =
                    windlass_mcp::http::serve(product, listener, backend, token, shutdown).await
                {
                    tracing::error!(error = %e, "the MCP HTTP server failed");
                }
            });
        }
    }

    /// A browser capture in progress, or a running browser session.
    fn busy(&self) -> Vec<String> {
        if dispatcher_browser::bridge(self.host.registry()).is_some_and(|b| b.busy()) {
            vec!["a browser session or capture".to_owned()]
        } else {
            Vec::new()
        }
    }

    /// A replacement wouldn't serve MCP over HTTP.
    fn pinned(&self) -> Option<String> {
        self.mcp_http
            .is_some()
            .then(|| "serving MCP over HTTP".to_owned())
    }

    /// Closes the external MCP servers (stdio servers are stopped, then
    /// killed), the browser bridge, and Dispatcher-launched browsers (CDP
    /// sessions: closed, then killed; ARCHITECTURE.md §8d).
    async fn stop(&self) {
        windlass_mcp::client::shutdown(self.host.registry()).await;
        let bridge = lock(&self.bridge).take();
        if let Some(bridge) = bridge {
            bridge.shutdown().await;
        }
        if let Some(browser) = dispatcher_browser::bridge(self.host.registry()) {
            browser.cdp().shutdown().await;
        }
    }
}

/// Checks the address, loads (or creates) the token and binds. Logs the
/// bound address, which tests and scripts read when binding port 0.
async fn bind_mcp_http(
    mcp: &McpHttpConfig,
) -> Result<(tokio::net::TcpListener, String), DaemonError> {
    windlass_mcp::http::check_loopback(mcp.bind).map_err(DaemonError::McpHttp)?;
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
        url = %windlass_mcp::http::url(addr),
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
    let runtime = windlass_daemon::runtime(&config.identity).map_err(DaemonError::Runtime)?;
    let host = adjust(daemon_host_builder(runtime.handle().clone())).build()?;
    let result = runtime.block_on(run(config, host));
    // Blocking tasks (a slow reload) must not hold up exit forever.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}
