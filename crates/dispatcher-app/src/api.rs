//! The app's handle on the backend (ARCHITECTURE.md §2b, §7): the daemon,
//! started on demand, otherwise an embedded [`Host`].
//!
//! Startup ([`Api::connect`]), in order:
//! 1. `DISPATCHER_NO_DAEMON` set to anything but `0`: embedded.
//! 2. A daemon answers on the socket: use it.
//! 3. Start one with `dispatch daemon start` (the `dispatch` binary next to
//!    the app's executable, else on `PATH`) and wait for its socket.
//! 4. Fall back to an embedded host with interactive approvals: the app is a
//!    UI and answers them itself.
//!
//! A daemon started by another build is checked right after the handshake
//! (ARCHITECTURE.md §2b, "Upgrades"): an outdated, idle one is replaced by
//! the bundled `dispatch`; a busy one is kept and the window shows
//! [`Api::startup_notice`].
//!
//! The daemon comes first because every client (CLI, MCP clients, other
//! windows) shares it: approvals an MCP client raises reach this window,
//! the CLI's sends show up live, and agent runs outlive the window.
//!
//! Every call returns a `'static` future that any executor can await, so
//! views await them from GPUI's `cx.spawn` (ARCHITECTURE.md §3). The UI never
//! mutates state itself: every change is an [`Invocation`] made here.

use std::{
    fmt,
    future::Future,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use dispatcher_core::action::{
    ActionError, ActionSpec, Caller, CancellationToken, Invocation, Job, JobId,
};
use dispatcher_host::{ApprovalMode, Host};
use dispatcher_protocol::{Backend, EventStream};
use futures::future::{BoxFuture, FutureExt as _};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use tokio::sync::watch;

/// How long the app waits for a running daemon's socket and handshake.
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(800);

/// How long the app waits for a daemon it started.
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(6);

/// How long each step of replacing an outdated daemon may take.
const DAEMON_RESTART_TIMEOUT: Duration = Duration::from_secs(6);

/// Set (to anything but `0`) to skip the daemon and run embedded.
pub const NO_DAEMON_ENV: &str = "DISPATCHER_NO_DAEMON";

/// Where actions run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendMode {
    /// In the per-user daemon, over its socket.
    Daemon,
    /// In this process, through an embedded `Host`.
    Embedded,
}

impl BackendMode {
    pub fn label(self) -> &'static str {
        match self {
            BackendMode::Daemon => "daemon",
            BackendMode::Embedded => "embedded",
        }
    }
}

/// How serious a [`Api::startup_notice`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notice {
    Info,
    Warning,
}

/// Shuts down the tokio runtime that drives the daemon client without
/// blocking, so dropping it is safe anywhere (including inside a task).
struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_background();
        }
    }
}

/// One connection: the backend and how it was chosen.
struct Conn {
    backend: Arc<dyn Backend>,
    mode: BackendMode,
    /// How the backend was chosen (status bar tooltip).
    note: String,
    caller: Caller,
    /// Keeps the daemon client's runtime alive (daemon mode only).
    _runtime: Option<Arc<RuntimeGuard>>,
}

/// What every clone of an [`Api`] shares: the current connection, which
/// [`Api::reconnect`] swaps (the Settings window starts, stops and restarts
/// the daemon), and a counter that moves on every swap.
struct Shared {
    conn: RwLock<Arc<Conn>>,
    generation: watch::Sender<u64>,
    /// Bumped by every [`Api::reconnect`]; a result whose number is no
    /// longer the latest was superseded and is dropped.
    requested: AtomicU64,
}

/// A cloneable handle on the backend, plus the caller every invocation from
/// this window runs as. Clones share one connection: after
/// [`Api::reconnect`], every view talks to the new backend.
#[derive(Clone)]
pub struct Api {
    shared: Arc<Shared>,
    /// The client name the daemon handshake uses.
    client: String,
    /// Something to tell the user once the window opens (an outdated daemon
    /// that couldn't be restarted).
    startup_notice: Option<(Notice, String)>,
}

impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let conn = self.conn();
        f.debug_struct("Api")
            .field("mode", &conn.mode)
            .field("caller", &conn.caller)
            .finish_non_exhaustive()
    }
}

/// Where [`Api::reconnect`] should go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// The daemon on the default socket; with `start`, start it first.
    Daemon { start: bool },
    /// An embedded host, saying why.
    Embedded { reason: String },
}

impl Api {
    fn from_conn(conn: Conn, client: String, startup_notice: Option<(Notice, String)>) -> Self {
        let (generation, _) = watch::channel(0);
        Self {
            shared: Arc::new(Shared {
                conn: RwLock::new(Arc::new(conn)),
                generation,
                requested: AtomicU64::new(0),
            }),
            client,
            startup_notice,
        }
    }

    /// Wraps an in-process backend (a test host).
    #[cfg(test)]
    pub fn embedded(backend: Arc<dyn Backend>, client: impl Into<String>) -> Self {
        let client = client.into();
        let conn = embedded_conn(backend, &client, "embedded host".to_owned());
        Self::from_conn(conn, client, None)
    }

    /// Picks the backend at startup (see the module docs for the order).
    /// Blocks for up to a few seconds while a daemon starts, so call it
    /// before the event loop runs.
    pub fn connect(client: &str) -> Result<Self, String> {
        let reason = if no_daemon() {
            format!("{NO_DAEMON_ENV} is set")
        } else {
            match connect_daemon(client, false) {
                Ok((conn, notice)) => return Ok(Self::from_conn(conn, client.to_owned(), notice)),
                Err(first) => match connect_daemon(client, true) {
                    Ok((conn, notice)) => {
                        return Ok(Self::from_conn(conn, client.to_owned(), notice));
                    }
                    Err(started) => format!("{first}; {started}"),
                },
            }
        };
        eprintln!("dispatcher: {reason}; running embedded");
        let conn = embedded_host_conn(client, format!("embedded: {reason}"))?;
        Ok(Self::from_conn(conn, client.to_owned(), None))
    }

    /// The current connection.
    fn conn(&self) -> Arc<Conn> {
        match self.shared.conn.read() {
            Ok(conn) => Arc::clone(&conn),
            // A writer panicked mid-swap; the old value is still whole.
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    pub fn mode(&self) -> BackendMode {
        self.conn().mode
    }

    /// Why this backend was chosen.
    pub fn note(&self) -> String {
        self.conn().note.clone()
    }

    /// A message for the user from startup, shown once the window opens.
    pub fn startup_notice(&self) -> Option<(Notice, &str)> {
        self.startup_notice
            .as_ref()
            .map(|(kind, message)| (*kind, message.as_str()))
    }

    /// Resolves once the backend is swapped by a later [`reconnect`](Self::reconnect).
    pub fn changed(&self) -> BoxFuture<'static, ()> {
        let mut rx = self.shared.generation.subscribe();
        async move {
            // An error means the sender is gone: no swap will ever come.
            if rx.changed().await.is_err() {
                futures::future::pending::<()>().await;
            }
        }
        .boxed()
    }

    /// Swaps in another in-process backend (tests of the reconnect path).
    #[cfg(test)]
    pub fn replace_backend(&self, backend: Arc<dyn Backend>, note: &str) {
        swap(
            &self.shared,
            embedded_conn(backend, &self.client, note.to_owned()),
        );
    }

    /// Connects to `target` on a background thread (connecting may block
    /// for seconds) and swaps every clone over to it. On error the current
    /// backend stays.
    pub fn reconnect(&self, target: Target) -> BoxFuture<'static, Result<(), String>> {
        let seq = self.shared.requested.fetch_add(1, Ordering::SeqCst) + 1;
        let (tx, rx) = futures::channel::oneshot::channel();
        let client = self.client.clone();
        let spawned = std::thread::Builder::new()
            .name("dispatcher-reconnect".into())
            .spawn(move || {
                let conn = match target {
                    Target::Daemon { start } => connect_daemon(&client, start).map(|(c, _)| c),
                    Target::Embedded { reason } => {
                        embedded_host_conn(&client, format!("embedded: {reason}"))
                    }
                };
                let _ = tx.send(conn);
            });
        let shared = Arc::clone(&self.shared);
        async move {
            spawned.map_err(|e| format!("cannot start a thread: {e}"))?;
            let conn = rx
                .await
                .map_err(|_| "the connection attempt stopped".to_owned())??;
            // A later reconnect wins, whichever finishes first.
            if shared.requested.load(Ordering::SeqCst) != seq {
                return Ok(());
            }
            swap(&shared, conn);
            Ok(())
        }
        .boxed()
    }

