//! [`McpServer`]: the rmcp `ServerHandler` that exposes a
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
//!   that is why it is lazy. A product's stdio proxy uses this.
//!
//! # Reconnecting
//!
//! A call that fails because its daemon connection is gone or the daemon is
//! restarting ([`windlass_protocol::is_retryable`]: the call never ran) is
//! retried once on a new connection, after [`BackendProvider::lost`]. The
//! list-changed watcher's subscription ends with the connection; it isn't
//! reopened eagerly (that would restart a daemon that exited while idle),
//! but by the next request, which also sends `tools/list_changed` since the
//! new daemon may offer other tools.
//!
//! # Tool list changes
//!
//! The tool list is read from [`Backend::specs`] on every `tools/list`, so
//! it is always current. Once a client has initialized, a task watches
//! [`Backend::subscribe`] and sends `notifications/tools/list_changed` on
//! every `ActionsChanged` event that adds or removes an offered action (MCP
//! client tools coming and going), until the client disconnects.
//!
//! # Tool groups
//!
//! Only the tool groups the server was built with are offered (default: the
//! product's [`ToolCatalog::default`]; see [`crate::tools`]). Over HTTP, a `tools` query parameter on
//! the endpoint URL (`/mcp?tools=core,schema`) chooses them per client.
//!
//! # MCP client tools
//!
//! The `mcp.<server>.<tool>` actions (tools the product imports from
//! external MCP servers, see [`crate::client`]) are not offered unless
//! [`McpServer::expose_mcp_client_tools`] is set, so a client connected to
//! the product doesn't get a proxy of servers it likely runs itself.
//!
//! # Product
//!
//! Server name, version, title, instructions, tool groups, hidden actions
//! and the approval hint come from the [`McpProduct`] the server is built
//! with.
//!
//! # Events
//!
//! The server is generic over the backend's event type (the product's,
//! [`Backend::Event`]); it only looks at the kernel's events among them
//! (`actions_changed`, `job_progress`, `job_finished`), read through
//! [`kernel_event`].

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ListToolsResult, PaginatedRequestParams,
    ProgressNotificationParam, ProgressToken, ServerCapabilities, ServerConfig,
};
use rmcp::service::{NotificationContext, RequestContext};
use rmcp::{ErrorData, Peer, RoleServer, ServerHandler};
use serde_json::Value;
use windlass_core::action::{
    ActionError, ActionSpec, Caller, CancellationToken, Invocation, JobId, JobState,
};
use windlass_core::events::Event;
use windlass_protocol::wire::DAEMON_RESTARTING;
use windlass_protocol::{Backend, WireEvent, is_retryable, kernel_event};

use crate::client::is_client_tool;
use crate::product::McpProduct;
#[cfg(doc)]
use crate::tools::ToolCatalog;
use crate::tools::{GroupSet, action_id, error_result, success_result};

/// The client name used when an MCP client sent none.
pub const UNKNOWN_CLIENT: &str = "unknown";

/// How long a long-running call waits between job polls when its event
/// stream ended early.
const JOB_POLL: Duration = Duration::from_millis(200);

/// How long a call waits before retrying on a daemon that said it is
/// restarting.
const RESTART_PAUSE: Duration = Duration::from_millis(300);

/// A backend whose events are `E`, as the server holds it.
pub type DynBackend<E> = dyn Backend<Event = E>;

/// Hands out the backend that serves an MCP client.
pub trait BackendProvider<E: WireEvent>: Send + Sync + 'static {
    /// The backend for requests from the MCP client named `client`.
    fn backend(&self, client: &str) -> BoxFuture<'static, Result<Arc<DynBackend<E>>, ActionError>>;

    /// Called when a call through `client`'s backend failed with `error`,
    /// so a provider can drop a broken connection. Default: nothing.
    fn call_failed(&self, client: &str, error: &ActionError) -> BoxFuture<'static, ()> {
        let _ = (client, error);
        futures::future::ready(()).boxed()
    }

    /// `backend`, handed out for `client`, lost its connection: forget it
    /// (only if it is still the one handed out), so the next
    /// [`backend`](Self::backend) call opens a new one. Default: nothing.
    fn lost(&self, client: &str, backend: &Arc<DynBackend<E>>) -> BoxFuture<'static, ()> {
        let _ = (client, backend);
        futures::future::ready(()).boxed()
    }
}

