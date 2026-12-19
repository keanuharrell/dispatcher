//! The server loop: accepts connections on a Unix socket and serves the
//! protocol from a [`Backend`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windlass_core::secrets::CallerSecretEnv;

use futures::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use windlass_core::action::{ActionError, Caller, CancellationToken, Invocation};

use crate::backend::{Backend, EventStream, WireEvent, is_live, is_running};
use crate::build_info::BuildInfo;
use crate::frame::{Frame, read_frame};
use crate::identity::AppIdentity;
use crate::wire::{
    self, CancelJobResult, CancelRequestParams, Capabilities, DaemonStatus, DetachedResult, Empty,
    IdleShutdown, InitializeParams, InitializeResult, InvokeParams, JobParams, PROTOCOL_VERSION,
    RpcError, ServerInfo, SubscribeParams, error_codes, methods, notifications,
};

/// How long connections get to finish (flush responses, let cancelled work
/// wind down) after shutdown or a disconnect before they are aborted.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Server settings.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Largest message accepted or sent. Default
    /// [`DEFAULT_MAX_MESSAGE_BYTES`](crate::DEFAULT_MAX_MESSAGE_BYTES).
    pub max_message_bytes: usize,
    /// Outgoing messages buffered per connection. When a client reads too
    /// slowly, its event forwarder stalls, the event bus drops events for it
    /// and it gets an `events.lagged` notification.
    pub write_queue: usize,
    /// Reported in `initialize` and `daemon.status`.
    pub server_name: String,
    /// Only variables with this prefix are kept from a client's forwarded
    /// secret variables (`<PREFIX>_SECRET_`, from the identity).
    pub secret_env_prefix: String,
    pub server_version: String,
    /// Reported in `initialize` and `daemon.status`. Default: this process's
    /// [`BuildInfo`].
    pub build_id: Option<String>,
    /// Reported likewise. Default: the current executable.
    pub exe: Option<PathBuf>,
    /// What else keeps the daemon busy, beyond the server's own view (other
    /// connections, queued or running jobs), for `daemon.shutdown_if_idle`.
    pub busy: Option<BusyProbe>,
    /// Live counters the owner can read while the server runs (the daemon's
    /// idle timer uses the client count). Clone it before passing the config.
    pub stats: ServerStats,
}

/// Counters shared between a running server and its owner. Cheap to clone;
/// clones share the counters.
#[derive(Debug, Clone, Default)]
pub struct ServerStats {
    connections: Arc<Mutex<HashMap<u64, Arc<ConnFlags>>>>,
    next_id: Arc<AtomicU64>,
    draining: Arc<AtomicBool>,
}

/// What the stats know about one connection.
#[derive(Debug, Default)]
struct ConnFlags {
    /// The client declared [`ClientInfo::reconnects`](crate::ClientInfo::reconnects).
    reconnects: AtomicBool,
    /// Requests being handled.
    active: AtomicUsize,
    /// A UI or CLI client subscribed to `approval_requested` events: it can
    /// answer approvals.
    responder: AtomicBool,
}

impl ConnFlags {
    /// Whether this connection keeps the server from being replaced: any
    /// connection does, except a reconnecting one with nothing in flight.
    fn pins(&self) -> bool {
        !self.reconnects.load(Ordering::SeqCst) || self.active.load(Ordering::SeqCst) > 0
    }
}

impl ServerStats {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open connections, as `daemon.status` reports them.
    pub fn clients(&self) -> usize {
        self.lock().len()
    }

    /// Connections that can answer approvals: UI and CLI clients subscribed
    /// to `approval_requested` events (an app window, a CLI watching
    /// approvals). The daemon's approval broker asks this
    /// before waiting for an answer nobody can give.
    pub fn approval_responders(&self) -> usize {
        self.lock()
            .values()
            .filter(|flags| flags.responder.load(Ordering::SeqCst))
            .count()
    }

