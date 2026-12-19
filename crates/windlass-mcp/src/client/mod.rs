//! The product as an MCP **client** (ARCHITECTURE.md §8b): the tools of the
//! external MCP servers listed in `mcp.toml` become runtime actions
//! `mcp.<server>.<tool>`, so the built-in agent, the palette and MCP clients
//! can call them like any other action.
//!
//! - [`config`]: the `mcp.toml` format, `{{secret:NAME}}` references and
//!   `add_server` (for a CLI's `mcp add`).
//! - [`names`]: tool and server names → action id segments, and back.
//! - [`tool`]: a tool's spec and the handler that calls it.
//! - [`McpClients`]: the registry service that connects to the servers and
//!   keeps their tools registered, plus the `mcp.servers`, `mcp.reload` and
//!   `mcp.server_tools` actions.
//!
//! # Lifecycle
//!
//! [`register`] installs the service and the actions; [`bind`] (after the
//! registry is built) reads the config and starts one task per enabled
//! server on the given runtime. Nothing waits for a server: a slow or broken
//! one is logged and shown as `failed` in `mcp.servers`.
//!
//! Each server task connects (stdio: spawns the command in its own process
//! group with kill-on-drop; http: rmcp's streamable HTTP client), lists the
//! tools and registers them with `Registry::replace_runtime`. On the server's
//! `notifications/tools/list_changed` it lists them again. When the process
//! exits or the connection fails, the tools are removed and the task
//! reconnects with exponential backoff (1 s doubling to 60 s by default).
//!
//! On shutdown ([`McpClients::shutdown`], or when the service is dropped with
//! the registry) every task is stopped and each stdio server's process group
//! is killed, so no child outlives the host. If the host process itself is
//! killed, the children see their stdin close, which ends a well-behaved
//! stdio server.

mod actions;
pub mod config;
pub mod names;
pub mod tool;

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::pin::pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{StreamableHttpClientTransport, TokioChildProcess};
use rmcp::{ClientHandler, Peer, RoleClient, ServiceExt};
use schemars::JsonSchema;
use serde::Serialize;
use tokio::io::AsyncBufReadExt;
use tokio::runtime::Handle;
use tokio::sync::Notify;
use windlass_core::Product;
use windlass_core::action::{
    ActionSpec, CancellationToken, ErasedHandler, Registry, RegistryBuilder, RegistryError,
    SideEffect,
};
use windlass_core::secrets::SecretStore;
use windlass_protocol::AppIdentity;

use crate::product::{self, McpProduct};

pub use actions::{
    McpReloadAction, McpReloadInput, McpServerToolsAction, McpServerToolsInput,
    McpServerToolsOutput, McpServersAction, McpServersInput, McpServersOutput,
};
pub use config::{
    ConfigError, McpConfig, ResolvedServer, ServerConfig, ServerKind, add_server, secret_key,
};
pub use names::{ToolNames, is_client_tool, sanitize_segment};

/// How long the last stderr lines of a stdio server are kept, for errors.
const STDERR_TAIL: usize = 5;

/// A connection that lasted this long resets the backoff.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// Settings for [`McpClients`].
#[derive(Debug, Clone)]
pub struct McpClientOptions {
    /// The config file; `None` (no config dir) means no servers.
    pub config_path: Option<std::path::PathBuf>,
    /// The product: the `clientInfo` sent to every server
    /// ([`product::implementation`]), and where secrets and errors point.
    pub client_info: AppIdentity,
    /// Limit for spawning or connecting plus `initialize`, and for each
    /// `tools/list`.
    pub connect_timeout: Duration,
    /// First reconnect delay; doubles after each failure.
    pub backoff_initial: Duration,
    /// Longest reconnect delay.
    pub backoff_max: Duration,
    /// How long [`McpClients::shutdown`] waits for servers to close
    /// gracefully before killing them.
    pub shutdown_timeout: Duration,
}

