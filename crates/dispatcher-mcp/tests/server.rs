//! An rmcp client talking to [`DispatcherMcpServer`] over an in-memory
//! duplex pipe, against an embedded host on a temp copy of the fixture
//! workspace.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use dispatcher_core::action::{ActionSpec, ApprovalPolicy, Caller, Decision, SideEffect};
use dispatcher_host::Host;
use dispatcher_mcp::DispatcherMcpServer;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};

/// Reads are allowed; anything else needs an approval nobody can give,
/// like the M2 interactive policy in a host without a responder.
struct ReadOnlyWithoutResponder;

impl ApprovalPolicy for ReadOnlyWithoutResponder {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        match (caller, spec.side_effect) {
            (Caller::Mcp { .. }, SideEffect::Read) => Decision::Allow,
            (Caller::Mcp { client }, _) => Decision::Ask(format!(
                "{client} wants to run {}; approval required, but nobody can answer",
                spec.id
            )),
            _ => Decision::Deny("only MCP callers in this test".into()),
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

async fn connect() -> (RunningService<RoleClient, ClientConfig>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic");
    copy_dir(&fixture, &dir.path().join("ws"));

    let host = Host::builder()
        .memory_secrets()
        .policy(ReadOnlyWithoutResponder)
        .build()
        .unwrap();
    let server = DispatcherMcpServer::in_process(Arc::new(host));
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    let info = ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("test-client", "1.0"),
    );
    let client = info.serve(client_io).await.unwrap();
    (client, dir)
}

fn call(name: &str, args: Value) -> CallToolRequestParams {
    let Value::Object(args) = args else {
        panic!("arguments must be an object")
    };
    CallToolRequestParams::new(name.to_owned()).with_arguments(args)
}

fn text(result: &CallToolResult) -> String {
    let block = serde_json::to_value(&result.content[0]).unwrap();
    block["text"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn lists_tools_with_schemas_and_annotations() {
    let (client, _dir) = connect().await;
    let tools = client.peer().list_tools(None).await.unwrap().tools;

    let open = tools
        .iter()
        .find(|t| t.name == "workspace.open")
        .expect("workspace.open is a tool");
    assert_eq!(open.input_schema.get("type"), Some(&json!("object")));
    assert!(open.input_schema["properties"].get("path").is_some());
    assert_eq!(
        open.annotations.as_ref().unwrap().read_only_hint,
        Some(true)
    );

    let send = tools.iter().find(|t| t.name == "request.send").unwrap();
    assert_eq!(
        send.annotations.as_ref().unwrap().open_world_hint,
        Some(true)
    );
    assert!(
        send.description
            .as_deref()
            .unwrap()
            .contains("requires user approval")
    );

    assert!(
        tools
            .iter()
            .all(|t| !t.name.starts_with("approval.") && !t.name.starts_with("agent.")),
        "excluded actions are absent"
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn opens_a_workspace_and_reads_a_request() {
    let (client, dir) = connect().await;
    let root = dir.path().join("ws");

    let opened = client
        .peer()
        .call_tool(call("workspace.open", json!({ "path": root })))
        .await
        .unwrap();
    assert_eq!(opened.is_error, Some(false), "{}", text(&opened));
    let structured = opened.structured_content.clone().unwrap();
    assert_eq!(structured["workspace"]["name"], "Basic API");
    // The same output as pretty JSON text, for clients that only read text.
    let parsed: Value = serde_json::from_str(&text(&opened)).unwrap();
    assert_eq!(parsed, structured);

    let got = client
        .peer()
        .call_tool(call("request.get", json!({ "id": "health" })))
        .await
        .unwrap();
    assert_eq!(got.is_error, Some(false), "{}", text(&got));
    assert_eq!(got.structured_content.unwrap()["request"]["name"], "Health");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_without_approval_is_a_tool_error() {
    let (client, dir) = connect().await;
    client
        .peer()
        .call_tool(call(
            "workspace.open",
            json!({ "path": dir.path().join("ws") }),
        ))
        .await
        .unwrap();

    let created = client
        .peer()
        .call_tool(call("request.create", json!({ "name": "New one" })))
        .await
        .unwrap();
    assert_eq!(created.is_error, Some(true));
    let message = text(&created);
    assert!(message.contains("approval"), "{message}");
    assert!(
        message.contains("test-client"),
        "the caller is the MCP client: {message}"
    );
    assert!(!dir.path().join("ws/requests/new-one.toml").exists());
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_input_is_a_readable_tool_error() {
    let (client, _dir) = connect().await;
    let result = client
        .peer()
        .call_tool(call("workspace.open", json!({})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).starts_with("invalid_input:"),
        "{}",
        text(&result)
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_and_excluded_tools_are_protocol_errors() {
    let (client, _dir) = connect().await;
    for name in ["nope.nothing", "approval.respond", "agent.run"] {
        let error = client
            .peer()
            .call_tool(call(name, json!({})))
            .await
            .expect_err(name);
        let rendered = error.to_string();
        assert!(rendered.contains("unknown tool"), "{name}: {rendered}");
    }
    client.cancel().await.unwrap();
}