    /// Connections that keep the server from being replaced: all of them
    /// except those of clients that [reconnect](crate::ClientInfo::reconnects)
    /// and have no request in flight.
    pub fn pinning_clients(&self) -> usize {
        self.pinning_except(None)
    }

    fn pinning_except(&self, except: Option<u64>) -> usize {
        self.lock()
            .iter()
            .filter(|(id, flags)| Some(**id) != except && flags.pins())
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<ConnFlags>>> {
        // Every mutation is a single insert/remove.
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn register(&self) -> (u64, Arc<ConnFlags>) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let flags = Arc::new(ConnFlags::default());
        self.lock().insert(id, Arc::clone(&flags));
        (id, flags)
    }

    fn unregister(&self, id: u64) {
        self.lock().remove(&id);
    }

    /// While set, `actions.invoke` (plain or detached) fails at once with a
    /// `transport` error saying the daemon is restarting. Whoever decides
    /// to stop an idle server sets it *before* checking that it is idle, so
    /// no work can start between the check and the shutdown; it clears it
    /// again if the server turned out busy.
    pub fn set_draining(&self, draining: bool) {
        self.draining.store(draining, Ordering::SeqCst);
    }

    pub fn draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }
}

/// Reasons the owner's state keeps the server busy (pending approvals, an
/// HTTP endpoint, ...), each a short phrase such as `"1 pending approval"`.
/// Empty when idle.
#[derive(Clone)]
pub struct BusyProbe(Arc<dyn Fn() -> Vec<String> + Send + Sync>);

impl BusyProbe {
    pub fn new(probe: impl Fn() -> Vec<String> + Send + Sync + 'static) -> Self {
        Self(Arc::new(probe))
    }

    pub fn reasons(&self) -> Vec<String> {
        (self.0)()
    }
}

impl fmt::Debug for BusyProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BusyProbe")
    }
}

impl ServerConfig {
    /// Defaults for `identity`'s server: its name, and this process's
    /// [`BuildInfo::current_for`] it.
    pub fn new(identity: &AppIdentity) -> Self {
        let build = BuildInfo::current_for(identity);
        Self {
            max_message_bytes: wire::DEFAULT_MAX_MESSAGE_BYTES,
            write_queue: 256,
            server_name: identity.name.into(),
            secret_env_prefix: identity.secret_env_prefix(),
            server_version: build.version,
            build_id: Some(build.build_id),
            exe: build.exe,
            busy: None,
            stats: ServerStats::default(),
        }
    }
}

/// `"1 thing"` / `"2 things"`.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Serves the protocol on `listener` until `shutdown` is cancelled (by the
/// owner, or by a client's `daemon.shutdown`).
///
/// Each connection is handled on its own task and each request on its own
/// task, so responses can come back out of order (matched by id). When a
/// connection closes, its in-flight `actions.invoke` calls are cancelled;
/// detached jobs keep running.
pub async fn serve_with_config<B: Backend + ?Sized>(
    listener: UnixListener,
    backend: Arc<B>,
    shutdown: CancellationToken,
    config: ServerConfig,
) -> io::Result<()> {
    let shared = Arc::new(Shared {
        backend,
        config,
        started: Instant::now(),
        shutdown: shutdown.clone(),
    });
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(connection(stream, Arc::clone(&shared)));
                }
                // Typically EMFILE or a connection reset before accept; the
                // listener itself is fine, so back off briefly and go on.
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    // Connections watch `shutdown` too; give them a moment to flush.
    let drain = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        connections.abort_all();
    }
    Ok(())
}

struct Shared<B: ?Sized> {
    backend: Arc<B>,
    config: ServerConfig,
    started: Instant,
    shutdown: CancellationToken,
}