impl McpClientOptions {
    /// The defaults for `product`: its identity, and its config file
    /// ([`product::config_path`]).
    pub fn new(product: &McpProduct) -> Self {
        Self {
            config_path: product.config_path(),
            client_info: product.identity,
            connect_timeout: Duration::from_secs(30),
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            shutdown_timeout: Duration::from_secs(3),
        }
    }

    /// The defaults for `product` with another config file.
    pub fn with_config(product: &McpProduct, path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            config_path: Some(path.into()),
            ..Self::new(product)
        }
    }
}

/// A server's connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// `enabled = false` in the config.
    Disabled,
    Connecting,
    Ready,
    /// The last attempt failed (see `error`); a retry is scheduled unless
    /// the config entry itself is invalid.
    Failed,
}

/// One server, as `mcp.servers` reports it.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, JsonSchema)]
pub struct ServerStatus {
    /// The name in `mcp.toml`.
    pub name: String,
    /// `mcp.<server>.`, the prefix of its actions.
    pub action_prefix: String,
    /// `stdio` or `http`; absent if the entry is invalid.
    pub kind: Option<ServerKind>,
    pub status: ServerState,
    /// Why the last attempt failed.
    pub error: Option<String>,
    /// Registered tools.
    pub tool_count: usize,
    /// The stdio server's process id (also its process group id).
    pub pid: Option<u32>,
    /// Failed attempts since the last successful connection.
    pub attempts: u32,
    /// `<name> <version>` from the server's `initialize` result.
    pub server_info: Option<String>,
}

/// One registered tool.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize, JsonSchema)]
pub struct ToolInfo {
    /// The action id, `mcp.<server>.<tool>`.
    pub action: String,
    /// The tool's name on the server.
    pub tool: String,
    pub title: String,
    pub description: String,
    /// `read`, `write` or `external` (the default; see
    /// `side_effect_override`).
    pub side_effect: String,
}

/// What a server task shares with [`McpClients`].
#[derive(Debug)]
struct Live {
    status: ServerState,
    error: Option<String>,
    tools: Vec<ToolInfo>,
    pid: Option<u32>,
    attempts: u32,
    server_info: Option<String>,
    stderr: VecDeque<String>,
}

