//! The MCP client on a bare kernel registry: it connects to the test
//! server (`windlass-mcp-test-server`, over stdio, or in-process over
//! streamable HTTP) and serves its tools as `mcp.test.*` actions. A
//! product's own composition is tested on its side.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use futures::executor::block_on;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use windlass_core::Product;
use windlass_core::action::{
    ActionError, ActionSpec, ApprovalBroker, ApprovalPolicy, BrokerMode, Caller, CancellationToken,
    Decision, ErrorCode, Invocation, Registry, SideEffect,
};
use windlass_core::events::Event;
use windlass_core::secrets::{MemorySecretStore, SecretStore};
use windlass_mcp::client::{McpClientOptions, secret_key};
use windlass_mcp::{GroupSet, HiddenActions, McpProduct, McpServer, ToolCatalog, ToolGroupDef};
use windlass_protocol::{AppIdentity, Backend, RegistryBackend};

const TEST_SERVER: &str = env!("CARGO_BIN_EXE_windlass-mcp-test-server");

/// The product these tests run as.
#[derive(Debug)]
enum TestApp {}

impl Product for TestApp {
    type Event = Event;
    const NO_RESPONDER_MESSAGE: &'static str = "nobody can answer approvals here";
    const APPROVAL_HINT: &'static str = "answer approvals in the test app";
    const NO_RESPONDER_REASON: &'static str = "no test window is open";
    const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open the test app, then retry.";
    const SECRET_ENV_PREFIX: &'static str = "TESTAPP_SECRET_";
}

const IDENTITY: AppIdentity = AppIdentity::new("test-app", "Test App", "TESTAPP", "0.0.0");

/// Tool groups: `core` (nothing here), `extra` (the fallback) and
/// `mcp-servers` (`mcp.*`).
const CORE: usize = 0;
const EXTRA: usize = 1;
const MCP_SERVERS: usize = 2;

fn product() -> Arc<McpProduct> {
    Arc::new(McpProduct {
        identity: IDENTITY,
        instructions: "Test instructions.".into(),
        tools: ToolCatalog {
            groups: vec![
                ToolGroupDef::new("core").ids(["test.nothing"]),
                ToolGroupDef::new("extra"),
                ToolGroupDef::new("mcp-servers").prefixes(["mcp."]),
            ],
            fallback: EXTRA,
            default: GroupSet::of(CORE),
            example: "core,extra".into(),
            hidden: HiddenActions::default(),
            hidden_arguments: Vec::new(),
            shape_by_reference: Vec::new(),
        },
        approval_hint: TestApp::APPROVAL_HINT.into(),
    })
}

/// The user's clients may run anything; agents may read, anything else
/// asks.
struct AskAgents;

impl ApprovalPolicy for AskAgents {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        if caller.acts_for_user() || spec.side_effect == SideEffect::Read {
            Decision::Allow
        } else {
            Decision::Ask(format!("run {}?", spec.id))
        }
    }
}

/// How `Ask` decisions are answered.
#[derive(Debug, Clone, Copy)]
enum ApprovalMode {
    /// A broker with nobody to answer: denied.
    NoResponder,
    /// No broker: `approval_required`.
    Disabled,
}

fn cli() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn agent() -> Caller {
    Caller::Agent {
        session: "s1".into(),
    }
}

/// `[servers.test]` running the test server, with a secret in its env and
/// `echo` marked read-only.
fn stdio_entry(name: &str) -> String {
    format!(
        r#"
[servers.{name}]
command = "{TEST_SERVER}"
env = {{ TEST_TOKEN = "{{{{secret:test_token}}}}" }}
side_effect_override = {{ echo = "read" }}
"#
    )
}

/// A registry with the MCP client and its own tokio runtime: the smallest
/// host a product could build.
#[derive(Clone)]
struct Host(Arc<HostInner>);

