//! Dispatcher as an MCP client: an embedded host connects to the test
//! server (`dispatcher-mcp-test-server`, over stdio, or in-process over
//! streamable HTTP) and serves its tools as `mcp.test.*` actions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dispatcher_core::action::{
    ActionError, Caller, CancellationToken, ErrorCode, InteractivePolicy, Invocation, SideEffect,
};
use dispatcher_core::events::Event;
use dispatcher_core::secrets::MemorySecretStore;
use dispatcher_host::{ApprovalMode, Host};
use dispatcher_mcp::DispatcherMcpServer;
use dispatcher_mcp::client::{McpClientOptions, secret_key};
use futures::executor::block_on;
use serde_json::{Value, json};

const TEST_SERVER: &str = env!("CARGO_BIN_EXE_dispatcher-mcp-test-server");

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
        ..McpClientOptions::with_config(path)
    }
}

fn host_with(config: &str, approvals: ApprovalMode) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    std::fs::write(&path, config).unwrap();
    let secrets = MemorySecretStore::new().with(secret_key("test_token"), "s3cret");
    let host = Host::builder()
        .secret_store(Arc::new(secrets))
        .policy(InteractivePolicy::new())
        .approvals(approvals)
        .agent(false)
        .http(false)
        .worker_threads(2)
        .mcp_client_options(options(&path))
        .build()
        .unwrap();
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
    assert_eq!(status["server_info"], "dispatcher-test-server 0.0.1");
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
    let cancel = CancellationToken::new();
    let call = f.host.invoke(
        Invocation::new(
            "mcp.test.slow",
            json!({"ms": 30_000, "marker": marker}),
            cli(),
        )
        .with_cancel(cancel.clone()),
    );
    std::thread::sleep(Duration::from_millis(300));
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
command = "/nonexistent/dispatcher-test-server"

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
    invoke(&f.host, "workspace.list", json!({}), cli()).unwrap();

    let broken = wait_status(&f.host, "broken", "failed");
    assert!(
        broken["error"].as_str().unwrap().contains("cannot start"),
        "{broken}"
    );
    let nosecret = wait_status(&f.host, "nosecret", "failed");
    let error = nosecret["error"].as_str().unwrap();
    assert!(error.contains("secrets/missing"), "{error}");
    assert!(error.contains("DISPATCHER_SECRET_MISSING"), "{error}");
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
        .block_on(dispatcher_mcp::client::shutdown(f.host.registry()));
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

#[test]
fn embedded_hosts_have_no_mcp_clients_by_default() {
    let host = Host::builder()
        .memory_secrets()
        .policy(InteractivePolicy::new())
        .agent(false)
        .build()
        .unwrap();
    assert!(host.registry().spec("mcp.servers").is_none());
}

// ---- streamable HTTP ----

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_server_with_secret_header() {
    use axum::extract::Request;
    use axum::http::StatusCode;
    use axum::middleware::{self, Next};
    use axum::response::{IntoResponse, Response};
    use dispatcher_mcp::test_server::TestServer;
    use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService,
    };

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