impl Live {
    fn new(status: ServerState, error: Option<String>) -> Self {
        Self {
            status,
            error,
            tools: Vec::new(),
            pid: None,
            attempts: 0,
            server_info: None,
            stderr: VecDeque::new(),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Slot {
    name: String,
    segment: String,
    kind: Option<ServerKind>,
    live: Arc<Mutex<Live>>,
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Slot {
    fn status(&self) -> ServerStatus {
        let live = lock(&self.live);
        ServerStatus {
            name: self.name.clone(),
            action_prefix: names::action_prefix(&self.segment),
            kind: self.kind,
            status: live.status,
            error: live.error.clone(),
            tool_count: live.tools.len(),
            pid: live.pid,
            attempts: live.attempts,
            server_info: live.server_info.clone(),
        }
    }
}

/// What the MCP client needs of the registry, whatever its product.
trait RuntimeActions: Send + Sync {
    fn replace_runtime(
        &self,
        prefix: &str,
        actions: Vec<(ActionSpec, Arc<dyn ErasedHandler>)>,
    ) -> Result<(), RegistryError>;
}

impl<P: Product> RuntimeActions for Registry<P> {
    fn replace_runtime(
        &self,
        prefix: &str,
        actions: Vec<(ActionSpec, Arc<dyn ErasedHandler>)>,
    ) -> Result<(), RegistryError> {
        Registry::replace_runtime(self, prefix, actions)
    }
}

struct Bound {
    registry: Weak<dyn RuntimeActions>,
    handle: Handle,
    secrets: Option<Arc<dyn SecretStore>>,
}

/// The MCP client service: connects to the configured servers and keeps
/// their tools registered as runtime actions. Installed by [`register`].
pub struct McpClients {
    options: McpClientOptions,
    bound: OnceLock<Bound>,
    slots: Mutex<Vec<Slot>>,
    /// Set by `shutdown` and `Drop`; `reload` then does nothing.
    closed: std::sync::atomic::AtomicBool,
    /// Serializes reloads.
    reloading: tokio::sync::Mutex<()>,
}

impl fmt::Debug for McpClients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpClients")
            .field("options", &self.options)
            .field("servers", &self.statuses())
            .finish_non_exhaustive()
    }
}

/// Registers the `mcp.servers`, `mcp.reload` and `mcp.server_tools`
/// actions and installs the [`McpClients`] service. Call [`bind`] after
/// building the registry.
pub fn register<P: Product>(
    builder: &mut RegistryBuilder<P>,
    options: McpClientOptions,
) -> Result<(), RegistryError> {
    // The output's `config_path` names the product's config directory.
    let config_doc = format!(
        "The config file, `<config dir>/{}/{}` by default.",
        options.client_info.config_dir,
        product::CONFIG_FILE
    );
    let name_config_dir = |spec: &mut ActionSpec| {
        if let Some(doc) = spec
            .output_schema
            .pointer_mut("/properties/config_path/description")
        {
            *doc = config_doc.as_str().into();
        }
    };
    builder.insert_service(McpClients::new(options));
    builder.register_adjusted(McpServersAction, name_config_dir)?;
    builder.register_adjusted(McpReloadAction, name_config_dir)?;
    builder.register(McpServerToolsAction)?;
    Ok(())
}

/// Starts connecting to the configured servers in the background, on
/// `handle`. Returns at once; does nothing if [`register`] wasn't called.
pub fn bind<P: Product>(registry: &Arc<Registry<P>>, handle: Handle) {
    if let Some(clients) = registry.services().get::<McpClients>() {
        clients.bind(registry, handle);
    }
}

/// [`McpClients::shutdown`] on the registry's service, if any. Must be awaited
/// on a tokio runtime (it uses tokio timers).
pub async fn shutdown<P: Product>(registry: &Registry<P>) {
    if let Some(clients) = registry.services().get::<McpClients>() {
        clients.shutdown().await;
    }
}

impl McpClients {
    pub fn new(options: McpClientOptions) -> Self {
        Self {
            options,
            bound: OnceLock::new(),
            slots: Mutex::new(Vec::new()),
            closed: std::sync::atomic::AtomicBool::new(false),
            reloading: tokio::sync::Mutex::new(()),
        }
    }

    pub fn options(&self) -> &McpClientOptions {
        &self.options
    }

    /// Binds to the registry and starts the servers. Only the first call
    /// counts.
    pub fn bind<P: Product>(&self, registry: &Arc<Registry<P>>, handle: Handle) {
        let runtime: Arc<dyn RuntimeActions> = Arc::clone(registry) as Arc<dyn RuntimeActions>;
        let bound = Bound {
            registry: Arc::downgrade(&runtime),
            handle,
            secrets: registry
                .services()
                .get::<Arc<dyn SecretStore>>()
                .map(|s| Arc::clone(&*s)),
        };
        if self.bound.set(bound).is_ok() {
            self.start();
        }
    }

    /// Every configured server, in config order (by name).
    pub fn statuses(&self) -> Vec<ServerStatus> {
        lock(&self.slots).iter().map(Slot::status).collect()
    }

    /// The tools of the server named `server` (its `mcp.toml` name or its
    /// action segment); `None` if there is no such server.
    pub fn tools(&self, server: &str) -> Option<(String, Vec<ToolInfo>)> {
        let slots = lock(&self.slots);
        let slot = slots
            .iter()
            .find(|s| s.name == server)
            .or_else(|| slots.iter().find(|s| s.segment == server))?;
        let tools = lock(&slot.live).tools.clone();
        Some((slot.name.clone(), tools))
    }

    /// Waits until no server is `connecting`, or `timeout`.
    pub async fn wait_settled(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline
            && self
                .statuses()
                .iter()
                .any(|s| s.status == ServerState::Connecting)
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Stops every server, re-reads the config and starts them again.
    pub async fn reload(&self) {
        let _guard = self.reloading.lock().await;
        self.stop_all(self.options.shutdown_timeout).await;
        if !self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            self.start();
        }
    }

    /// Stops every server: asks each connection to close (stdio: stdin is
    /// closed, then SIGTERM, then SIGKILL), waits up to the shutdown
    /// timeout, then kills what is left. Later reloads do nothing. Await it
    /// on a tokio runtime.
    pub async fn shutdown(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        let _guard = self.reloading.lock().await;
        self.stop_all(self.options.shutdown_timeout).await;
    }

    async fn stop_all(&self, timeout: Duration) {
        let slots = std::mem::take(&mut *lock(&self.slots));
        let mut tasks = Vec::new();
        for mut slot in slots {
            slot.stop.cancel();
            if let Some(task) = slot.task.take() {
                tasks.push((slot, task));
            }
        }
        let wait = futures::future::join_all(tasks.iter_mut().map(|(_, task)| task));
        if tokio::time::timeout(timeout, wait).await.is_err() {
            tracing::warn!("MCP servers did not close in time; killing them");
        }
        for (slot, task) in &tasks {
            task.abort();
            kill_group(&slot.name, &slot.live);
        }
    }

    /// Reads the config and spawns one task per enabled server.
    fn start(&self) {
        let Some(bound) = self.bound.get() else {
            return;
        };
        let config = match &self.options.config_path {
            Some(path) => match McpConfig::load(path) {
                Ok(config) => {
                    if !config.servers.is_empty() {
                        tracing::info!(path = %path.display(), servers = config.servers.len(), "MCP client config loaded");
                    }
                    config
                }
                Err(e) => {
                    tracing::warn!(error = %e, "ignoring the MCP client config");
                    McpConfig::default()
                }
            },
            None => McpConfig::default(),
        };
        let mut slots = lock(&self.slots);
        let mut taken: BTreeMap<String, String> = BTreeMap::new();
        for (name, entry) in config.servers {
            let segment = sanitize_segment(&name);
            let stop = CancellationToken::new();
            let (kind, live, task) = match entry {
                Err(error) => {
                    tracing::warn!(server = %name, %error, "invalid MCP server entry");
                    (
                        None,
                        Live::new(
                            ServerState::Failed,
                            Some(format!("invalid config: {error}")),
                        ),
                        None,
                    )
                }
                Ok(server) => {
                    let kind = Some(server.kind());
                    if let Some(other) = taken.get(&segment) {
                        let error = format!(
                            "its action prefix mcp.{segment}. is already used by server `{other}`; rename one"
                        );
                        tracing::warn!(server = %name, %error, "MCP server skipped");
                        (kind, Live::new(ServerState::Failed, Some(error)), None)
                    } else if !server.enabled {
                        (kind, Live::new(ServerState::Disabled, None), None)
                    } else {
                        let live = Arc::new(Mutex::new(Live::new(ServerState::Connecting, None)));
                        let task = ServerTask {
                            name: name.clone(),
                            segment: segment.clone(),
                            config: server,
                            live: Arc::clone(&live),
                            stop: stop.clone(),
                            registry: bound.registry.clone(),
                            secrets: bound.secrets.clone(),
                            options: self.options.clone(),
                        };
                        let handle = bound.handle.spawn(task.run());
                        taken.insert(segment.clone(), name.clone());
                        slots.push(Slot {
                            name,
                            segment,
                            kind,
                            live,
                            stop,
                            task: Some(handle),
                        });
                        continue;
                    }
                }
            };
            slots.push(Slot {
                name,
                segment,
                kind,
                live: Arc::new(Mutex::new(live)),
                stop,
                task,
            });
        }
    }
}

impl Drop for McpClients {
    /// The registry (and so this service) is gone: stop every task and kill
    /// every stdio server's process group now, without waiting.
    fn drop(&mut self) {
        let slots = std::mem::take(&mut *lock(&self.slots));
        for mut slot in slots {
            slot.stop.cancel();
            if let Some(task) = slot.task.take() {
                task.abort();
            }
            kill_group(&slot.name, &slot.live);
        }
    }
}

/// SIGKILLs the server's process group (its pid; it is the group leader).
fn kill_group(name: &str, live: &Mutex<Live>) {
    let Some(pid) = lock(live).pid.take() else {
        return;
    };
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, killpg};
        use nix::unistd::Pid;
        let Ok(raw) = i32::try_from(pid) else {
            return;
        };
        match killpg(Pid::from_raw(raw), Signal::SIGKILL) {
            Ok(()) => tracing::debug!(server = %name, pid, "killed the MCP server's process group"),
            // ESRCH: already gone.
            Err(nix::errno::Errno::ESRCH) => {}
            Err(error) => tracing::warn!(server = %name, pid, %error, "cannot kill the MCP server"),
        }
    }
    #[cfg(not(unix))]
    let _ = (name, pid);
}

