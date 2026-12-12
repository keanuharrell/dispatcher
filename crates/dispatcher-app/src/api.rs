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

use std::{fmt, future::Future, sync::Arc, time::Duration};

use dispatcher_core::action::{
    ActionError, ActionSpec, Caller, CancellationToken, Invocation, Job, JobId,
};
use dispatcher_host::{ApprovalMode, Host};
use dispatcher_protocol::{Backend, EventStream};
use futures::future::{BoxFuture, FutureExt as _};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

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

/// A cloneable handle on the backend, plus the caller every invocation from
/// this window runs as.
#[derive(Clone)]
pub struct Api {
    backend: Arc<dyn Backend>,
    mode: BackendMode,
    /// How startup chose the backend (status bar tooltip).
    note: String,
    /// Something to tell the user once the window opens (an outdated daemon
    /// that couldn't be restarted).
    startup_notice: Option<(Notice, String)>,
    caller: Caller,
    /// Keeps the daemon client's runtime alive (daemon mode only).
    _runtime: Option<Arc<RuntimeGuard>>,
}

impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Api")
            .field("mode", &self.mode)
            .field("caller", &self.caller)
            .finish_non_exhaustive()
    }
}

impl Api {
    /// Wraps an in-process backend (an embedded host, or a test host).
    pub fn embedded(backend: Arc<dyn Backend>, client: impl Into<String>) -> Self {
        Self {
            backend,
            mode: BackendMode::Embedded,
            note: "embedded host".to_owned(),
            startup_notice: None,
            caller: Caller::Ui {
                client: client.into(),
            },
            _runtime: None,
        }
    }

    /// Picks the backend at startup (see the module docs for the order).
    /// Blocks for up to a few seconds while a daemon starts, so call it
    /// before the event loop runs.
    pub fn connect(client: &str) -> Result<Self, String> {
        let no_daemon = std::env::var_os(NO_DAEMON_ENV).is_some_and(|v| !v.is_empty() && v != "0");
        let reason = if no_daemon {
            format!("{NO_DAEMON_ENV} is set")
        } else {
            match connect_daemon(client, false) {
                Ok(api) => return Ok(api),
                Err(first) => match connect_daemon(client, true) {
                    Ok(api) => return Ok(api),
                    Err(started) => format!("{first}; {started}"),
                },
            }
        };
        eprintln!("dispatcher: {reason}; running embedded");
        // The app answers approvals itself, so agent and MCP writes park
        // for this window instead of being denied at once.
        let host = Host::builder()
            .approvals(ApprovalMode::Interactive)
            .build()
            .map_err(|e| format!("cannot start the embedded host: {e}"))?;
        let mut api = Self::embedded(Arc::new(host), client);
        api.note = format!("embedded: {reason}");
        Ok(api)
    }

    pub fn mode(&self) -> BackendMode {
        self.mode
    }

    /// Why this backend was chosen.
    pub fn note(&self) -> &str {
        &self.note
    }

    /// A message for the user from startup, shown once the window opens.
    pub fn startup_notice(&self) -> Option<(Notice, &str)> {
        self.startup_notice
            .as_ref()
            .map(|(kind, message)| (*kind, message.as_str()))
    }

    /// Every registry action, sorted by id.
    pub fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.backend.specs()
    }

    /// Every event from now on.
    pub fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        self.backend.subscribe()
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
        let invocation = Invocation::new(action, input, self.caller.clone()).with_cancel(cancel);
        self.backend.invoke(invocation)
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
        let backend = self.backend.clone();
        let caller = self.caller.clone();
        async move {
            dispatcher_host::example::create_demo_workspace(&*backend, caller, &dir, None).await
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
        let invocation = Invocation::new(action, input, self.caller.clone());
        self.backend.spawn_job(invocation)
    }

    /// A snapshot of a job, with its result once finished.
    pub fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        self.backend.job(id)
    }

    /// Asks a job to stop.
    pub fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        self.backend.cancel_job(id)
    }
}

/// Decodes an action output into its Rust type.
pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ActionError> {
    serde_json::from_value(value)
        .map_err(|e| ActionError::internal(format!("unexpected action output: {e}")))
}

/// The `dispatch` binary: next to the app's executable (an app bundle or a
/// cargo target dir), else on `PATH`.
#[cfg(unix)]
fn find_dispatch() -> Option<std::path::PathBuf> {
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
fn connect_daemon(client_name: &str, start: bool) -> Result<Api, String> {
    use dispatcher_protocol::{
        Client, ClientInfo, ClientKind, connect_or_spawn_with, default_socket_path,
        replace_if_outdated,
    };

    let path = default_socket_path().map_err(|e| format!("no daemon socket path: {e}"))?;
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
    Ok(Api {
        backend: Arc::new(client),
        mode: BackendMode::Daemon,
        note,
        startup_notice,
        caller,
        _runtime: Some(Arc::new(RuntimeGuard(Some(runtime)))),
    })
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
fn connect_daemon(_client: &str, _start: bool) -> Result<Api, String> {
    Err("the daemon transport is unix-only for now".to_owned())
}