struct HostInner {
    registry: Option<Arc<Registry<TestApp>>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Drop for HostInner {
    fn drop(&mut self) {
        // The registry (and with it the MCP client service) first, then the
        // runtime and every task on it; never blocking, since a test may
        // drop the host inside another runtime.
        self.registry.take();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl Host {
    fn registry(&self) -> &Arc<Registry<TestApp>> {
        self.0.registry.as_ref().expect("live host")
    }

    fn handle(&self) -> tokio::runtime::Handle {
        self.0.runtime.as_ref().expect("live host").handle().clone()
    }

    /// Runs `invocation` on the host's runtime.
    fn invoke(
        &self,
        invocation: Invocation,
    ) -> impl Future<Output = Result<Value, ActionError>> + use<> {
        let registry = Arc::clone(self.registry());
        let task = self
            .handle()
            .spawn(async move { registry.invoke(invocation).await });
        task.map(|joined| joined.unwrap_or_else(|e| Err(ActionError::internal(e.to_string()))))
    }

    fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.registry().events().subscribe()
    }

    /// The registry as a protocol backend, spawning jobs on the runtime.
    fn backend(&self) -> Arc<dyn Backend<Event = Event>> {
        let handle = self.handle();
        let spawner = move |job: futures::future::BoxFuture<'static, ()>| {
            handle.spawn(job);
        };
        Arc::new(RegistryBackend::new(
            Arc::clone(self.registry()),
            Arc::new(spawner),
        ))
    }
}

struct Fixture {
    host: Host,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn config_path(&self) -> PathBuf {
        self.dir.path().join("mcp.toml")
    }
}

fn options(path: &Path) -> McpClientOptions {
    McpClientOptions {
        connect_timeout: Duration::from_secs(20),
        backoff_initial: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        shutdown_timeout: Duration::from_secs(2),
        ..McpClientOptions::with_config(&product(), path)
    }
}

fn host_with(config: &str, approvals: ApprovalMode) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    std::fs::write(&path, config).unwrap();
    let secrets: Arc<dyn SecretStore> =
        Arc::new(MemorySecretStore::new().with(secret_key("test_token"), "s3cret"));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut builder = Registry::<TestApp>::builder().policy(AskAgents);
    if let ApprovalMode::NoResponder = approvals {
        builder = builder.approvals(ApprovalBroker::new(BrokerMode::NoResponder));
    }
    builder.insert_service(secrets);
    windlass_mcp::client::register(&mut builder, options(&path)).unwrap();
    let registry = builder.build();
    windlass_mcp::client::bind(&registry, runtime.handle().clone());
    let host = Host(Arc::new(HostInner {
        registry: Some(registry),
        runtime: Some(runtime),
    }));
    Fixture { host, dir }
}

fn host(config: &str) -> Fixture {
    host_with(config, ApprovalMode::NoResponder)
}

fn invoke(host: &Host, action: &str, input: Value, caller: Caller) -> Result<Value, ActionError> {
    block_on(host.invoke(Invocation::new(action, input, caller)))
}

fn servers(host: &Host) -> Vec<Value> {
    let out = invoke(host, "mcp.servers", json!({}), cli()).unwrap();
    out["servers"].as_array().unwrap().clone()
}

fn server(host: &Host, name: &str) -> Value {
    servers(host)
        .into_iter()
        .find(|s| s["name"] == name)
        .unwrap_or_else(|| panic!("no server {name}"))
}