/// Receives the server's notifications.
#[derive(Clone)]
struct ClientEvents {
    info: Implementation,
    tools_changed: Arc<Notify>,
}

impl ClientHandler for ClientEvents {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(ClientCapabilities::default(), self.info.clone())
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.tools_changed.notify_one();
    }
}

/// How a session ended.
enum Ended {
    /// `stop` was cancelled.
    Stopped,
    /// The connection failed or closed; reconnect.
    Failed(String),
}

struct ServerTask {
    name: String,
    segment: String,
    config: ServerConfig,
    live: Arc<Mutex<Live>>,
    stop: CancellationToken,
    registry: Weak<dyn RuntimeActions>,
    secrets: Option<Arc<dyn SecretStore>>,
    options: McpClientOptions,
}

impl ServerTask {
    async fn run(self) {
        let mut backoff = self.options.backoff_initial;
        loop {
            if self.stop.is_cancelled() {
                break;
            }
            self.set_state(ServerState::Connecting, None);
            let started = Instant::now();
            let ended = self.session().await;
            self.unregister_tools();
            lock(&self.live).pid = None;
            let error = match ended {
                Ended::Stopped => break,
                Ended::Failed(error) => error,
            };
            if started.elapsed() >= STABLE_AFTER {
                backoff = self.options.backoff_initial;
            }
            {
                let mut live = lock(&self.live);
                live.attempts += 1;
                live.status = ServerState::Failed;
                live.error = Some(error.clone());
            }
            tracing::warn!(server = %self.name, %error, retry_in = ?backoff, "MCP server failed");
            let mut sleep = pin!(tokio::time::sleep(backoff));
            tokio::select! {
                () = &mut sleep => {}
                () = self.stop.cancelled() => break,
            }
            backoff = (backoff * 2).min(self.options.backoff_max);
        }
        tracing::debug!(server = %self.name, "MCP server task stopped");
    }