    /// Every registry action, sorted by id.
    pub fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.conn().backend.specs()
    }

    /// Every event from now on.
    pub fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        self.conn().backend.subscribe()
    }

    /// Runs `action` with a JSON input.
    pub fn invoke(
        &self,
        action: &str,
        input: Value,
    ) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.invoke_cancellable(action, input, CancellationToken::new())
    }

    /// Runs `action`; cancelling `cancel` ends it with a `cancelled` error.
    pub fn invoke_cancellable(
        &self,
        action: &str,
        input: Value,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<Value, ActionError>> {
        let conn = self.conn();
        let invocation = Invocation::new(action, input, conn.caller.clone()).with_cancel(cancel);
        conn.backend.invoke(invocation)
    }

    /// Runs `action` with a typed input and decodes its output.
    pub fn call<T: DeserializeOwned + Send + 'static>(
        &self,
        action: &str,
        input: impl Serialize,
    ) -> impl Future<Output = Result<T, ActionError>> + Send + 'static {
        let input = serde_json::to_value(input);
        let fut = input.map(|input| self.invoke(action, input));
        async move {
            let output = fut
                .map_err(|e| ActionError::internal(format!("cannot encode the input: {e}")))?
                .await?;
            decode(output)
        }
        .boxed()
    }

    /// Creates the demo workspace (`dispatch init --example`) in `dir`
    /// through this backend's actions.
    pub fn create_demo_workspace(
        &self,
        dir: std::path::PathBuf,
    ) -> BoxFuture<'static, Result<dispatcher_core::actions::OpenWorkspaceOutput, ActionError>>
    {
        let conn = self.conn();
        async move {
            let caller = conn.caller.clone();
            dispatcher_host::example::create_demo_workspace(&*conn.backend, caller, &dir, None)
                .await
        }
        .boxed()
    }

    /// Starts `action` as a background job: it outlives this call and, on
    /// the daemon, the window.
    pub fn spawn_job(
        &self,
        action: &str,
        input: Value,
    ) -> BoxFuture<'static, Result<JobId, ActionError>> {
        let conn = self.conn();
        let invocation = Invocation::new(action, input, conn.caller.clone());
        conn.backend.spawn_job(invocation)
    }

    /// A snapshot of a job, with its result once finished.
    pub fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        self.conn().backend.job(id)
    }

    /// Asks a job to stop.
    pub fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        self.conn().backend.cancel_job(id)
    }
}

/// Decodes an action output into its Rust type.
pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ActionError> {
    serde_json::from_value(value)
        .map_err(|e| ActionError::internal(format!("unexpected action output: {e}")))
}

/// Makes `conn` the current connection of every clone. The old backend
/// (and its runtime) goes once in-flight calls holding it finish.
fn swap(shared: &Shared, conn: Conn) {
    let old = match shared.conn.write() {
        Ok(mut slot) => std::mem::replace(&mut *slot, Arc::new(conn)),
        Err(poisoned) => std::mem::replace(&mut *poisoned.into_inner(), Arc::new(conn)),
    };
    shared.generation.send_modify(|g| *g += 1);
    drop(old);
}

/// Whether `DISPATCHER_NO_DAEMON` asks for an embedded host.
pub fn no_daemon() -> bool {
    std::env::var_os(NO_DAEMON_ENV).is_some_and(|v| !v.is_empty() && v != "0")
}