impl<B: Backend + ?Sized> Shared<B> {
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            name: self.config.server_name.clone(),
            version: self.config.server_version.clone(),
            pid: std::process::id(),
            build_id: self.config.build_id.clone(),
            exe: self.config.exe.clone(),
        }
    }

    /// Starts draining, then checks [`busy`](Self::busy); stops draining
    /// again unless idle (see [`ServerStats::set_draining`]).
    async fn drain_if_idle(&self, own: u64) -> Result<Vec<String>, RpcError> {
        let stats = &self.config.stats;
        stats.set_draining(true);
        let busy = self.busy(own).await;
        if !matches!(&busy, Ok(b) if b.is_empty()) {
            stats.set_draining(false);
        }
        busy
    }

    /// Why the daemon can't exit now, as seen from connection `own` (which
    /// doesn't count itself).
    async fn busy(&self, own: u64) -> Result<Vec<String>, RpcError> {
        let jobs = self.backend.jobs().await.map_err(action)?;
        let mut busy = Vec::new();
        let live = jobs.iter().filter(|j| is_live(j)).count();
        if live > 0 {
            busy.push(count(live, "running job", "running jobs"));
        }
        let others = self.config.stats.pinning_except(Some(own));
        if others > 0 {
            busy.push(count(others, "other client", "other clients"));
        }
        if let Some(probe) = &self.config.busy {
            busy.extend(probe.reasons());
        }
        Ok(busy)
    }
}

/// Per-connection state shared with request tasks.
struct Conn<B: ?Sized> {
    shared: Arc<Shared<B>>,
    /// This connection in [`ServerStats`].
    id: u64,
    flags: Arc<ConnFlags>,
    out: mpsc::Sender<Vec<u8>>,
    /// Cancel tokens of in-flight requests, keyed by the request id's JSON.
    inflight: Mutex<HashMap<String, CancellationToken>>,
    /// The event forwarder task, while subscribed.
    subscription: Mutex<Option<AbortHandle>>,
}

impl<B: ?Sized> Conn<B> {
    /// Queues a message, replacing a response that is too large with an
    /// error so the client isn't left waiting.
    async fn send(&self, msg: Value) {
        let Ok(mut bytes) = serde_json::to_vec(&msg) else {
            return;
        };
        let max = self.shared.config.max_message_bytes;
        if bytes.len() > max {
            let Some(id) = msg.get("id").filter(|_| msg.get("method").is_none()) else {
                // An oversized notification is dropped.
                return;
            };
            let replacement = wire::response(id, Err(RpcError::too_large(max)));
            let Ok(b) = serde_json::to_vec(&replacement) else {
                return;
            };
            bytes = b;
        }
        // Fails only once the writer is gone (client disconnected).
        let _ = self.out.send(bytes).await;
    }

    async fn respond(&self, id: &Value, result: Result<Value, RpcError>) {
        self.send(wire::response(id, result)).await;
    }

    fn set_subscription(&self, handle: Option<AbortHandle>) {
        let old = std::mem::replace(
            &mut *self
                .subscription
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            handle,
        );
        if let Some(old) = old {
            old.abort();
        }
    }

    fn take_inflight(&self, key: &str) -> Option<CancellationToken> {
        self.inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
    }
}