    fn set_state(&self, status: ServerState, error: Option<String>) {
        let mut live = lock(&self.live);
        live.status = status;
        live.error = error;
    }

    /// One connection, from connect to close.
    async fn session(&self) -> Ended {
        lock(&self.live).stderr.clear();
        let resolved = match self
            .config
            .resolve(self.secrets.as_deref(), &self.options.client_info)
        {
            Ok(resolved) => resolved,
            Err(error) => return Ended::Failed(error),
        };
        let events = ClientEvents {
            info: product::implementation(&self.options.client_info),
            tools_changed: Arc::new(Notify::new()),
        };
        let connect = self.connect(&resolved, events.clone());
        let running = tokio::select! {
            result = tokio::time::timeout(self.options.connect_timeout, connect) => match result {
                Ok(Ok(running)) => running,
                Ok(Err(error)) => return Ended::Failed(self.with_stderr(resolved.redact(&error))),
                Err(_) => return Ended::Failed(self.with_stderr(format!(
                    "no answer to initialize within {:?}",
                    self.options.connect_timeout
                ))),
            },
            () = self.stop.cancelled() => return Ended::Stopped,
        };
        if let Some(info) = running.peer().peer_info()
            && let Some(server) = &info.server_info
        {
            lock(&self.live).server_info = Some(format!("{} {}", server.name, server.version));
        }
        let peer = running.peer().clone();
        let close = running.cancellation_token();
        let mut done = pin!(running.waiting());

        let mut first = true;
        loop {
            // List (again) on connect and on every list_changed.
            let listed =
                tokio::time::timeout(self.options.connect_timeout, self.register_tools(&peer));
            let failure = tokio::select! {
                result = listed => match result {
                    Ok(Ok(count)) => {
                        if first {
                            tracing::info!(server = %self.name, tools = count, "MCP server ready");
                            first = false;
                        }
                        let mut live = lock(&self.live);
                        live.status = ServerState::Ready;
                        live.error = None;
                        live.attempts = 0;
                        None
                    }
                    Ok(Err(error)) => Some(error),
                    Err(_) => Some(format!("tools/list timed out after {:?}", self.options.connect_timeout)),
                },
                _ = &mut done => Some(self.with_stderr("the server closed the connection".into())),
                () = self.stop.cancelled() => None,
            };
            if let Some(error) = failure {
                close.cancel();
                let _ = tokio::time::timeout(self.options.shutdown_timeout, &mut done).await;
                return Ended::Failed(error);
            }
            tokio::select! {
                () = events.tools_changed.notified() => {
                    tracing::debug!(server = %self.name, "tools/list_changed");
                }
                _ = &mut done => {
                    return Ended::Failed(self.with_stderr("the server closed the connection".into()));
                }
                () = self.stop.cancelled() => {
                    close.cancel();
                    let _ = tokio::time::timeout(self.options.shutdown_timeout, &mut done).await;
                    return Ended::Stopped;
                }
            }
            if self.stop.is_cancelled() {
                close.cancel();
                let _ = tokio::time::timeout(self.options.shutdown_timeout, &mut done).await;
                return Ended::Stopped;
            }
        }
    }

