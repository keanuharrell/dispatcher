//! [`DispatcherMcpServer`]: the rmcp `ServerHandler` that exposes a
//! [`Backend`]'s actions as MCP tools.
//!
//! One server value serves one MCP connection (stdio) or session (HTTP).
//! Every call runs as `Caller::Mcp { client }`, where `client` is the
//! `clientInfo.name` the MCP client sent in `initialize` (or, from protocol
//! `2026-07-28` on, in the request's `_meta`).
//!
//! # Where the backend comes from
//!
//! A [`BackendProvider`] hands out the backend for a client name:
//! - [`SharedBackend`]: one in-process backend (the daemon's `Host`, or an
//!   embedded one). The server sets [`Invocation::caller`] itself.
//! - [`PerClientBackend`]: one daemon connection per MCP client name,
//!   opened lazily on the first request that needs it. The daemon fixes a
//!   connection's caller from the protocol `initialize`, so the connection
//!   must be opened *after* the MCP `initialize` told us the client's name;
//!   that is why it is lazy. `dispatch mcp` uses this.
//!
//! # Tool list changes
//!
//! The tool list is read from [`Backend::specs`] on every `tools/list`, so
//! it is always current. Once a client has initialized, a task watches
//! [`Backend::subscribe`] and sends `notifications/tools/list_changed` on
//! every `ActionsChanged` event that adds or removes an offered action (MCP
//! client tools coming and going), until the client disconnects.
//!
//! # MCP client tools
//!
//! The `mcp.<server>.<tool>` actions (tools Dispatcher imports from external
//! MCP servers, see [`crate::client`]) are not offered unless
//! [`DispatcherMcpServer::expose_mcp_client_tools`] is set, so a client
//! connected to Dispatcher doesn't get a proxy of servers it likely runs
//! itself. Neither are the inspector actions that reach those servers
//! (`mcp.call`, `mcp.read_resource`, `mcp.get_prompt`): hidden from
//! `tools/list` and refused on `tools/call` like any tool not offered.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use dispatcher_core::action::{
    ActionError, ActionSpec, Caller, CancellationToken, ErrorCode, Invocation, JobState,
};
use dispatcher_core::events::Event;
use dispatcher_protocol::Backend;
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, Implementation, ListToolsResult,
    PaginatedRequestParams, ProgressNotificationParam, ProgressToken, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler};
use serde_json::Value;

use crate::client::reaches_client_tools;
use crate::tools::{action_id, error_result, is_exposed, success_result, tool_for};

/// The client name used when an MCP client sent none.
pub const UNKNOWN_CLIENT: &str = "unknown";

/// How long a long-running call waits between job polls when its event
/// stream ended early.
const JOB_POLL: Duration = Duration::from_millis(200);

/// Hands out the backend that serves an MCP client.
pub trait BackendProvider: Send + Sync + 'static {
    /// The backend for requests from the MCP client named `client`.
    fn backend(&self, client: &str) -> BoxFuture<'static, Result<Arc<dyn Backend>, ActionError>>;

    /// Called when a call through `client`'s backend failed with `error`,
    /// so a provider can drop a broken connection. Default: nothing.
    fn call_failed(&self, client: &str, error: &ActionError) -> BoxFuture<'static, ()> {
        let _ = (client, error);
        futures::future::ready(()).boxed()
    }
}

/// One backend for every client; in-process, so the server's
/// [`Invocation::caller`] is what the policy sees.
#[derive(Clone)]
pub struct SharedBackend(pub Arc<dyn Backend>);

impl fmt::Debug for SharedBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBackend").finish_non_exhaustive()
    }
}

impl BackendProvider for SharedBackend {
    fn backend(&self, _client: &str) -> BoxFuture<'static, Result<Arc<dyn Backend>, ActionError>> {
        futures::future::ready(Ok(Arc::clone(&self.0))).boxed()
    }
}

/// Opens a backend for a client name.
pub type Connect =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<Arc<dyn Backend>, ActionError>> + Send + Sync>;