fn embedded_conn(backend: Arc<dyn Backend>, client: &str, note: String) -> Conn {
    Conn {
        backend,
        mode: BackendMode::Embedded,
        note,
        caller: Caller::Ui {
            client: client.to_owned(),
        },
        _runtime: None,
    }
}

/// A new embedded host. The app answers approvals itself, so agent and MCP
/// writes park for this window instead of being denied at once. It can
/// install the browser's native host with the bundled `dispatch`.
fn embedded_host_conn(client: &str, note: String) -> Result<Conn, String> {
    let mut builder = Host::builder().approvals(ApprovalMode::Interactive);
    if let Some(path) = dispatcher_host::known_workspaces_path() {
        builder = builder.known_workspaces_file(path);
    }
    #[cfg(unix)]
    if let (Some(exe), Ok(socket)) = (
        find_dispatch(),
        dispatcher_protocol::DISPATCHER.default_socket_path(),
    ) {
        builder = builder.native_host(exe, socket);
    }
    let host = builder
        .build()
        .map_err(|e| format!("cannot start the embedded host: {e}"))?;
    Ok(embedded_conn(Arc::new(host), client, note))
}

/// The `dispatch` binary: next to the app's executable (an app bundle or a
/// cargo target dir), else on `PATH`.
#[cfg(unix)]
pub fn find_dispatch() -> Option<std::path::PathBuf> {
    let name = "dispatch";
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(name)))
        .filter(|p| p.is_file());
    sibling.or_else(|| {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(name))
                .find(|p| p.is_file())
        })
    })
}

/// Connects to the daemon. With `start`, first runs `dispatch daemon start`
/// in the background and waits for the socket.
#[cfg(unix)]
fn connect_daemon(
    client_name: &str,
    start: bool,
) -> Result<(Conn, Option<(Notice, String)>), String> {
    use dispatcher_protocol::{
        Client, ClientInfo, ClientKind, DISPATCHER, connect_or_spawn_with, replace_if_outdated,
    };

    let path = DISPATCHER
        .default_socket_path()
        .map_err(|e| format!("no daemon socket path: {e}"))?;
    let dispatch = if start {
        Some(find_dispatch().ok_or("cannot start the daemon: no `dispatch` binary found")?)
    } else {
        if !path.exists() {
            return Err(format!("no daemon at {}", path.display()));
        }
        None
    };
    // The client's reader and writer tasks need a tokio runtime; one small
    // worker is plenty for a single connection.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("dispatcher-client")
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the client runtime: {e}"))?;
    let info = ClientInfo::new(client_name, ClientKind::Ui, env!("CARGO_PKG_VERSION"));
    let budget = if start {
        DAEMON_START_TIMEOUT
    } else {
        DAEMON_CONNECT_TIMEOUT
    };
    let connected = runtime.block_on(async {
        tokio::time::timeout(budget + DAEMON_CONNECT_TIMEOUT, async {
            let client = match &dispatch {
                Some(exe) => connect_or_spawn_with(&path, || spawn_daemon(exe, &path), budget)
                    .await
                    .map_err(|e| e.to_string())?,
                None => Client::connect(&path).await.map_err(|e| e.to_string())?,
            };
            let init = client
                .initialize(info.clone())
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((client, init))
        })
        .await
    });
    let what = if start { "started daemon" } else { "daemon" };
    let (client, init) = match connected {
        Ok(Ok(connected)) => connected,
        Ok(Err(e)) => return Err(format!("{what} at {} unreachable: {e}", path.display())),
        Err(_) => return Err(format!("{what} at {} did not answer", path.display())),
    };
    // Replacing a daemon needs the binary to start, and its identity as that
    // binary reports it (so a restart lands on the build we compare with and
    // can't loop); without them, keep the daemon.
    let sibling = find_dispatch().and_then(|exe| sibling_build(&exe).map(|build| (exe, build)));
    let (client, startup_notice) = match sibling {
        Some((exe, local)) => {
            let checked = runtime.block_on(replace_if_outdated(
                client,
                init,
                &path,
                &local,
                info,
                || spawn_daemon(&exe, &path),
                DAEMON_RESTART_TIMEOUT,
            ));
            match checked {
                Ok(checked) => {
                    let notice = upgrade_notice(&checked.outcome, &checked.init, &local);
                    if let Some((_, message)) = &notice {
                        eprintln!("dispatcher: {message}");
                    }
                    (checked.client, notice)
                }
                Err(e) => return Err(format!("cannot restart the outdated daemon: {e}")),
            }
        }
        None => (client, None),
    };
    // The daemon fixes the caller from the handshake; this copy is only for
    // display, the daemon ignores what an invocation claims.
    let caller = client.caller().unwrap_or_else(|| Caller::Ui {
        client: client_name.to_owned(),
    });
    let note = match &dispatch {
        Some(exe) => format!(
            "daemon at {}, started with {} daemon start",
            path.display(),
            exe.display()
        ),
        None => format!("daemon at {}", path.display()),
    };
    let conn = Conn {
        backend: Arc::new(client),
        mode: BackendMode::Daemon,
        note,
        caller,
        _runtime: Some(Arc::new(RuntimeGuard(Some(runtime)))),
    };
    Ok((conn, startup_notice))
}