    async fn connect(
        &self,
        resolved: &ResolvedServer,
        events: ClientEvents,
    ) -> Result<RunningService<RoleClient, ClientEvents>, String> {
        if let Some(url) = &resolved.url {
            let mut headers = std::collections::HashMap::new();
            for (name, value) in &resolved.headers {
                let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                    .map_err(|e| format!("invalid header name {name:?}: {e}"))?;
                let value = reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| format!("invalid value for header {name}"))?;
                headers.insert(name, value);
            }
            let config =
                StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(headers);
            let transport = StreamableHttpClientTransport::from_config(config);
            return events
                .serve(transport)
                .await
                .map_err(|e| format!("cannot connect to {url}: {e}"));
        }
        let command = resolved.command.as_deref().unwrap_or_default();
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(&resolved.args).envs(&resolved.env);
        if let Some(cwd) = &resolved.cwd {
            cmd.current_dir(cwd);
        }
        let mut wrap = process_wrap::tokio::CommandWrap::from(cmd);
        wrap.wrap(process_wrap::tokio::KillOnDrop);
        #[cfg(unix)]
        wrap.wrap(process_wrap::tokio::ProcessGroup::leader());
        let (child, stderr) = TokioChildProcess::builder(wrap)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start `{command}`: {e}"))?;
        lock(&self.live).pid = child.id();
        if let Some(stderr) = stderr {
            tokio::spawn(forward_stderr(
                self.name.clone(),
                stderr,
                Arc::clone(&self.live),
            ));
        }
        events
            .serve(child)
            .await
            .map_err(|e| format!("`{command}` did not complete the MCP handshake: {e}"))
    }

    /// Lists the tools and swaps them into the registry. Returns how many
    /// were registered.
    async fn register_tools(&self, peer: &Peer<RoleClient>) -> Result<usize, String> {
        let tools = peer
            .list_all_tools()
            .await
            .map_err(|e| format!("tools/list failed: {e}"))?;
        let names = ToolNames::new(tools.iter().map(|t| t.name.as_ref()));
        let mut actions: Vec<(ActionSpec, Arc<dyn ErasedHandler>)> = Vec::new();
        let mut infos = Vec::new();
        for t in &tools {
            let Some(segment) = names.segment(&t.name) else {
                continue;
            };
            let effect = self.config.side_effect(&t.name, segment);
            match tool::spec_for(&self.name, &self.segment, segment, t, effect) {
                Ok(spec) => {
                    infos.push(ToolInfo {
                        action: spec.id.to_string(),
                        tool: t.name.to_string(),
                        title: spec.title.clone(),
                        description: spec.description.clone(),
                        side_effect: side_effect_name(effect).to_owned(),
                    });
                    actions.push((
                        spec,
                        tool::handler(
                            &self.name,
                            &t.name,
                            peer,
                            self.options.client_info.display_name,
                        ),
                    ));
                }
                Err(reason) => {
                    tracing::warn!(server = %self.name, tool = %t.name, %reason, "skipping MCP tool");
                }
            }
        }
        let registry = self
            .registry
            .upgrade()
            .ok_or_else(|| "the host shut down".to_owned())?;
        let prefix = names::action_prefix(&self.segment);
        // A tool whose schema doesn't compile is dropped, and the rest kept.
        loop {
            match registry.replace_runtime(&prefix, actions.clone()) {
                Ok(()) => break,
                Err(error) => {
                    let id = match &error {
                        RegistryError::InvalidSchema { id, .. } | RegistryError::Duplicate(id) => {
                            id.clone()
                        }
                        RegistryError::InvalidId(e) => e.0.clone(),
                    };
                    tracing::warn!(server = %self.name, %error, "skipping MCP tool");
                    let before = actions.len();
                    actions.retain(|(spec, _)| spec.id.as_str() != id);
                    infos.retain(|info| info.action != id);
                    if actions.len() == before {
                        return Err(format!("cannot register the tools: {error}"));
                    }
                }
            }
        }
        let count = infos.len();
        lock(&self.live).tools = infos;
        Ok(count)
    }

    fn unregister_tools(&self) {
        lock(&self.live).tools.clear();
        if let Some(registry) = self.registry.upgrade() {
            let _ = registry.replace_runtime(&names::action_prefix(&self.segment), Vec::new());
        }
    }

    /// `error` plus the server's last stderr line, if any.
    fn with_stderr(&self, error: String) -> String {
        let live = lock(&self.live);
        match live.stderr.back() {
            Some(line) => format!("{error} (stderr: {line})"),
            None => error,
        }
    }
}