/// One backend per client name, opened by `connect` on first use and kept.
///
/// Used for daemon connections, whose caller is fixed when they are opened.
/// A connection is dropped (and reopened on the next call) when a call
/// fails with a `transport` error whose message starts with `daemon:`,
/// which is how the protocol client reports a lost connection
/// (`ClientError::into_action_error`).
pub struct PerClientBackend {
    connect: Connect,
    open: tokio::sync::Mutex<HashMap<String, Arc<dyn Backend>>>,
}

impl fmt::Debug for PerClientBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PerClientBackend").finish_non_exhaustive()
    }
}

impl PerClientBackend {
    pub fn new(connect: Connect) -> Arc<Self> {
        Arc::new(Self {
            connect,
            open: tokio::sync::Mutex::default(),
        })
    }
}

impl BackendProvider for Arc<PerClientBackend> {
    fn backend(&self, client: &str) -> BoxFuture<'static, Result<Arc<dyn Backend>, ActionError>> {
        let this = Arc::clone(self);
        let client = client.to_owned();
        async move {
            // Held across the connect so concurrent first calls open one
            // connection (and spawn at most one daemon).
            let mut open = this.open.lock().await;
            if let Some(backend) = open.get(&client) {
                return Ok(Arc::clone(backend));
            }
            let backend = (this.connect)(client.clone()).await?;
            open.insert(client, Arc::clone(&backend));
            Ok(backend)
        }
        .boxed()
    }

    fn call_failed(&self, client: &str, error: &ActionError) -> BoxFuture<'static, ()> {
        let lost = error.code == ErrorCode::Transport && error.message.starts_with("daemon:");
        let this = Arc::clone(self);
        let client = client.to_owned();
        async move {
            if lost {
                tracing::info!(%client, "lost the daemon connection; reconnecting on the next call");
                this.open.lock().await.remove(&client);
            }
        }
        .boxed()
    }
}

/// The MCP server over a [`BackendProvider`]. Cheap to clone.
#[derive(Clone)]
pub struct DispatcherMcpServer {
    backends: Arc<dyn BackendProvider>,
    /// The connection's peer, once initialized; for list-changed pushes.
    peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    /// Offer `mcp.<server>.<tool>` actions (tools of Dispatcher's own MCP
    /// clients) as tools. Off by default; see
    /// [`expose_mcp_client_tools`](Self::expose_mcp_client_tools).
    expose_mcp_client_tools: bool,
}

impl fmt::Debug for DispatcherMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DispatcherMcpServer")
            .field("expose_mcp_client_tools", &self.expose_mcp_client_tools)
            .finish_non_exhaustive()
    }
}

/// How often the list-changed watcher checks that its client is still
/// connected.
const PEER_CHECK: Duration = Duration::from_secs(2);

impl DispatcherMcpServer {
    pub fn new(backends: impl BackendProvider) -> Self {
        Self {
            backends: Arc::new(backends),
            peer: Arc::default(),
            expose_mcp_client_tools: false,
        }
    }

    /// A server over one in-process backend ([`SharedBackend`]).
    pub fn in_process(backend: Arc<dyn Backend>) -> Self {
        Self::new(SharedBackend(backend))
    }

    /// Whether to offer the tools Dispatcher itself imports from external
    /// MCP servers (`mcp.<server>.<tool>`). Default `false`: an MCP client
    /// connected to Dispatcher (say Claude Code) usually has those servers
    /// configured itself, and a proxy of its own tools would only confuse
    /// it. The same goes for the inspector actions that reach those servers
    /// (`mcp.call`, `mcp.read_resource`, `mcp.get_prompt`). The built-in
    /// agent always sees them; `mcp.servers`, `mcp.server_tools`,
    /// `mcp.inspect` and `mcp.reload` are offered either way.
    #[must_use]
    pub fn expose_mcp_client_tools(mut self, expose: bool) -> Self {
        self.expose_mcp_client_tools = expose;
        self
    }

    /// Whether the action `id` is offered as a tool.
    fn offers(&self, id: &str) -> bool {
        is_exposed(id) && (self.expose_mcp_client_tools || !reaches_client_tools(id))
    }