async fn connection<B: Backend + ?Sized>(stream: UnixStream, shared: Arc<Shared<B>>) {
    let (id, flags) = shared.config.stats.register();
    let (read, write) = stream.into_split();
    let (out, out_rx) = mpsc::channel(shared.config.write_queue.max(1));
    let writer = tokio::spawn(write_loop(write, out_rx));
    let conn = Arc::new(Conn {
        shared: Arc::clone(&shared),
        id,
        flags: Arc::clone(&flags),
        out,
        inflight: Mutex::default(),
        subscription: Mutex::default(),
    });

    let mut reader = BufReader::new(read);
    let mut buf = Vec::new();
    // The caller and client root `initialize` fixed for this connection.
    let mut caller: Option<(Caller, Option<PathBuf>)> = None;
    let mut requests = JoinSet::new();
    let max = shared.config.max_message_bytes;
    loop {
        // Reap finished request tasks. (Not inside the select below: a
        // `read_frame` interrupted midway would lose a partial line.)
        while requests.try_join_next().is_some() {}
        let frame = tokio::select! {
            () = shared.shutdown.cancelled() => break,
            frame = read_frame(&mut reader, max, &mut buf) => frame,
        };
        match frame {
            Ok(Frame::Line) => {}
            Ok(Frame::TooLarge) => {
                conn.respond(&Value::Null, Err(RpcError::too_large(max)))
                    .await;
                continue;
            }
            Ok(Frame::Eof) | Err(_) => break,
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let msg: Value = match serde_json::from_slice(&buf) {
            Ok(msg) => msg,
            Err(e) => {
                let err = RpcError::new(error_codes::PARSE_ERROR, format!("parse error: {e}"));
                conn.respond(&Value::Null, Err(err)).await;
                continue;
            }
        };
        let Some(obj) = msg.as_object() else {
            let err = RpcError::new(
                error_codes::INVALID_REQUEST,
                "expected a JSON-RPC object (batches are not supported)",
            );
            conn.respond(&Value::Null, Err(err)).await;
            continue;
        };
        let id = obj.get("id").filter(|id| !id.is_null()).cloned();
        let method = obj.get("method").and_then(Value::as_str).map(str::to_owned);
        let params = obj.get("params").cloned();
        let (Some(method), Some(id)) = (method, id) else {
            // A notification, or a response (we never send requests).
            if obj.get("method").and_then(Value::as_str) == Some(methods::CANCEL_REQUEST)
                && let Ok(p) = parse_params::<CancelRequestParams>(params)
                && let Some(token) = conn.take_inflight(&p.id.to_string())
            {
                token.cancel();
            }
            continue;
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some(wire::JSONRPC_VERSION) {
            let err = RpcError::new(error_codes::INVALID_REQUEST, "jsonrpc must be \"2.0\"");
            conn.respond(&id, Err(err)).await;
            continue;
        }

        // `initialize` runs inline so the caller is fixed before the next
        // message is read.
        if method == methods::INITIALIZE {
            let result = initialize(&shared, &mut caller, &flags, params);
            conn.respond(&id, result).await;
            continue;
        }
        let Some((caller, root)) = caller.clone() else {
            let err = RpcError::new(
                error_codes::NOT_INITIALIZED,
                "the first request must be initialize",
            );
            conn.respond(&id, Err(err)).await;
            continue;
        };
        let key = id.to_string();
        let token = CancellationToken::new();
        conn.inflight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), token.clone());
        let conn = Arc::clone(&conn);
        // Counted before the task starts, so a busy check can't miss it.
        conn.flags.active.fetch_add(1, Ordering::SeqCst);
        requests.spawn(async move {
            let result = handle(&conn, caller, root, &method, params, token).await;
            conn.take_inflight(&key);
            conn.flags.active.fetch_sub(1, Ordering::SeqCst);
            match result {
                Handled::Reply(result) => conn.respond(&id, result).await,
                Handled::Shutdown(reply) => {
                    conn.respond(&id, Ok(reply)).await;
                    conn.shared.shutdown.cancel();
                }
            }
        });
    }

    // Disconnected (or shutting down): cancel in-flight invocations. Detached
    // jobs aren't tracked here, so they keep running.
    let tokens: Vec<_> = conn
        .inflight
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .drain()
        .map(|(_, t)| t)
        .collect();
    for token in tokens {
        token.cancel();
    }
    conn.set_subscription(None);
    let drain = async { while requests.join_next().await.is_some() {} };
    if tokio::time::timeout(DRAIN_TIMEOUT, drain).await.is_err() {
        requests.abort_all();
    }
    drop(conn);
    // The writer ends once every sender (conn, forwarder) is gone.
    if tokio::time::timeout(DRAIN_TIMEOUT, writer).await.is_err() {
        // Peer isn't reading; dropping the task closes the socket.
    }
    shared.config.stats.unregister(id);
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

fn initialize<B: Backend + ?Sized>(
    shared: &Shared<B>,
    caller: &mut Option<(Caller, Option<PathBuf>)>,
    flags: &ConnFlags,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    if caller.is_some() {
        return Err(RpcError::new(
            error_codes::ALREADY_INITIALIZED,
            "initialize was already called on this connection",
        ));
    }
    let params: InitializeParams = parse_params(params)?;
    if params.protocol_version != PROTOCOL_VERSION {
        return Err(RpcError::new(
            error_codes::VERSION_MISMATCH,
            format!(
                "protocol version {} is not supported (server speaks {PROTOCOL_VERSION})",
                params.protocol_version
            ),
        )
        .with_data(json!({ "supported": [PROTOCOL_VERSION] })));
    }
    let derived = params.client.caller();
    *caller = Some((derived.clone(), params.client.root.clone()));
    flags
        .reconnects
        .store(params.client.reconnects, Ordering::SeqCst);
    to_value(InitializeResult {
        protocol_version: PROTOCOL_VERSION,
        server: shared.server_info(),
        capabilities: Capabilities {
            events: true,
            detach: true,
            cancel_request: true,
            max_message_bytes: u64::try_from(shared.config.max_message_bytes).unwrap_or(u64::MAX),
        },
        caller: derived,
    })
}

enum Handled {
    Reply(Result<Value, RpcError>),
    /// Reply with this, then stop the server.
    Shutdown(Value),
}

async fn handle<B: Backend + ?Sized>(
    conn: &Arc<Conn<B>>,
    caller: Caller,
    root: Option<PathBuf>,
    method: &str,
    params: Option<Value>,
    cancel: CancellationToken,
) -> Handled {
    let backend = &conn.shared.backend;
    let result = match method {
        methods::ACTIONS_LIST => backend.specs().await.map_err(action).and_then(to_value),
        methods::ACTIONS_INVOKE => match parse_params::<InvokeParams>(params) {
            Err(e) => Err(e),
            Ok(_) if conn.shared.config.stats.draining() => Err(action(
                ActionError::transport("the daemon is shutting down to restart; retry")
                    .with_details(json!({ "daemon": wire::DAEMON_RESTARTING })),
            )),
            Ok(p) if p.detach => {
                // A fresh token: the job outlives this connection.
                let invocation = Invocation::new(p.action, p.input, caller)
                    .with_secret_env(wire_env(&conn.shared.config, p.secret_env))
                    .with_client_root(root);
                backend
                    .spawn_job(invocation)
                    .await
                    .map_err(action)
                    .and_then(|job_id| to_value(DetachedResult { job_id }))
            }
            Ok(p) => {
                let invocation = Invocation::new(p.action, p.input, caller)
                    .with_cancel(cancel)
                    .with_secret_env(wire_env(&conn.shared.config, p.secret_env))
                    .with_client_root(root);
                backend.invoke(invocation).await.map_err(action)
            }
        },
        methods::JOBS_LIST => backend.jobs().await.map_err(action).and_then(to_value),
        methods::JOBS_GET => match parse_params::<JobParams>(params) {
            Err(e) => Err(e),
            Ok(p) => backend
                .job(p.job_id)
                .await
                .map_err(action)
                .and_then(to_value),
        },
        methods::JOBS_CANCEL => match parse_params::<JobParams>(params) {
            Err(e) => Err(e),
            Ok(p) => backend
                .cancel_job(p.job_id)
                .await
                .map_err(action)
                .and_then(|cancelled| to_value(CancelJobResult { cancelled })),
        },
        methods::EVENTS_SUBSCRIBE => match parse_params::<SubscribeParams>(params) {
            Err(e) => Err(e),
            Ok(p) => match backend.subscribe().await {
                Err(e) => Err(action(e)),
                Ok(stream) => {
                    let answers = caller.acts_for_user()
                        && p.types
                            .as_ref()
                            .is_none_or(|types| types.iter().any(|t| t == "approval_requested"));
                    conn.flags.responder.store(answers, Ordering::SeqCst);
                    let filter = p.types.map(|t| t.into_iter().collect());
                    let task = tokio::spawn(forward_events(stream, filter, conn.out.clone()));
                    conn.set_subscription(Some(task.abort_handle()));
                    to_value(Empty {})
                }
            },
        },
        methods::EVENTS_UNSUBSCRIBE => {
            conn.flags.responder.store(false, Ordering::SeqCst);
            conn.set_subscription(None);
            to_value(Empty {})
        }
        methods::DAEMON_STATUS => match backend.jobs().await {
            Err(e) => Err(action(e)),
            Ok(jobs) => {
                let shared = &conn.shared;
                to_value(DaemonStatus {
                    server: shared.server_info(),
                    uptime_ms: u64::try_from(shared.started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                    clients: shared.config.stats.clients(),
                    open_workspaces: backend.open_workspaces(),
                    jobs_running: jobs.iter().filter(|j| is_running(j)).count(),
                })
            }
        },
        methods::DAEMON_SHUTDOWN => return Handled::Shutdown(json!({})),
        // Decided and acted on without yielding to other requests on this
        // connection; a client that connects in between sees the daemon go
        // away, as with `daemon.shutdown`.
        methods::DAEMON_SHUTDOWN_IF_IDLE => match conn.shared.drain_if_idle(conn.id).await {
            Err(e) => Err(e),
            Ok(busy) if busy.is_empty() => {
                return match to_value(IdleShutdown {
                    shutdown: true,
                    busy,
                }) {
                    Ok(reply) => Handled::Shutdown(reply),
                    Err(e) => Handled::Reply(Err(e)),
                };
            }
            Ok(busy) => to_value(IdleShutdown {
                shutdown: false,
                busy,
            }),
        },
        other => Err(RpcError::new(
            error_codes::METHOD_NOT_FOUND,
            format!("unknown method {other:?}"),
        )),
    };
    Handled::Reply(result)
}

async fn forward_events<E: WireEvent>(
    mut stream: EventStream<E>,
    filter: Option<HashSet<String>>,
    out: mpsc::Sender<Vec<u8>>,
) {
    while let Some(item) = stream.next().await {
        let msg = match item {
            Ok(event) => {
                let Ok(value) = serde_json::to_value(&event) else {
                    continue;
                };
                if let Some(filter) = &filter {
                    let ty = value.get("type").and_then(Value::as_str).unwrap_or("");
                    if !filter.contains(ty) {
                        continue;
                    }
                }
                wire::notification(notifications::EVENT, value)
            }
            Err(lagged) => wire::notification(
                notifications::EVENTS_LAGGED,
                serde_json::to_value(lagged).unwrap_or(Value::Null),
            ),
        };
        let Ok(bytes) = serde_json::to_vec(&msg) else {
            continue;
        };
        // Awaiting here is the backpressure: a slow client stalls this task,
        // the broadcast channel overflows for it, and the next item is a lag.
        if out.send(bytes).await.is_err() {
            return;
        }
    }
}

/// Params of a method; absent or `null` params read as `{}`.
fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, RpcError> {
    let params = match params {
        None | Some(Value::Null) => json!({}),
        Some(p) => p,
    };
    serde_json::from_value(params).map_err(|e| RpcError::invalid_params(format!("{e}")))
}

fn to_value(value: impl Serialize) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|e| {
        RpcError::new(
            error_codes::INTERNAL_ERROR,
            format!("cannot serialize result: {e}"),
        )
    })
}

fn action(error: ActionError) -> RpcError {
    RpcError::action(&error)
}

/// A client's forwarded secret variables, as the daemon keeps them: only
/// the identity's `<PREFIX>_SECRET_*`, whatever the client sent.
fn wire_env(config: &ServerConfig, env: Option<CallerSecretEnv>) -> Option<CallerSecretEnv> {
    env.map(|mut env| {
        env.retain_prefix(&config.secret_env_prefix);
        env
    })
}