fn side_effect_name(effect: SideEffect) -> &'static str {
    match effect {
        SideEffect::Read => "read",
        SideEffect::Write => "write",
        SideEffect::External => "external",
    }
}

/// Logs a stdio server's stderr at debug level and keeps the last lines.
async fn forward_stderr(name: String, stderr: tokio::process::ChildStderr, live: Arc<Mutex<Live>>) {
    let mut lines = tokio::io::BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::debug!(server = %name, "stderr: {line}");
        let mut live = lock(&live);
        if live.stderr.len() == STDERR_TAIL {
            live.stderr.pop_front();
        }
        live.stderr.push_back(line);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    /// The `clientInfo` external servers see in `initialize`.
    #[test]
    fn introduces_itself_as_the_product() {
        let identity = AppIdentity::new("notes", "Notes", "NOTES", "1.2.3");
        let product = McpProduct {
            identity,
            instructions: "".into(),
            tools: crate::ToolCatalog {
                groups: vec![crate::ToolGroupDef::new("core")],
                fallback: 0,
                default: crate::GroupSet::of(0),
                example: "core".into(),
                hidden: crate::HiddenActions::default(),
                hidden_arguments: Vec::new(),
                shape_by_reference: Vec::new(),
            },
            approval_hint: "".into(),
        };
        let options = McpClientOptions::new(&product);
        assert_eq!(options.client_info, identity);
        let events = ClientEvents {
            info: product::implementation(&options.client_info),
            tools_changed: Arc::new(Notify::new()),
        };
        let info = events.get_info().client_info;
        assert_eq!(info.name, "notes");
        assert_eq!(info.version, "1.2.3");
        assert_eq!(info.title.as_deref(), Some("Notes"));
    }
}