/// One backend for every client; in-process, so the server's
/// [`Invocation::caller`] is what the policy sees.
pub struct SharedBackend<E>(pub Arc<DynBackend<E>>);

impl<E> Clone for SharedBackend<E> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<E> fmt::Debug for SharedBackend<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBackend").finish_non_exhaustive()
    }
}

impl<E: WireEvent> BackendProvider<E> for SharedBackend<E> {
    fn backend(
        &self,
        _client: &str,
    ) -> BoxFuture<'static, Result<Arc<DynBackend<E>>, ActionError>> {
        futures::future::ready(Ok(Arc::clone(&self.0))).boxed()
    }
}

/// Opens a backend for a client name.
pub type Connect<E> = Arc<
    dyn Fn(String) -> BoxFuture<'static, Result<Arc<DynBackend<E>>, ActionError>> + Send + Sync,
>;

/// One backend per client name, opened by `connect` on first use and kept.
///
/// Used for daemon connections, whose caller is fixed when they are opened.
/// A connection is dropped (and reopened on the next call) when a call
/// fails with a connection error
/// ([`is_connection_error`](windlass_protocol::is_connection_error): how
/// the protocol client reports a lost or broken connection).
pub struct PerClientBackend<E> {
    connect: Connect<E>,
    open: tokio::sync::Mutex<HashMap<String, Arc<DynBackend<E>>>>,
}

impl<E> fmt::Debug for PerClientBackend<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PerClientBackend").finish_non_exhaustive()
    }
}

impl<E> PerClientBackend<E> {
    pub fn new(connect: Connect<E>) -> Arc<Self> {
        Arc::new(Self {
            connect,
            open: tokio::sync::Mutex::default(),
        })
    }
}

impl<E: WireEvent> BackendProvider<E> for Arc<PerClientBackend<E>> {
    fn backend(&self, client: &str) -> BoxFuture<'static, Result<Arc<DynBackend<E>>, ActionError>> {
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
        let lost = windlass_protocol::is_connection_error(error);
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

    fn lost(&self, client: &str, backend: &Arc<DynBackend<E>>) -> BoxFuture<'static, ()> {
        let this = Arc::clone(self);
        let client = client.to_owned();
        let backend = Arc::clone(backend);
        async move {
            let mut open = this.open.lock().await;
            if open.get(&client).is_some_and(|b| Arc::ptr_eq(b, &backend)) {
                tracing::info!(%client, "lost the daemon connection; reconnecting on the next request");
                open.remove(&client);
            }
        }
        .boxed()
    }
}

/// The MCP server over a [`BackendProvider`] of backends whose events are
/// `E`. Cheap to clone.
pub struct McpServer<E> {
    product: Arc<McpProduct>,
    backends: Arc<dyn BackendProvider<E>>,
    /// The connection's peer, once initialized; for list-changed pushes.
    peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    /// A list-changed watcher is running (see "Reconnecting").
    watching: Arc<AtomicBool>,
    /// Offer `mcp.<server>.<tool>` actions (tools of the product's own MCP
    /// clients) as tools. Off by default; see
    /// [`expose_mcp_client_tools`](Self::expose_mcp_client_tools).
    expose_mcp_client_tools: bool,
    /// The tool groups offered: the configured ones, or the last ones a
    /// call over streamable HTTP named in its `tools` query parameter.
    groups: Arc<Mutex<GroupSet>>,
}

impl<E> Clone for McpServer<E> {
    fn clone(&self) -> Self {
        Self {
            product: Arc::clone(&self.product),
            backends: Arc::clone(&self.backends),
            peer: Arc::clone(&self.peer),
            watching: Arc::clone(&self.watching),
            expose_mcp_client_tools: self.expose_mcp_client_tools,
            groups: Arc::clone(&self.groups),
        }
    }
}