    /// Sends `notifications/tools/list_changed` to the client, if it has
    /// initialized. Called on every `ActionsChanged` event that touches an
    /// offered action (see `on_initialized`).
    pub async fn notify_tool_list_changed(&self) {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(peer) = peer
            && let Err(error) = peer.notify_tool_list_changed().await
        {
            tracing::debug!(%error, "cannot send tools/list_changed");
        }
    }

    async fn backend(&self, client: &str) -> Result<Arc<dyn Backend>, ErrorData> {
        self.backends
            .backend(client)
            .await
            .map_err(|e| ErrorData::internal_error(format!("Dispatcher is unavailable: {e}"), None))
    }

    async fn exposed_specs(&self, backend: &dyn Backend) -> Result<Vec<ActionSpec>, ErrorData> {
        let specs = backend
            .specs()
            .await
            .map_err(|e| ErrorData::internal_error(format!("cannot list actions: {e}"), None))?;
        Ok(specs
            .into_iter()
            .filter(|s| self.offers(s.id.as_str()))
            .collect())
    }

    /// Until the client disconnects: on every `ActionsChanged` that adds or
    /// removes an offered action, sends `notifications/tools/list_changed`.
    async fn watch_actions(self, client: String, peer: Peer<RoleServer>) {
        let Ok(backend) = self.backends.backend(&client).await else {
            return;
        };
        let mut events = match backend.subscribe().await {
            Ok(events) => events,
            Err(error) => {
                tracing::debug!(%error, "cannot watch for action changes");
                return;
            }
        };
        let mut check = tokio::time::interval(PEER_CHECK);
        loop {
            let changed = tokio::select! {
                item = events.next() => match item {
                    Some(Ok(Event::ActionsChanged { added, removed })) => {
                        added.iter().chain(&removed).any(|id| self.offers(id))
                    }
                    // Missed events: maybe a change among them.
                    Some(Err(_lagged)) => true,
                    Some(Ok(_)) => false,
                    None => return,
                },
                _ = check.tick() => {
                    if peer.is_transport_closed() {
                        return;
                    }
                    false
                }
            };
            if changed && let Err(error) = peer.notify_tool_list_changed().await {
                tracing::debug!(%error, "cannot send tools/list_changed; client gone");
                return;
            }
        }
    }
}

/// The MCP client's name for this request.
fn client_name(context: &RequestContext<RoleServer>) -> String {
    context
        .client_info()
        .map(|info| info.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| UNKNOWN_CLIENT.to_owned())
}

impl ServerHandler for DispatcherMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(
            Implementation::new("dispatcher", env!("CARGO_PKG_VERSION")).with_title("Dispatcher"),
        )
        .with_instructions(
            "Dispatcher is a local HTTP workbench. Open a workspace with workspace.open \
             (a directory containing dispatcher.toml), browse requests with request.get, \
             send them with request.send and read responses with response.get. Writes and \
             network sends wait for the user's approval in Dispatcher; a denied or \
             unanswered approval comes back as a tool error.",
        )
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let peer = context.peer;
        *self.peer.lock().unwrap_or_else(PoisonError::into_inner) = Some(peer.clone());
        let client = peer
            .peer_info()
            .map(|info| info.client_info.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| UNKNOWN_CLIENT.to_owned());
        tokio::spawn(self.clone().watch_actions(client, peer));
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let backend = self.backend(&client_name(&context)).await?;
        let specs = self.exposed_specs(&*backend).await?;
        Ok(ListToolsResult::with_all_items(
            specs.iter().map(tool_for).collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let client = client_name(&context);
        let backend = self.backend(&client).await?;
        let id = action_id(&request.name);
        let specs = self.exposed_specs(&*backend).await?;
        let Some(spec) = specs.iter().find(|s| s.id.as_str() == id) else {
            return Err(ErrorData::invalid_params(
                format!("unknown tool: {}", request.name),
                None,
            ));
        };
        let input = Value::Object(request.arguments.unwrap_or_default());
        let invocation = Invocation::new(
            id,
            input,
            Caller::Mcp {
                client: client.clone(),
            },
        );
        tracing::debug!(tool = %request.name, %client, "MCP tool call");

        let progress = context.meta.get_progress_token();
        let outcome = match progress {
            Some(token) if spec.long_running => {
                run_as_job(&*backend, invocation, token, &context).await
            }
            _ => run_inline(&*backend, invocation, &context).await,
        };
        Ok(match outcome {
            Ok(output) => success_result(output),
            Err(error) => {
                self.backends.call_failed(&client, &error).await;
                error_result(&error)
            }
        }
        .into())
    }
}

