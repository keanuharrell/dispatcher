//! The client: a connection to the daemon with typed methods, an event
//! stream, and a [`Backend`] implementation.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::future::{BoxFuture, Either, FutureExt, select};
use futures::stream::{self, BoxStream, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::AbortHandle;
use windlass_core::action::{ActionError, ActionSpec, Caller, Invocation, Job, JobId};
use windlass_core::secrets::CallerSecretEnv;

use crate::backend::{Backend, EventStream, WireEvent};
use crate::frame::{Frame, read_frame};
use crate::wire::{
    self, CancelJobResult, CancelRequestParams, ClientInfo, DaemonStatus, DetachedResult, Empty,
    IdleShutdown, InitializeParams, InitializeResult, InvokeParams, JobParams, Lagged,
    PROTOCOL_VERSION, RpcError, SubscribeParams, error_codes, methods, notifications,
};

/// Events buffered per [`Client::events`] stream before it lags.
const CLIENT_EVENT_CAPACITY: usize = 1024;

/// Errors from [`Client`] calls.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("cannot connect to the daemon at {}: {source}", path.display())]
    Connect { path: PathBuf, source: io::Error },
    #[error("cannot start the daemon: {0}")]
    Spawn(io::Error),
    /// The connection was already closed: the request was never sent.
    #[error("the connection to the daemon is closed")]
    Closed,
    /// The connection closed after the request was sent and before its
    /// reply: the daemon may or may not have handled it.
    #[error("the connection to the daemon was lost before the reply")]
    Lost,
    /// The action (or the backend behind the daemon) failed.
    #[error(transparent)]
    Action(ActionError),
    /// A protocol-level error from the daemon.
    #[error(transparent)]
    Rpc(RpcError),
    #[error("invalid message from the daemon: {0}")]
    Decode(serde_json::Error),
    #[error("message of {size} bytes exceeds the {max}-byte limit")]
    TooLarge { size: usize, max: usize },
    /// A daemon asked to exit still held its socket after this long.
    #[error("the daemon did not exit within {}s", .0.as_secs())]
    NotStopped(Duration),
}

impl ClientError {
    /// The error as an [`ActionError`], for the [`Backend`] impl: action
    /// errors pass through, anything else becomes `transport`.
    ///
    /// Every error but an action's carries `details.daemon`
    /// ([`is_connection_error`](crate::is_connection_error)): when the
    /// request certainly didn't reach a daemon ([`Closed`](Self::Closed),
    /// [`Connect`](Self::Connect)) it is `"unreachable"`, safe to retry on a
    /// new connection; when the connection broke after it was sent
    /// ([`Lost`](Self::Lost)) `"lost"`; otherwise `"failed"`.
    pub fn into_action_error(self) -> ActionError {
        let state = match &self {
            Self::Action(_) => None,
            Self::Closed | Self::Connect { .. } => Some(wire::DAEMON_UNREACHABLE),
            Self::Lost => Some(wire::DAEMON_LOST),
            _ => Some(wire::DAEMON_FAILED),
        };
        match (self, state) {
            (Self::Action(e), _) => e,
            (other, state) => ActionError::transport(format!("daemon: {other}"))
                .with_details(json!({ "daemon": state.unwrap_or(wire::DAEMON_FAILED) })),
        }
    }
}

impl From<RpcError> for ClientError {
    fn from(error: RpcError) -> Self {
        match error.action_error() {
            Some(e) => Self::Action(e),
            None => Self::Rpc(error),
        }
    }
}

/// Client settings.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Largest message sent or accepted. Default
    /// [`DEFAULT_MAX_MESSAGE_BYTES`](crate::DEFAULT_MAX_MESSAGE_BYTES).
    pub max_message_bytes: usize,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            max_message_bytes: wire::DEFAULT_MAX_MESSAGE_BYTES,
        }
    }
}

type Reply = Result<Value, RpcError>;

/// State shared between the client handle and its reader task.
struct Shared<E> {
    state: Mutex<State<E>>,
}

struct State<E> {
    pending: HashMap<u64, oneshot::Sender<Reply>>,
    /// `None` once the connection closed, which also ends event streams.
    events: Option<broadcast::Sender<Result<E, Lagged>>>,
}