impl<E> fmt::Debug for McpServer<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServer")
            .field("product", &self.product.identity.name)
            .field("expose_mcp_client_tools", &self.expose_mcp_client_tools)
            .field("groups", &self.product.tools.format(self.groups()))
            .finish_non_exhaustive()
    }
}

/// How often the list-changed watcher checks that its client is still
/// connected.
const PEER_CHECK: Duration = Duration::from_secs(2);

impl<E> McpServer<E> {
    fn groups(&self) -> GroupSet {
        *self.groups.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<E: WireEvent> McpServer<E> {
    /// A server for `product` over `backends`.
    pub fn new(product: Arc<McpProduct>, backends: impl BackendProvider<E>) -> Self {
        let groups = product.tools.default;
        Self {
            product,
            backends: Arc::new(backends),
            peer: Arc::default(),
            watching: Arc::default(),
            expose_mcp_client_tools: false,
            groups: Arc::new(Mutex::new(groups)),
        }
    }

    /// The product this server is for.
    pub fn product(&self) -> &Arc<McpProduct> {
        &self.product
    }

    /// The tool groups to offer (default: the product's
    /// [`ToolCatalog::default`]).
    #[must_use]
    pub fn tools(self, groups: impl Into<GroupSet>) -> Self {
        *self.groups.lock().unwrap_or_else(PoisonError::into_inner) = groups.into();
        self
    }

    /// Takes the tool groups from the endpoint URL's `tools` query
    /// parameter, if this call came over streamable HTTP and has one.
    fn read_groups(&self, context: &RequestContext<RoleServer>) -> Result<(), ErrorData> {
        let Some(query) = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.uri.query())
        else {
            return Ok(());
        };
        let Some(value) = query_param(query, "tools") else {
            return Ok(());
        };
        let groups = self
            .product
            .tools
            .parse(&value)
            .map_err(|e| ErrorData::invalid_params(format!("?tools=: {e}"), None))?;
        *self.groups.lock().unwrap_or_else(PoisonError::into_inner) = groups;
        Ok(())
    }

    /// The client root this request names in the endpoint URL's `root`
    /// query parameter (percent-encoded), if it came over streamable HTTP
    /// with one: HTTP clients have no connection to declare a root on, so
    /// they name it once in their config. Like a connection's root it only
    /// names a default; the product's policy checks it as it checks any
    /// root (an agent may only use one the user approved).
    fn read_root(context: &RequestContext<RoleServer>) -> Result<Option<PathBuf>, ErrorData> {
        let Some(query) = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.uri.query())
        else {
            return Ok(None);
        };
        let Some(value) = query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key == "root").then_some(value)
        }) else {
            return Ok(None);
        };
        let root = PathBuf::from(percent_decode(value).ok_or_else(|| {
            ErrorData::invalid_params("?root=: not valid percent-encoded UTF-8", None)
        })?);
        if !root.is_absolute() {
            return Err(ErrorData::invalid_params(
                format!("?root=: {} is not an absolute path", root.display()),
                None,
            ));
        }
        Ok(Some(root))
    }

    /// A server over one in-process backend ([`SharedBackend`]).
    pub fn in_process(product: Arc<McpProduct>, backend: Arc<DynBackend<E>>) -> Self {
        Self::new(product, SharedBackend(backend))
    }

    /// Whether to offer the tools the product itself imports from external
    /// MCP servers (`mcp.<server>.<tool>`). Default `false`: an MCP client
    /// connected to the product (say Claude Code) usually has those servers
    /// configured itself, and a proxy of its own tools would only confuse
    /// it. The built-in agent always sees them; `mcp.servers` and the other
    /// management actions are offered either way.
    #[must_use]
    pub fn expose_mcp_client_tools(mut self, expose: bool) -> Self {
        self.expose_mcp_client_tools = expose;
        self
    }

    /// Whether the action `id` is offered as a tool.
    fn offers(&self, id: &str) -> bool {
        self.product.tools.offers(self.groups(), id)
            && (self.expose_mcp_client_tools || !is_client_tool(id))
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

    async fn backend(&self, client: &str) -> Result<Arc<DynBackend<E>>, ErrorData> {
        self.backends.backend(client).await.map_err(|e| {
            let title = self.product.identity.display_name;
            ErrorData::internal_error(format!("{title} is unavailable: {e}"), None)
        })
    }

    async fn exposed_specs(&self, backend: &DynBackend<E>) -> Result<Vec<ActionSpec>, ActionError> {
        let specs = backend.specs().await?;
        Ok(specs
            .into_iter()
            .filter(|s| self.offers(s.id.as_str()))
            .collect())
    }

    /// `client`'s backend and its offered specs, reconnecting once if the
    /// connection turns out to be gone.
    async fn backend_and_specs(
        &self,
        client: &str,
    ) -> Result<(Arc<DynBackend<E>>, Vec<ActionSpec>), ErrorData> {
        let backend = self.backend(client).await?;
        let backend = match self.exposed_specs(&*backend).await {
            Ok(specs) => {
                self.ensure_watch(client);
                return Ok((backend, specs));
            }
            Err(e) if is_retryable(&e) => self.reconnect(client, &backend, &e).await?,
            Err(e) => return Err(list_error(&e)),
        };
        let specs = self
            .exposed_specs(&*backend)
            .await
            .map_err(|e| list_error(&e))?;
        self.ensure_watch(client);
        Ok((backend, specs))
    }

    /// Forgets `broken` (which failed with `error`) and opens a new backend.
    async fn reconnect(
        &self,
        client: &str,
        broken: &Arc<DynBackend<E>>,
        error: &ActionError,
    ) -> Result<Arc<DynBackend<E>>, ErrorData> {
        self.backends.lost(client, broken).await;
        if error.details.as_ref().and_then(|d| d.get("daemon"))
            == Some(&Value::from(DAEMON_RESTARTING))
        {
            tokio::time::sleep(RESTART_PAUSE).await;
        }
        self.backend(client).await
    }

    /// Restarts the list-changed watcher after its connection was lost,
    /// telling the client its tools may have changed.
    fn ensure_watch(&self, client: &str) {
        let peer = self
            .peer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(peer) = peer else {
            return; // not initialized yet: `on_initialized` starts it
        };
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        tokio::spawn(self.clone().watch_actions(client.to_owned(), peer, true));
    }

    /// Until the client disconnects (or the backend's connection is lost):
    /// on every `ActionsChanged` that adds or removes an offered action,
    /// sends `notifications/tools/list_changed`. With `reconnected`, sends
    /// one right after subscribing.
    async fn watch_actions(self, client: String, peer: Peer<RoleServer>, reconnected: bool) {
        self.watch(&client, &peer, reconnected).await;
        self.watching.store(false, Ordering::SeqCst);
    }

    async fn watch(&self, client: &str, peer: &Peer<RoleServer>, reconnected: bool) {
        let Ok(backend) = self.backends.backend(client).await else {
            return;
        };
        let mut events = match backend.subscribe().await {
            Ok(events) => events,
            Err(error) => {
                tracing::debug!(%error, "cannot watch for action changes");
                if is_retryable(&error) {
                    self.backends.lost(client, &backend).await;
                }
                return;
            }
        };
        if reconnected && let Err(error) = peer.notify_tool_list_changed().await {
            tracing::debug!(%error, "cannot send tools/list_changed; client gone");
            return;
        }
        let mut check = tokio::time::interval(PEER_CHECK);
        loop {
            let changed = tokio::select! {
                item = events.next() => match item {
                    Some(Ok(event)) => match kernel_event(&event) {
                        Some(Event::ActionsChanged { added, removed }) => {
                            added.iter().chain(&removed).any(|id| self.offers(id))
                        }
                        _ => false,
                    },
                    // Missed events: maybe a change among them.
                    Some(Err(_lagged)) => true,
                    // The connection is gone (a daemon restart): the next
                    // request reconnects and restarts this watcher.
                    None => {
                        self.backends.lost(client, &backend).await;
                        return;
                    }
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

/// The value of `name` in a URL query string (`a=1&tools=core,schema`),
/// percent-decoded for `,` (`%2C`).
fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| value.replace("%2C", ",").replace("%2c", ","))
    })
}

/// `value` with `%XX` escapes (and `+` as a space) decoded; `None` when an
/// escape is broken or the result isn't UTF-8.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes.get(i + 1..i + 3)?;
                let hex = std::str::from_utf8(hex).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// The MCP client's name for this request.
fn client_name(context: &RequestContext<RoleServer>) -> String {
    context
        .client_info()
        .map(|info| info.name)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| UNKNOWN_CLIENT.to_owned())
}