// ---- Dispatcher's own MCP server ----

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
        server: DispatcherMcpServer,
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
        let backend: Arc<dyn dispatcher_protocol::Backend> = Arc::new(f.host.clone());

        // Default: no proxy of the client tools, but the management actions.
        let (names, client, changed) =
            tool_names(DispatcherMcpServer::in_process(Arc::clone(&backend))).await;
        assert!(names.iter().any(|n| n == "mcp.servers"), "{names:?}");
        assert!(
            !names.iter().any(|n| n.starts_with("mcp.test.")),
            "{names:?}"
        );
        // Listing inspector actions stay; the ones that reach the external
        // server's tools, resources and prompts are hidden too...
        for listed in ["mcp.inspect", "mcp.server_tools"] {
            assert!(names.iter().any(|n| n == listed), "{names:?}");
        }
        for passthrough in ["mcp.call", "mcp.read_resource", "mcp.get_prompt"] {
            assert!(!names.iter().any(|n| n == passthrough), "{names:?}");
        }
        // ...and refused when called anyway.
        let refused = client
            .call_tool(
                rmcp::model::CallToolRequestParams::new("mcp.call").with_arguments(
                    json!({"server": "test", "tool": "echo", "arguments": {"text": "x"}})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await;
        assert!(refused.is_err(), "{refused:?}");

        // Opted in: they are offered.
        let (exposed, exposed_client, exposed_changed) = tool_names(
            DispatcherMcpServer::in_process(Arc::clone(&backend)).expose_mcp_client_tools(true),
        )
        .await;
        assert!(exposed.iter().any(|n| n == "mcp.test.echo"), "{exposed:?}");
        for passthrough in ["mcp.call", "mcp.read_resource", "mcp.get_prompt"] {
            assert!(exposed.iter().any(|n| n == passthrough), "{exposed:?}");
        }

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
                dispatcher_core::action::ActionSpec {
                    id: dispatcher_core::action::ActionId::new("plugin.hello").unwrap(),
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

#[test]
fn inspector_lists_everything_and_talks_to_the_server() {
    let f = host(&stdio_entry("test"));
    wait_status(&f.host, "test", "ready");

    let out = invoke(&f.host, "mcp.inspect", json!({"server": "test"}), cli()).unwrap();
    assert_eq!(out["server"]["status"], "ready");
    assert_eq!(out["server_info"]["name"], "dispatcher-test-server");
    assert!(out["protocol_version"].as_str().is_some());
    assert!(out["capabilities"]["tools"].is_object());
    assert!(out["capabilities"]["resources"].is_object());
    let tools = out["tools"].as_array().unwrap();
    let echo = tools
        .iter()
        .find(|t| t["definition"]["name"] == "echo")
        .unwrap();
    assert_eq!(echo["action"], "mcp.test.echo");
    assert_eq!(echo["side_effect"], "read");
    assert_eq!(
        echo["definition"]["inputSchema"]["required"],
        json!(["text"])
    );
    // A tool Dispatcher couldn't register still shows, without an action.
    let weird = tools
        .iter()
        .find(|t| t["definition"]["name"] == "weird")
        .unwrap();
    assert_eq!(weird["action"], Value::Null);
    assert_eq!(out["resources"][0]["uri"], "test://greeting");
    assert_eq!(out["prompts"][0]["name"], "greet");
    assert_eq!(out["prompts"][0]["arguments"][0]["name"], "name");
    assert_eq!(out["errors"], json!([]));

    // Calls show the JSON-RPC request and the raw result.
    let call = invoke(
        &f.host,
        "mcp.call",
        json!({"server": "test", "tool": "add", "arguments": {"a": 2, "b": 3}}),
        cli(),
    )
    .unwrap();
    assert_eq!(call["request"]["jsonrpc"], "2.0");
    assert_eq!(call["request"]["method"], "tools/call");
    assert_eq!(call["request"]["params"]["name"], "add");
    assert_eq!(
        call["request"]["params"]["arguments"],
        json!({"a": 2, "b": 3})
    );
    assert_eq!(call["response"]["structuredContent"]["sum"], 5.0);
    assert_eq!(call["is_error"], false);
    assert!(call["duration_ms"].is_u64());

    // A tool error is a result, not an action error.
    let failed = invoke(
        &f.host,
        "mcp.call",
        json!({"server": "test", "tool": "fail"}),
        cli(),
    )
    .unwrap();
    assert_eq!(failed["is_error"], true);
    assert_eq!(
        failed["response"]["content"][0]["text"],
        "it failed on purpose"
    );

    // Unknown tools are JSON-RPC errors.
    let err = invoke(
        &f.host,
        "mcp.call",
        json!({"server": "test", "tool": "nope"}),
        cli(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert!(err.details.unwrap()["jsonrpc_error"]["code"].is_i64());

    let read = invoke(
        &f.host,
        "mcp.read_resource",
        json!({"server": "test", "uri": "test://greeting"}),
        cli(),
    )
    .unwrap();
    assert_eq!(read["request"]["method"], "resources/read");
    assert_eq!(read["response"]["contents"][0]["text"], "hello");

    let prompt = invoke(
        &f.host,
        "mcp.get_prompt",
        json!({"server": "test", "name": "greet", "arguments": {"name": "Ada"}}),
        cli(),
    )
    .unwrap();
    assert_eq!(
        prompt["response"]["messages"][0]["content"]["text"],
        "Say hello to Ada."
    );

    // The inspector's calls are external: agents need approval.
    let err = invoke(
        &f.host,
        "mcp.call",
        json!({"server": "test", "tool": "echo", "arguments": {"text": "x"}}),
        agent(),
    )
    .unwrap_err();
    assert!(matches!(
        err.code,
        ErrorCode::Denied | ErrorCode::ApprovalRequired
    ));

    let err = invoke(&f.host, "mcp.inspect", json!({"server": "missing"}), cli()).unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[test]
fn inspector_reports_servers_that_are_not_connected() {
    let f = host("[servers.off]\ncommand = \"/nonexistent/dispatcher-test\"\nenabled = false\n");
    let err = invoke(
        &f.host,
        "mcp.inspect",
        json!({"server": "off", "wait_ms": 0}),
        cli(),
    )
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert!(
        err.message.contains("not connected (disabled"),
        "{}",
        err.message
    );
    assert_eq!(err.details.unwrap()["status"], "disabled");
}