/// Polls `mcp.servers` until `name` has `status`.
fn wait_status(host: &Host, name: &str, status: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = server(host, name);
        if s["status"] == status {
            return s;
        }
        assert!(
            Instant::now() < deadline,
            "{name} never became {status}: {s}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether `pid` is gone (or a zombie nobody reaped yet).
fn process_gone(pid: u64) -> bool {
    let out = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    stat.trim().is_empty() || stat.trim_start().starts_with('Z')
}

#[test]
fn registers_tools_with_their_schemas() {
    let f = host(&stdio_entry("test"));
    let status = wait_status(&f.host, "test", "ready");
    assert_eq!(status["kind"], "stdio");
    assert_eq!(status["action_prefix"], "mcp.test.");
    assert_eq!(status["server_info"], "windlass-test-server 0.0.1");
    assert!(status["pid"].as_u64().is_some());

    let echo = f
        .host
        .registry()
        .spec("mcp.test.echo")
        .expect("echo registered");
    assert_eq!(echo.input_schema["type"], "object");
    assert_eq!(echo.input_schema["properties"]["text"]["type"], "string");
    assert_eq!(echo.input_schema["required"], json!(["text"]));
    assert_eq!(echo.description, "[MCP server `test`] Echoes the text.");
    assert_eq!(echo.side_effect, SideEffect::Read, "side_effect_override");
    let add = f.host.registry().spec("mcp.test.add").unwrap();
    assert_eq!(add.side_effect, SideEffect::External, "the default");

    // Sanitized names keep a reverse map; schemas without a type are
    // coerced; non-object schemas are skipped.
    assert!(f.host.registry().spec("mcp.test.get_user_info").is_some());
    assert_eq!(
        f.host
            .registry()
            .spec("mcp.test.untyped")
            .unwrap()
            .input_schema["type"],
        "object"
    );
    assert!(f.host.registry().spec("mcp.test.weird").is_none());
    assert_eq!(
        invoke(&f.host, "mcp.test.get_user_info", json!({}), cli()).unwrap()["text"],
        "info"
    );

    let tools = invoke(
        &f.host,
        "mcp.server_tools",
        json!({"server": "test"}),
        cli(),
    )
    .unwrap();
    let info = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["action"] == "mcp.test.get_user_info")
        .unwrap();
    assert_eq!(info["tool"], "Get-User.Info");
    assert_eq!(info["side_effect"], "external");
    assert_eq!(
        status["tool_count"],
        tools["tools"].as_array().unwrap().len()
    );
    let err = invoke(
        &f.host,
        "mcp.server_tools",
        json!({"server": "nope"}),
        cli(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn cli_calls_tools_and_errors_map_to_failed() {
    let f = host(&stdio_entry("test"));
    wait_status(&f.host, "test", "ready");

    let sum = invoke(&f.host, "mcp.test.add", json!({"a": 2, "b": 3}), cli()).unwrap();
    assert_eq!(sum, json!({"sum": 5.0}), "structuredContent as is");

    let echo = invoke(&f.host, "mcp.test.echo", json!({"text": "hi"}), cli()).unwrap();
    assert_eq!(echo["text"], "hi");
    assert_eq!(echo["content"][0]["type"], "text");

    // The registry validates against the tool's schema first.
    let err = invoke(&f.host, "mcp.test.echo", json!({}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);

    let err = invoke(&f.host, "mcp.test.fail", json!({}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert_eq!(err.message, "it failed on purpose");
    assert_eq!(err.details.unwrap()["server"], "test");

    // The secret reached the server's environment.
    let env = invoke(
        &f.host,
        "mcp.test.env",
        json!({"name": "TEST_TOKEN"}),
        cli(),
    )
    .unwrap();
    assert_eq!(env["text"], "s3cret");
}

#[test]
fn agents_need_approval_unless_overridden_read() {
    // Without a broker, an Ask is an `approval_required` error.
    let f = host_with(&stdio_entry("test"), ApprovalMode::Disabled);
    wait_status(&f.host, "test", "ready");
    let err = invoke(&f.host, "mcp.test.add", json!({"a": 1, "b": 1}), agent()).unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired, "{err}");

    let echo = invoke(&f.host, "mcp.test.echo", json!({"text": "ok"}), agent()).unwrap();
    assert_eq!(echo["text"], "ok", "read override: no approval");
}

#[test]
fn cancelling_a_call_cancels_it_on_the_server() {
    let f = host(&stdio_entry("test"));
    wait_status(&f.host, "test", "ready");
    let marker = f.dir.path().join("cancelled");
    let started_marker = f.dir.path().join("started");
    let cancel = CancellationToken::new();
    let call = f.host.invoke(
        Invocation::new(
            "mcp.test.slow",
            json!({"ms": 30_000, "marker": marker, "started": started_marker}),
            cli(),
        )
        .with_cancel(cancel.clone()),
    );
    // Cancel only once the server runs the call. Cancelling earlier is
    // correct but never reaches the server: the call is dropped before its
    // `tools/call` is sent, so there is nothing to cancel there. (A fixed
    // sleep raced that on a loaded runner, #75.)
    wait_until("the server to start the call", || started_marker.exists());
    let started = Instant::now();
    cancel.cancel();
    let err = block_on(call).unwrap_err();
    assert_eq!(err.code, ErrorCode::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(5));
    // The server saw notifications/cancelled.
    wait_until("the server's cancel marker", || marker.exists());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "cancelled");
}

#[test]
fn list_changed_adds_and_removes_actions() {
    let f = host(&stdio_entry("test"));
    wait_status(&f.host, "test", "ready");
    assert!(f.host.registry().spec("mcp.test.extra").is_none());
    let mut events = f.host.subscribe();

    let out = invoke(&f.host, "mcp.test.toggle", json!({}), cli()).unwrap();
    assert_eq!(out["extra"], true);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        assert!(Instant::now() < deadline, "no ActionsChanged");
        match events.try_recv() {
            Ok(Event::ActionsChanged { added, removed }) => {
                assert_eq!(added, ["mcp.test.extra"]);
                assert!(removed.is_empty());
                break;
            }
            Ok(_) => {}
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    assert_eq!(
        invoke(&f.host, "mcp.test.extra", json!({}), cli()).unwrap()["text"],
        "extra"
    );

    invoke(&f.host, "mcp.test.toggle", json!({}), cli()).unwrap();
    wait_until("extra to go away", || {
        f.host.registry().spec("mcp.test.extra").is_none()
    });
}

#[test]
fn child_is_killed_when_the_host_drops() {
    let f = host(&stdio_entry("test"));
    let pid = wait_status(&f.host, "test", "ready")["pid"]
        .as_u64()
        .unwrap();
    assert!(!process_gone(pid));
    drop(f.host);
    wait_until("the server process to exit", || process_gone(pid));
}

#[test]
fn a_crashed_server_reconnects() {
    let f = host(&stdio_entry("test"));
    let first = wait_status(&f.host, "test", "ready")["pid"]
        .as_u64()
        .unwrap();
    let mut events = f.host.subscribe();
    // The process exits mid-call.
    let err = invoke(&f.host, "mcp.test.crash", json!({}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport, "{err}");
    wait_until("the tools to be removed", || {
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, Event::ActionsChanged { removed, .. } if removed.contains(&"mcp.test.echo".to_owned())))
    });
    wait_until("a new process", || {
        let s = server(&f.host, "test");
        s["status"] == "ready" && s["pid"].as_u64().is_some_and(|p| p != first)
    });
    assert_eq!(
        invoke(&f.host, "mcp.test.echo", json!({"text": "back"}), cli()).unwrap()["text"],
        "back"
    );
    wait_until("the old process to exit", || process_gone(first));
}

#[test]
fn broken_and_disabled_servers_do_not_block_the_host() {
    let config = format!(
        r#"{}
[servers.broken]
command = "/nonexistent/windlass-test-server"

[servers.nosecret]
command = "{TEST_SERVER}"
env = {{ X = "{{{{secret:missing}}}}" }}

[servers.off]
command = "{TEST_SERVER}"
enabled = false

[servers.bad]
url = "http://127.0.0.1:1/mcp"
command = "x"
"#,
        stdio_entry("test")
    );
    let started = Instant::now();
    let f = host(&config);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "build doesn't wait"
    );
    // Local actions work while servers connect.
    invoke(&f.host, "mcp.server_tools", json!({"server": "off"}), cli()).unwrap();

    let broken = wait_status(&f.host, "broken", "failed");
    assert!(
        broken["error"].as_str().unwrap().contains("cannot start"),
        "{broken}"
    );
    let nosecret = wait_status(&f.host, "nosecret", "failed");
    let error = nosecret["error"].as_str().unwrap();
    assert!(error.contains("secrets/missing"), "{error}");
    assert!(error.contains("test-app:mcp"), "{error}");
    assert!(error.contains("TESTAPP_SECRET_MISSING"), "{error}");
    assert_eq!(server(&f.host, "off")["status"], "disabled");
    let bad = server(&f.host, "bad");
    assert_eq!(bad["status"], "failed");
    assert!(bad["error"].as_str().unwrap().contains("invalid config"));

    // The good server is unaffected.
    wait_status(&f.host, "test", "ready");
    assert!(f.host.registry().spec("mcp.test.echo").is_some());
    assert!(
        f.host
            .registry()
            .runtime_ids()
            .iter()
            .all(|id| id.starts_with("mcp.test.")),
        "only the good server's tools"
    );
}

#[test]
fn shutdown_closes_servers_and_stops_reloads() {
    let f = host(&stdio_entry("test"));
    let pid = wait_status(&f.host, "test", "ready")["pid"]
        .as_u64()
        .unwrap();
    let started = Instant::now();
    f.host
        .handle()
        .block_on(windlass_mcp::client::shutdown(f.host.registry()));
    // The test server exits when its stdin closes, well before the
    // SIGTERM/SIGKILL fallbacks.
    assert!(started.elapsed() < Duration::from_secs(3));
    wait_until("the server process to exit", || process_gone(pid));
    assert!(f.host.registry().runtime_ids().is_empty());
    assert!(servers(&f.host).is_empty());
    let out = invoke(&f.host, "mcp.reload", json!({}), cli()).unwrap();
    assert_eq!(out["servers"], json!([]), "no reconnect after shutdown");
}

#[test]
fn reload_rereads_the_config() {
    let f = host(&stdio_entry("test"));
    let first = wait_status(&f.host, "test", "ready")["pid"]
        .as_u64()
        .unwrap();
    std::fs::write(f.config_path(), stdio_entry("other")).unwrap();
    let out = invoke(&f.host, "mcp.reload", json!({"wait_ms": 20_000}), cli()).unwrap();
    let names: Vec<&str> = out["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["other"]);
    assert_eq!(out["servers"][0]["status"], "ready");
    assert!(f.host.registry().spec("mcp.test.echo").is_none());
    assert!(f.host.registry().spec("mcp.other.echo").is_some());
    wait_until("the old process to exit", || process_gone(first));

    // `mcp.reload` is a write: agents need approval.
    let err = invoke(&f.host, "mcp.reload", json!({}), agent()).unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "no responder in this host");
}

// ---- streamable HTTP ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_server_with_secret_header() {
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };
    use windlass_mcp::test_server::TestServer;

    async fn require_token(request: Request, next: Next) -> Response {
        let ok = request
            .headers()
            .get("authorization")
            .is_some_and(|v| v == "Bearer s3cret");
        if ok {
            next.run(request).await
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    }

    let service = StreamableHttpService::new(
        || Ok(TestServer::new()),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new()
        .route_service("/mcp", service)
        .layer(middleware::from_fn(require_token));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });

    let config = format!(
        r#"
[servers.web]
url = "http://{addr}/mcp"
headers = {{ Authorization = "Bearer {{{{secret:test_token}}}}" }}

[servers.denied]
url = "http://{addr}/mcp"
"#
    );
    let f = tokio::task::spawn_blocking(move || host(&config))
        .await
        .unwrap();
    let host = f.host.clone();
    let result = tokio::task::spawn_blocking(move || {
        let status = wait_status(&host, "web", "ready");
        assert_eq!(status["kind"], "http");
        let sum = invoke(&host, "mcp.web.add", json!({"a": 1, "b": 2}), cli()).unwrap();
        assert_eq!(sum["sum"], 3.0);
        let denied = wait_status(&host, "denied", "failed");
        assert!(
            denied["error"].as_str().unwrap().contains("401"),
            "{denied}"
        );
        assert!(!denied["error"].as_str().unwrap().contains("s3cret"));
    })
    .await;
    drop(f);
    result.unwrap();
}

// ---- the product's own MCP server ----

mod own_server {
    use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
    use rmcp::service::NotificationContext;
    use rmcp::{ClientHandler, RoleClient, ServiceExt};
    use tokio::sync::Notify;

    use super::*;

    #[derive(Clone)]
    struct Client {
        changed: Arc<Notify>,
    }

    impl ClientHandler for Client {
        fn get_info(&self) -> ClientConfig {
            ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("claude-code", "1.0"),
            )
        }

        async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
            self.changed.notify_one();
        }
    }

    async fn tool_names(
        server: McpServer<Event>,
    ) -> (
        Vec<String>,
        rmcp::service::RunningService<RoleClient, Client>,
        Arc<Notify>,
    ) {
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let changed = Arc::new(Notify::new());
        let client = Client {
            changed: Arc::clone(&changed),
        }
        .serve(client_io)
        .await
        .unwrap();
        let names = client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        (names, client, changed)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hides_client_tools_and_announces_changes() {
        let f = tokio::task::spawn_blocking(|| {
            let f = host(&stdio_entry("test"));
            wait_status(&f.host, "test", "ready");
            f
        })
        .await
        .unwrap();
        let backend = f.host.backend();

        // Not in the default tool groups.
        let (core, core_client, _) =
            tool_names(McpServer::in_process(product(), Arc::clone(&backend))).await;
        assert!(!core.iter().any(|n| n.starts_with("mcp.")), "{core:?}");
        core_client.cancel().await.unwrap();

        // With mcp-servers (and extra, for plugin.hello below): no proxy of
        // the client tools, but the management actions.
        let groups = GroupSet::of(CORE).with(MCP_SERVERS).with(EXTRA);
        let (names, client, changed) =
            tool_names(McpServer::in_process(product(), Arc::clone(&backend)).tools(groups)).await;
        assert!(names.iter().any(|n| n == "mcp.servers"), "{names:?}");
        assert!(
            !names.iter().any(|n| n.starts_with("mcp.test.")),
            "{names:?}"
        );

        // Opted in: they are offered.
        let (exposed, exposed_client, exposed_changed) = tool_names(
            McpServer::in_process(product(), Arc::clone(&backend))
                .tools(groups)
                .expose_mcp_client_tools(true),
        )
        .await;
        assert!(exposed.iter().any(|n| n == "mcp.test.echo"), "{exposed:?}");

        // A change to the client tools reaches the client that sees them...
        let host = f.host.clone();
        tokio::task::spawn_blocking(move || {
            invoke(&host, "mcp.test.toggle", json!({}), cli()).unwrap()
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(20), exposed_changed.notified())
            .await
            .expect("tools/list_changed");
        let after: Vec<String> = exposed_client
            .list_all_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(after.iter().any(|n| n == "mcp.test.extra"), "{after:?}");

        // ...but not the one that doesn't.
        assert!(
            tokio::time::timeout(Duration::from_millis(500), changed.notified())
                .await
                .is_err(),
            "no list_changed for hidden tools"
        );

        // Any offered change is announced: a runtime action outside mcp.*.
        f.host
            .registry()
            .register_runtime(
                ActionSpec {
                    id: windlass_core::action::ActionId::new("plugin.hello").unwrap(),
                    title: "Hello".into(),
                    description: String::new(),
                    side_effect: SideEffect::Read,
                    long_running: false,
                    input_schema: json!({"type": "object"}),
                    output_schema: json!({}),
                },
                Arc::new(|_cx, _input| futures::FutureExt::boxed(async { Ok(json!({})) })),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), changed.notified())
            .await
            .expect("tools/list_changed for plugin.hello");

        drop(client);
        drop(exposed_client);
        tokio::task::spawn_blocking(move || drop(f)).await.unwrap();
    }
}