impl<E: WireEvent> ServerHandler for McpServer<E> {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(self.product.implementation())
        .with_instructions(self.product.instructions.as_ref())
    }

    async fn on_initialized(&self, context: NotificationContext<RoleServer>) {
        let peer = context.peer;
        *self.peer.lock().unwrap_or_else(PoisonError::into_inner) = Some(peer.clone());
        let client = peer
            .peer_info()
            .map(|info| info.client_info.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| UNKNOWN_CLIENT.to_owned());
        self.watching.store(true, Ordering::SeqCst);
        tokio::spawn(self.clone().watch_actions(client, peer, false));
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        self.read_groups(&context)?;
        let (_, specs) = self.backend_and_specs(&client_name(&context)).await?;
        Ok(ListToolsResult::with_all_items(
            specs
                .iter()
                .map(|s| self.product.tools.tool_for(s))
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        self.read_groups(&context)?;
        let client = client_name(&context);
        let (backend, specs) = self.backend_and_specs(&client).await?;
        let id = action_id(&request.name);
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
        )
        .with_client_root(Self::read_root(&context)?);
        tracing::debug!(tool = %request.name, %client, "MCP tool call");

        let progress = context.meta.get_progress_token();
        let long_running = spec.long_running;
        let run = |backend: Arc<DynBackend<E>>, invocation: Invocation| {
            let progress = progress.clone();
            let context = &context;
            async move {
                match progress {
                    Some(token) if long_running => {
                        run_as_job(&*backend, invocation, token, context).await
                    }
                    _ => run_inline(&*backend, invocation, context).await,
                }
            }
        };
        let mut outcome = run(Arc::clone(&backend), invocation.clone()).await;
        // The call never ran (connection gone, daemon restarting): once more
        // on a new connection.
        if let Err(error) = &outcome
            && is_retryable(error)
        {
            let backend = self.reconnect(&client, &backend, error).await?;
            self.ensure_watch(&client);
            outcome = run(backend, invocation).await;
        }
        Ok(match outcome {
            Ok(output) => success_result(output),
            Err(error) => {
                self.backends.call_failed(&client, &error).await;
                error_result(&error, &self.product.approval_hint)
            }
        }
        .into())
    }
}