/// Invokes and waits. An MCP cancellation (`notifications/cancelled`, which
/// rmcp turns into `context.ct`) cancels the invocation's token, and the
/// call then ends with the action's `cancelled` error.
async fn run_inline(
    backend: &dyn Backend,
    invocation: Invocation,
    context: &RequestContext<RoleServer>,
) -> Result<Value, ActionError> {
    let cancel = CancellationToken::new();
    let invoke = backend.invoke(invocation.with_cancel(cancel.clone()));
    tokio::pin!(invoke);
    tokio::select! {
        result = &mut invoke => result,
        () = context.ct.cancelled() => {
            cancel.cancel();
            invoke.await
        }
    }
}

/// Runs a long-running action as a job so its progress can be forwarded as
/// `notifications/progress` with the client's token. Cancellation cancels
/// the job.
async fn run_as_job(
    backend: &dyn Backend,
    invocation: Invocation,
    token: ProgressToken,
    context: &RequestContext<RoleServer>,
) -> Result<Value, ActionError> {
    // Subscribe before spawning so no event of the job is missed.
    let mut events = backend.subscribe().await?;
    let job_id = backend.spawn_job(invocation).await?;
    let mut updates = 0.0_f64;
    let mut cancelled = false;
    let mut stream_open = true;
    loop {
        tokio::select! {
            () = context.ct.cancelled(), if !cancelled => {
                cancelled = true;
                backend.cancel_job(job_id.clone()).await?;
            }
            item = events.next(), if stream_open => match item {
                Some(Ok(Event::JobProgress { job_id: id, message, fraction })) if id == job_id => {
                    updates += 1.0;
                    let mut param = match fraction {
                        Some(f) => {
                            let mut p = ProgressNotificationParam::new(token.clone(), f64::from(f) * 100.0);
                            p.total = Some(100.0);
                            p
                        }
                        None => ProgressNotificationParam::new(token.clone(), updates),
                    };
                    param.message = message;
                    if let Err(error) = context.peer.notify_progress(param).await {
                        tracing::debug!(%error, "cannot send progress");
                    }
                }
                Some(Ok(Event::JobFinished { job_id: id, .. })) if id == job_id => break,
                // Lagged: we may have missed the end; check.
                Some(Err(_)) => {
                    if job_finished(backend, &job_id).await? {
                        break;
                    }
                }
                Some(Ok(_)) => {}
                None => stream_open = false,
            },
            () = tokio::time::sleep(JOB_POLL), if !stream_open => {
                if job_finished(backend, &job_id).await? {
                    break;
                }
            }
        }
    }
    let job = backend
        .job(job_id.clone())
        .await?
        .ok_or_else(|| ActionError::internal(format!("job {job_id} disappeared")))?;
    match job.state {
        JobState::Succeeded(output) => Ok(output),
        JobState::Failed(error) => Err(error),
        JobState::Cancelled => Err(ActionError::cancelled(format!(
            "{} was cancelled",
            job.action
        ))),
        JobState::Queued | JobState::Running => Err(ActionError::internal(format!(
            "job {job_id} reported finished but is still running"
        ))),
    }
}

async fn job_finished(
    backend: &dyn Backend,
    job_id: &dispatcher_core::action::JobId,
) -> Result<bool, ActionError> {
    Ok(backend
        .job(job_id.clone())
        .await?
        .is_none_or(|job| job.state.is_finished()))
}
