//! The app's handle on the backend (ARCHITECTURE.md §2b): a running daemon
//! when one answers, otherwise an embedded [`Host`].
//!
//! Every call returns a `'static` future that any executor can await, so
//! views await them from GPUI's `cx.spawn` (ARCHITECTURE.md §3). The UI never
//! mutates state itself: every change is an [`Invocation`] made here.

use std::{fmt, future::Future, sync::Arc, time::Duration};

use dispatcher_core::action::{ActionError, ActionSpec, Caller, CancellationToken, Invocation};
use dispatcher_host::Host;
use dispatcher_protocol::{Backend, EventStream};
use futures::future::{BoxFuture, FutureExt as _};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

/// How long the app waits for a daemon's socket and handshake at startup.
const DAEMON_CONNECT_TIMEOUT: Duration = Duration::from_millis(800);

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
            caller: Caller::Ui {
                client: client.into(),
            },
            _runtime: None,
        }
    }

    /// Connects to a running daemon, or falls back to an embedded host with
    /// the OS keychain. The daemon is not spawned (that comes later).
    pub fn connect(client: &str) -> Result<Self, String> {
        match connect_daemon(client) {
            Ok(api) => Ok(api),
            Err(reason) => {
                eprintln!("dispatcher: {reason}; running embedded");
                let host = Host::builder()
                    .build()
                    .map_err(|e| format!("cannot start the embedded host: {e}"))?;
                Ok(Self::embedded(Arc::new(host), client))
            }
        }
    }

    pub fn mode(&self) -> BackendMode {
        self.mode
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
}

/// Decodes an action output into its Rust type.
pub fn decode<T: DeserializeOwned>(value: Value) -> Result<T, ActionError> {
    serde_json::from_value(value)
        .map_err(|e| ActionError::internal(format!("unexpected action output: {e}")))
}

#[cfg(unix)]
fn connect_daemon(client_name: &str) -> Result<Api, String> {
    use dispatcher_protocol::{Client, ClientInfo, ClientKind, default_socket_path};

    let path = default_socket_path().map_err(|e| format!("no daemon socket path: {e}"))?;
    if !path.exists() {
        return Err(format!("no daemon at {}", path.display()));
    }
    // The client's reader and writer tasks need a tokio runtime; one small
    // worker is plenty for a single connection.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("dispatcher-client")
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start the client runtime: {e}"))?;
    let info = ClientInfo::new(client_name, ClientKind::Ui, env!("CARGO_PKG_VERSION"));
    let connected = runtime.block_on(async {
        tokio::time::timeout(DAEMON_CONNECT_TIMEOUT, async {
            let client = Client::connect(&path).await.map_err(|e| e.to_string())?;
            client.initialize(info).await.map_err(|e| e.to_string())?;
            Ok::<_, String>(client)
        })
        .await
    });
    let client = match connected {
        Ok(Ok(client)) => client,
        Ok(Err(e)) => return Err(format!("daemon at {} unreachable: {e}", path.display())),
        Err(_) => return Err(format!("daemon at {} did not answer", path.display())),
    };
    // The daemon fixes the caller from the handshake; this copy is only for
    // display, the daemon ignores what an invocation claims.
    let caller = client.caller().unwrap_or_else(|| Caller::Ui {
        client: client_name.to_owned(),
    });
    Ok(Api {
        backend: Arc::new(client),
        mode: BackendMode::Daemon,
        caller,
        _runtime: Some(Arc::new(RuntimeGuard(Some(runtime)))),
    })
}

#[cfg(not(unix))]
fn connect_daemon(_client: &str) -> Result<Api, String> {
    Err("the daemon transport is unix-only for now".to_owned())
}