fn list_error(error: &ActionError) -> ErrorData {
    ErrorData::internal_error(format!("cannot list actions: {error}"), None)
}

/// Invokes and waits. An MCP cancellation (`notifications/cancelled`, which
/// rmcp turns into `context.ct`) cancels the invocation's token, and the
/// call then ends with the action's `cancelled` error.
async fn run_inline<E: WireEvent>(
    backend: &DynBackend<E>,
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
async fn run_as_job<E: WireEvent>(
    backend: &DynBackend<E>,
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
            item = events.next(), if stream_open => match item.map(|i| i.map(|e| kernel_event(&e))) {
                Some(Ok(Some(Event::JobProgress { job_id: id, message, fraction }))) if id == job_id => {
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
                Some(Ok(Some(Event::JobFinished { job_id: id, .. }))) if id == job_id => break,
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

async fn job_finished<E: WireEvent>(
    backend: &DynBackend<E>,
    job_id: &JobId,
) -> Result<bool, ActionError> {
    Ok(backend
        .job(job_id.clone())
        .await?
        .is_none_or(|job| job.state.is_finished()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_query_values() {
        assert_eq!(
            percent_decode("%2Fhome%2Fme%2Fmy%20notes").as_deref(),
            Some("/home/me/my notes")
        );
        assert_eq!(percent_decode("/a+b").as_deref(), Some("/a b"));
        assert_eq!(percent_decode("%2"), None);
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%ff"), None);
    }
}