impl<E> Shared<E> {
    fn lock(&self) -> MutexGuard<'_, State<E>> {
        // Every mutation is a single insert/remove, so a poisoned state is
        // still consistent.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        let mut state = self.lock();
        state.events = None;
        // Dropping the senders wakes every waiter with `Closed`.
        state.pending.clear();
    }
}

struct Inner<E> {
    out: mpsc::Sender<Vec<u8>>,
    shared: Arc<Shared<E>>,
    next_id: AtomicU64,
    max: usize,
    reader: AbortHandle,
    initialized: Mutex<Option<InitializeResult>>,
}

impl<E> Drop for Inner<E> {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// A connection to the daemon, whose events are `E` (the product's event
/// type). Cheap to clone; clones share the connection, which closes when the
/// last clone is dropped.
///
/// Call [`initialize`](Self::initialize) first. Requests may be issued
/// concurrently from many tasks; responses are matched by id.
pub struct Client<E> {
    inner: Arc<Inner<E>>,
}

impl<E> Clone for Client<E> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<E> fmt::Debug for Client<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("caller", &self.caller())
            .finish_non_exhaustive()
    }
}

impl<E> Client<E> {
    /// The result of a successful [`initialize`](Self::initialize).
    pub fn server(&self) -> Option<InitializeResult> {
        self.inner
            .initialized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The caller this connection runs as, once initialized.
    pub fn caller(&self) -> Option<Caller> {
        self.server().map(|s| s.caller)
    }
}

impl<E: WireEvent> Client<E> {
    /// Connects to the socket at `path`. Must be called inside a tokio
    /// runtime (it spawns the connection's reader and writer tasks).
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self, ClientError> {
        Self::connect_with(path, ClientConfig::default()).await
    }

    /// [`connect`](Self::connect) with explicit settings.
    pub async fn connect_with(
        path: impl AsRef<Path>,
        config: ClientConfig,
    ) -> Result<Self, ClientError> {
        let path = path.as_ref();
        let stream = UnixStream::connect(path)
            .await
            .map_err(|source| ClientError::Connect {
                path: path.to_owned(),
                source,
            })?;
        Ok(Self::from_stream(stream, config))
    }

