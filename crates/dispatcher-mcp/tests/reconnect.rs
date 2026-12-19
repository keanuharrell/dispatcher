//! A `dispatch mcp`-style proxy ([`PerClientBackend`] over daemon
//! connections that declare `reconnects`) survives its daemon being
//! replaced: an idle proxy doesn't keep the daemon busy, the next call
//! reconnects and succeeds, and the client hears `tools/list_changed`.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use dispatcher_core::action::{ActionError, CancellationToken};
use dispatcher_host::Host;
use dispatcher_mcp::dispatcher::product;
use dispatcher_mcp::{Connect, McpServer, PerClientBackend};
use dispatcher_protocol::{
    Backend, Client, ClientInfo, ClientKind, ServerConfig, ServerStats, serve_with_config,
};
use futures::FutureExt;
use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

const TIMEOUT: Duration = Duration::from_secs(10);

/// A daemon stand-in: a host served on `socket` until a client shuts it
/// down. The socket file is removed afterwards, as the daemon does.
fn serve_daemon(socket: &Path) -> JoinHandle<()> {
    serve_daemon_with(socket, ServerStats::new())
}

fn serve_daemon_with(socket: &Path, stats: ServerStats) -> JoinHandle<()> {
    let _ = std::fs::remove_file(socket);
    let listener = UnixListener::bind(socket).unwrap();
    let host = Host::builder()
        .memory_secrets()
        .with_handle(tokio::runtime::Handle::current())
        .build()
        .unwrap();
    let socket = socket.to_path_buf();
    tokio::spawn(async move {
        let backend: Arc<dyn Backend> = Arc::new(host);
        let config = ServerConfig {
            stats,
            ..ServerConfig::new(&dispatcher_protocol::DISPATCHER)
        };
        serve_with_config(listener, backend, CancellationToken::new(), config)
            .await
            .unwrap();
        let _ = std::fs::remove_file(&socket);
    })
}

/// Counts `tools/list_changed` notifications.
#[derive(Clone, Default)]
struct Listener {
    list_changed: Arc<AtomicUsize>,
}

impl ClientHandler for Listener {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.list_changed.fetch_add(1, Ordering::SeqCst);
    }

    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("claude", "1.0"),
        )
    }
}

struct Proxy {
    client: RunningService<RoleClient, Listener>,
    listener: Listener,
    connects: Arc<AtomicUsize>,
}

/// Runs before the proxy opens a daemon connection, with the number of
/// connections it opened so far.
type BeforeConnect = Arc<dyn Fn(usize) + Send + Sync>;

/// An MCP client talking to a [`McpServer`] whose backend is a
/// reconnecting daemon connection per MCP client, as `dispatch mcp` does.
async fn proxy(socket: &Path) -> Proxy {
    proxy_with(socket, Arc::new(|_| {})).await
}

async fn proxy_with(socket: &Path, before_connect: BeforeConnect) -> Proxy {
    let connects = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&connects);
    let socket: PathBuf = socket.to_path_buf();
    let connect: Connect = Arc::new(move |name: String| {
        let socket = socket.clone();
        let count = Arc::clone(&count);
        let before_connect = Arc::clone(&before_connect);
        async move {
            before_connect(count.load(Ordering::SeqCst));
            let client = Client::connect(&socket)
                .await
                .map_err(|e| e.into_action_error())?;
            client
                .initialize(ClientInfo::new(name, ClientKind::Mcp, "0").with_reconnects(true))
                .await
                .map_err(|e| e.into_action_error())?;
            count.fetch_add(1, Ordering::SeqCst);
            Ok::<_, ActionError>(Arc::new(client) as Arc<dispatcher_mcp::DynBackend>)
        }
        .boxed()
    });
    let server = McpServer::new(product(), PerClientBackend::new(connect));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let listener = Listener::default();
    let client = listener.clone().serve(client_io).await.unwrap();
    Proxy {
        client,
        listener,
        connects,
    }
}

async fn cli(socket: &Path) -> Client {
    let client = Client::connect(socket).await.unwrap();
    client
        .initialize(ClientInfo::new("cli", ClientKind::Cli, "0"))
        .await
        .unwrap();
    client
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    while !done() {
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_proxy_lets_the_daemon_go_and_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("d.sock");
    let first = serve_daemon(&socket);
    let p = proxy(&socket).await;
    let list = CallToolRequestParams::new("workspace.list");

    // A first call opens the connection (and the list-changed watcher).
    p.client.peer().call_tool(list.clone()).await.unwrap();
    eventually("connected", || p.connects.load(Ordering::SeqCst) >= 1).await;

    // The proxy is connected and subscribed, but idle: it doesn't pin.
    let cli1 = cli(&socket).await;
    let idle = cli1.shutdown_if_idle().await.unwrap();
    assert!(idle.shutdown, "busy: {:?}", idle.busy);
    tokio::time::timeout(TIMEOUT, first).await.unwrap().unwrap();

    // A new daemon comes up; the next call reconnects transparently.
    let second = serve_daemon(&socket);
    let result = p.client.peer().call_tool(list.clone()).await.unwrap();
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(p.connects.load(Ordering::SeqCst), 2);
    // The new daemon may offer other tools.
    let changed = Arc::clone(&p.listener.list_changed);
    eventually("tools/list_changed", || changed.load(Ordering::SeqCst) >= 1).await;

    let cli2 = cli(&socket).await;
    cli2.shutdown().await.unwrap();
    tokio::time::timeout(TIMEOUT, second)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tools_list_also_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("d.sock");
    let first = serve_daemon(&socket);
    let p = proxy(&socket).await;
    p.client.peer().list_tools(None).await.unwrap();

    cli(&socket).await.shutdown().await.unwrap();
    tokio::time::timeout(TIMEOUT, first).await.unwrap().unwrap();
    let second = serve_daemon(&socket);
    let tools = p.client.peer().list_tools(None).await.unwrap().tools;
    assert!(tools.iter().any(|t| t.name == "workspace.list"));
    assert_eq!(p.connects.load(Ordering::SeqCst), 2);

    cli(&socket).await.shutdown().await.unwrap();
    tokio::time::timeout(TIMEOUT, second)
        .await
        .unwrap()
        .unwrap();
}

/// A call the daemon refuses because it is restarting (draining) never ran:
/// it is retried on a new connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_call_refused_while_draining_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("d.sock");
    let stats = ServerStats::new();
    let daemon = serve_daemon_with(&socket, stats.clone());
    // The daemon stays draining until the proxy reconnects, which it only
    // does once the call was refused: the "restarted" daemon then takes the
    // retry. (A timer instead raced the refusal on a loaded runner, #70.)
    let undrain = stats.clone();
    let p = proxy_with(
        &socket,
        Arc::new(move |opened| {
            if opened == 1 {
                undrain.set_draining(false);
            }
        }),
    )
    .await;
    let list = CallToolRequestParams::new("workspace.list");
    p.client.peer().call_tool(list.clone()).await.unwrap();
    assert_eq!(p.connects.load(Ordering::SeqCst), 1);

    stats.set_draining(true);
    let result = p.client.peer().call_tool(list).await.unwrap();
    assert_ne!(result.is_error, Some(true), "{result:?}");
    assert_eq!(p.connects.load(Ordering::SeqCst), 2, "reconnected once");

    cli(&socket).await.shutdown().await.unwrap();
    tokio::time::timeout(TIMEOUT, daemon)
        .await
        .unwrap()
        .unwrap();
}