/// `dispatch build-id`: the bundled binary's own build identity. `None` if it
/// can't say (an older `dispatch` without the command).
#[cfg(unix)]
fn sibling_build(exe: &std::path::Path) -> Option<dispatcher_protocol::BuildInfo> {
    let output = std::process::Command::new(exe)
        .arg("build-id")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

/// What to tell the user about the daemon's build, if anything.
#[cfg(unix)]
fn upgrade_notice(
    outcome: &dispatcher_protocol::Outcome,
    init: &dispatcher_protocol::InitializeResult,
    local: &dispatcher_protocol::BuildInfo,
) -> Option<(Notice, String)> {
    use dispatcher_protocol::{Freshness, Outcome};
    let daemon = &init.server;
    match outcome {
        Outcome::Current => None,
        Outcome::Restarted { was } => Some((
            Notice::Info,
            format!(
                "Restarted the daemon after an update (was {}, now {})",
                was.label(),
                daemon.label()
            ),
        )),
        Outcome::Busy { busy } => Some((
            Notice::Warning,
            format!(
                "Restart the daemon to finish updating: it runs {} (this app ships {}) and is \
                 busy ({}). Once it is idle, run `dispatch daemon stop` and reopen the app.",
                daemon.label(),
                local.label(),
                busy.join(", ")
            ),
        )),
        Outcome::NotOlder(Freshness::Newer) => Some((
            Notice::Warning,
            format!(
                "The daemon ({}) is newer than this app ({}); update the app.",
                daemon.label(),
                local.label()
            ),
        )),
        Outcome::NotOlder(_) => Some((
            Notice::Warning,
            format!(
                "The daemon runs another build ({}) than this app ({}).",
                daemon.label(),
                local.label()
            ),
        )),
    }
}

/// Runs `dispatch --socket <socket> daemon start` without waiting for it;
/// the caller polls the socket. A thread reaps the child so it never
/// lingers as a zombie.
#[cfg(unix)]
fn spawn_daemon(exe: &std::path::Path, socket: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    let mut child = Command::new(exe)
        .arg("--socket")
        .arg(socket)
        .args(["daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own process group: a Ctrl-C in the terminal that started the
        // app must not reach it.
        .process_group(0)
        .spawn()?;
    std::thread::Builder::new()
        .name("dispatcher-daemon-start".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

#[cfg(not(unix))]
fn connect_daemon(_client: &str, _start: bool) -> Result<(Conn, Option<(Notice, String)>), String> {
    Err("the daemon transport is unix-only for now".to_owned())
}

#[cfg(not(unix))]
pub fn find_dispatch() -> Option<std::path::PathBuf> {
    None
}