    /// Wraps an already connected stream.
    pub fn from_stream(stream: UnixStream, config: ClientConfig) -> Self {
        let (read, write) = stream.into_split();
        let (events, _) = broadcast::channel(CLIENT_EVENT_CAPACITY);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                pending: HashMap::new(),
                events: Some(events),
            }),
        });
        let (out, out_rx) = mpsc::channel(64);
        tokio::spawn(write_loop(write, out_rx));
        let reader = tokio::spawn(read_loop(
            read,
            Arc::clone(&shared),
            config.max_message_bytes,
        ));
        Self {
            inner: Arc::new(Inner {
                out,
                shared,
                next_id: AtomicU64::new(1),
                max: config.max_message_bytes,
                reader: reader.abort_handle(),
                initialized: Mutex::new(None),
            }),
        }
    }

    /// The handshake; must be the first call. Fixes the [`Caller`] every
    /// invocation on this connection runs as.
    pub async fn initialize(&self, client: ClientInfo) -> Result<InitializeResult, ClientError> {
        let params = InitializeParams {
            protocol_version: PROTOCOL_VERSION,
            client,
        };
        let result: InitializeResult = self.request(methods::INITIALIZE, params).await?;
        *self
            .inner
            .initialized
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(result.clone());
        Ok(result)
    }

    /// `actions.list`.
    pub async fn actions(&self) -> Result<Vec<ActionSpec>, ClientError> {
        self.request(methods::ACTIONS_LIST, Empty {}).await
    }

    /// `actions.invoke`: runs an action and returns its output.
    pub async fn invoke(&self, action: &str, input: Value) -> Result<Value, ClientError> {
        let params = InvokeParams {
            action: action.to_owned(),
            input,
            detach: false,
            secret_env: None,
        };
        self.request(methods::ACTIONS_INVOKE, params).await
    }

    /// `actions.invoke` with `detach: true`: starts a job.
    pub async fn invoke_detached(&self, action: &str, input: Value) -> Result<JobId, ClientError> {
        self.invoke_detached_with(action, input, None).await
    }

    /// [`invoke_detached`](Self::invoke_detached) forwarding the caller's
    /// `<PREFIX>_SECRET_*` variables.
    pub async fn invoke_detached_with(
        &self,
        action: &str,
        input: Value,
        secret_env: Option<CallerSecretEnv>,
    ) -> Result<JobId, ClientError> {
        let params = InvokeParams {
            action: action.to_owned(),
            input,
            detach: true,
            secret_env,
        };
        let result: DetachedResult = self.request(methods::ACTIONS_INVOKE, params).await?;
        Ok(result.job_id)
    }

    /// `jobs.list`.
    pub async fn jobs(&self) -> Result<Vec<Job>, ClientError> {
        self.request(methods::JOBS_LIST, Empty {}).await
    }

    /// `jobs.get`; `None` for an unknown id.
    pub async fn job(&self, job_id: &JobId) -> Result<Option<Job>, ClientError> {
        let params = JobParams {
            job_id: job_id.clone(),
        };
        self.request(methods::JOBS_GET, params).await
    }

    /// `jobs.cancel`; `false` if the job is unknown or finished.
    pub async fn cancel_job(&self, job_id: &JobId) -> Result<bool, ClientError> {
        let params = JobParams {
            job_id: job_id.clone(),
        };
        let result: CancelJobResult = self.request(methods::JOBS_CANCEL, params).await?;
        Ok(result.cancelled)
    }

    /// `events.subscribe`: starts (or re-filters) event delivery. `types`
    /// are event `type`s such as `"request_changed"`; `None` means all.
    /// Read the events from [`events`](Self::events), created before this
    /// call so none are missed.
    pub async fn subscribe_events(&self, types: Option<Vec<String>>) -> Result<(), ClientError> {
        let _: Empty = self
            .request(methods::EVENTS_SUBSCRIBE, SubscribeParams { types })
            .await?;
        Ok(())
    }

    /// `events.unsubscribe`.
    pub async fn unsubscribe_events(&self) -> Result<(), ClientError> {
        let _: Empty = self.request(methods::EVENTS_UNSUBSCRIBE, Empty {}).await?;
        Ok(())
    }

    /// Events delivered on this connection from now on (after
    /// [`subscribe_events`](Self::subscribe_events)). Ends when the
    /// connection closes. Lag notices are skipped; use
    /// [`event_items`](Self::event_items) to see them.
    pub fn events(&self) -> BoxStream<'static, E> {
        self.event_items()
            .filter_map(|item| futures::future::ready(item.ok()))
            .boxed()
    }

    /// Like [`events`](Self::events), but with `Err(Lagged)` items where
    /// events were dropped, by the daemon (`events.lagged`) or because this
    /// stream wasn't polled fast enough.
    pub fn event_items(&self) -> EventStream<E> {
        let Some(rx) = self
            .inner
            .shared
            .lock()
            .events
            .as_ref()
            .map(|tx| tx.subscribe())
        else {
            return stream::empty().boxed();
        };
        stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Ok(item) => Some((item, rx)),
                Err(broadcast::error::RecvError::Lagged(missed)) => {
                    Some((Err(Lagged { missed }), rx))
                }
                Err(broadcast::error::RecvError::Closed) => None,
            }
        })
        .boxed()
    }

    /// `daemon.status`.
    pub async fn status(&self) -> Result<DaemonStatus, ClientError> {
        self.request(methods::DAEMON_STATUS, Empty {}).await
    }

    /// `daemon.shutdown`: asks the daemon to exit.
    pub async fn shutdown(&self) -> Result<(), ClientError> {
        let _: Empty = self.request(methods::DAEMON_SHUTDOWN, Empty {}).await?;
        Ok(())
    }

    /// `daemon.shutdown_if_idle`: asks the daemon to exit unless something
    /// else uses it (other clients, jobs, pending approvals, ...).
    ///
    /// A daemon from before that method (0.1.0) gets an approximation:
    /// `daemon.status` and `jobs.list`, then `daemon.shutdown` if this is its
    /// only client and no job is queued or running. Such a daemon can't say
    /// whether it has pending approvals (whoever waits on one is normally
    /// connected) or was started by hand with custom flags, which its
    /// replacement won't have: a one-time cost of leaving 0.1.0
    /// (ARCHITECTURE.md §2b, "Upgrades").
    pub async fn shutdown_if_idle(&self) -> Result<IdleShutdown, ClientError> {
        match self
            .request(methods::DAEMON_SHUTDOWN_IF_IDLE, Empty {})
            .await
        {
            Err(ClientError::Rpc(e)) if e.code == error_codes::METHOD_NOT_FOUND => {}
            other => return other,
        }
        let status = self.status().await?;
        let live = self
            .jobs()
            .await?
            .iter()
            .filter(|j| crate::backend::is_live(j))
            .count();
        let mut busy = Vec::new();
        if live > 0 {
            busy.push(format!("{live} running job(s)"));
        }
        let others = status.clients.saturating_sub(1);
        if others > 0 {
            busy.push(format!("{others} other client(s)"));
        }
        if busy.is_empty() {
            // The daemon may close the connection before the reply arrives.
            let _ = self.shutdown().await;
        }
        Ok(IdleShutdown {
            shutdown: busy.is_empty(),
            busy,
        })
    }

    /// Any method, typed.
    pub async fn request<R: DeserializeOwned>(
        &self,
        method: &str,
        params: impl Serialize,
    ) -> Result<R, ClientError> {
        let params = serde_json::to_value(params).map_err(ClientError::Decode)?;
        let value = self.request_value(method, params, None).await?;
        serde_json::from_value(value).map_err(ClientError::Decode)
    }

    /// Sends a request and awaits its response. If `cancel` fires (or the
    /// returned future is dropped) first, the daemon gets a
    /// `$/cancelRequest` and the call ends with a `cancelled` error.
    async fn request_value(
        &self,
        method: &str,
        params: Value,
        cancel: Option<windlass_core::action::CancellationToken>,
    ) -> Result<Value, ClientError> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let line = serde_json::to_vec(&wire::request(&json!(id), method, params))
            .map_err(ClientError::Decode)?;
        if line.len() > self.inner.max {
            return Err(ClientError::TooLarge {
                size: line.len(),
                max: self.inner.max,
            });
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.inner.shared.lock();
            if state.events.is_none() {
                return Err(ClientError::Closed);
            }
            state.pending.insert(id, tx);
        }
        let mut guard = PendingGuard {
            inner: &self.inner,
            id,
            armed: true,
        };
        self.inner
            .out
            .send(line)
            .await
            .map_err(|_| ClientError::Closed)?;
        let reply = match cancel {
            None => rx.await,
            Some(token) => match select(rx, Box::pin(token.cancelled())).await {
                Either::Left((reply, _)) => reply,
                // The guard sends `$/cancelRequest` when it drops.
                Either::Right(((), _)) => {
                    return Err(ClientError::Action(ActionError::cancelled(
                        "the invocation was cancelled",
                    )));
                }
            },
        };
        guard.armed = false;
        match reply {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error.into()),
            Err(_) => Err(ClientError::Lost),
        }
    }
}

/// Forgets a pending request whose future was dropped or cancelled, and
/// tells the daemon to stop working on it.
struct PendingGuard<'a, E> {
    inner: &'a Inner<E>,
    id: u64,
    armed: bool,
}

impl<E> Drop for PendingGuard<'_, E> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self.inner.shared.lock().pending.remove(&self.id).is_none() {
            return;
        }
        let msg = wire::notification(
            methods::CANCEL_REQUEST,
            json!(CancelRequestParams { id: json!(self.id) }),
        );
        if let Ok(line) = serde_json::to_vec(&msg) {
            // Best effort: if the queue is full the daemon still cancels the
            // call when the connection closes.
            let _ = self.inner.out.try_send(line);
        }
    }
}

async fn write_loop(mut write: OwnedWriteHalf, mut rx: mpsc::Receiver<Vec<u8>>) {
    while let Some(mut line) = rx.recv().await {
        line.push(b'\n');
        if write.write_all(&line).await.is_err() {
            return;
        }
    }
    let _ = write.shutdown().await;
}

async fn read_loop<E: WireEvent>(read: OwnedReadHalf, shared: Arc<Shared<E>>, max: usize) {
    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    // An oversized message can't be matched to its request, so it ends the
    // connection like EOF or an I/O error.
    while let Ok(Frame::Line) = read_frame(&mut reader, max, &mut buf).await {
        let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
            continue;
        };
        if let Some(method) = msg.get("method").and_then(Value::as_str) {
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            let item = match method {
                // Unknown event types (from a newer daemon) are skipped.
                notifications::EVENT => match serde_json::from_value::<E>(params) {
                    Ok(event) => Ok(event),
                    Err(_) => continue,
                },
                notifications::EVENTS_LAGGED => match serde_json::from_value::<Lagged>(params) {
                    Ok(lagged) => Err(lagged),
                    Err(_) => continue,
                },
                _ => continue,
            };
            if let Some(events) = &shared.lock().events {
                let _ = events.send(item);
            }
            continue;
        }
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let reply = match (msg.get("result"), msg.get("error")) {
            (_, Some(error)) => Err(serde_json::from_value(error.clone()).unwrap_or_else(|e| {
                RpcError::new(
                    wire::error_codes::INTERNAL_ERROR,
                    format!("malformed error: {e}"),
                )
            })),
            (Some(result), None) => Ok(result.clone()),
            (None, None) => Ok(Value::Null),
        };
        let waiter = shared.lock().pending.remove(&id);
        if let Some(waiter) = waiter {
            let _ = waiter.send(reply);
        }
    }
    shared.close();
}

impl<E: WireEvent> Backend for Client<E> {
    type Event = E;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        let this = self.clone();
        async move { this.actions().await.map_err(ClientError::into_action_error) }.boxed()
    }

    /// `invocation.caller` is ignored: the daemon uses the connection's.
    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        let this = self.clone();
        async move {
            let params = InvokeParams {
                action: invocation.action,
                input: invocation.input,
                detach: false,
                secret_env: invocation.secret_env,
            };
            let params = serde_json::to_value(params)
                .map_err(|e| ActionError::internal(format!("cannot encode params: {e}")))?;
            this.request_value(methods::ACTIONS_INVOKE, params, Some(invocation.cancel))
                .await
                .map_err(ClientError::into_action_error)
        }
        .boxed()
    }

    /// `invocation.caller` is ignored, and so is `invocation.cancel` (use
    /// `cancel_job`).
    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        let this = self.clone();
        async move {
            this.invoke_detached_with(&invocation.action, invocation.input, invocation.secret_env)
                .await
                .map_err(ClientError::into_action_error)
        }
        .boxed()
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        let this = self.clone();
        async move {
            Client::jobs(&this)
                .await
                .map_err(ClientError::into_action_error)
        }
        .boxed()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        let this = self.clone();
        async move {
            Client::job(&this, &id)
                .await
                .map_err(ClientError::into_action_error)
        }
        .boxed()
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        let this = self.clone();
        async move {
            Client::cancel_job(&this, &id)
                .await
                .map_err(ClientError::into_action_error)
        }
        .boxed()
    }

    /// Subscribes this connection to every event type (replacing any filter
    /// set with [`Client::subscribe_events`]).
    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<E>, ActionError>> {
        let this = self.clone();
        let stream = self.event_items();
        async move {
            this.subscribe_events(None)
                .await
                .map_err(ClientError::into_action_error)?;
            Ok(stream)
        }
        .boxed()
    }
}

/// Connects to the daemon, starting it if needed: tries `path`; if that
/// fails, calls `spawn` (which should start the daemon in the background
/// and return at once) and retries with backoff for up to about 5 seconds.
///
/// Spawning the actual binary is the caller's business (the CLI and the app
/// know where it lives).
pub async fn connect_or_spawn<E: WireEvent>(
    path: impl AsRef<Path>,
    spawn: impl FnOnce() -> io::Result<()>,
) -> Result<Client<E>, ClientError> {
    connect_or_spawn_with(path, spawn, Duration::from_secs(5)).await
}

/// [`connect_or_spawn`] with an explicit retry budget.
pub async fn connect_or_spawn_with<E: WireEvent>(
    path: impl AsRef<Path>,
    spawn: impl FnOnce() -> io::Result<()>,
    timeout: Duration,
) -> Result<Client<E>, ClientError> {
    let path = path.as_ref();
    if let Ok(client) = Client::connect(path).await {
        return Ok(client);
    }
    spawn().map_err(ClientError::Spawn)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut delay = Duration::from_millis(10);
    loop {
        tokio::time::sleep(delay).await;
        match Client::connect(path).await {
            Ok(client) => return Ok(client),
            Err(e) if tokio::time::Instant::now() >= deadline => return Err(e),
            Err(_) => delay = (delay * 2).min(Duration::from_millis(250)),
        }
    }
}
