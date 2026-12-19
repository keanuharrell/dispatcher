//! An rmcp client talking to [`McpServer`] over an in-memory
//! duplex pipe, against an embedded host on a temp copy of the fixture
//! workspace.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use dispatcher_core::action::{ActionSpec, ApprovalPolicy, Caller, Decision, SideEffect};
use dispatcher_host::Host;
use dispatcher_mcp::McpServer;
use dispatcher_mcp::dispatcher::{ToolGroups, product};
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
    connect_with(ToolGroups::default()).await
}

async fn connect_with(
    groups: ToolGroups,
) -> (RunningService<RoleClient, ClientConfig>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic");
    copy_dir(&fixture, &dir.path().join("ws"));

    let host = Host::builder()
        .memory_secrets()
        .policy(ReadOnlyWithoutResponder)
        .build()
        .unwrap();
    let server = McpServer::in_process(product(), Arc::new(host)).tools(groups);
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
            .ends_with("Needs the user's approval.")
    );
    assert!(tools.iter().all(|t| t.output_schema.is_none()));
    let get = tools.iter().find(|t| t.name == "response.get").unwrap();
    assert!(get.input_schema["properties"].get("offset").is_some());
    assert!(
        get.input_schema["properties"]
            .get("reveal_secrets")
            .is_none(),
        "UI only"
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
    // The output once, as compact JSON text: what every client reads.
    assert!(opened.structured_content.is_none());
    assert!(!text(&opened).contains('\n'), "compact");
    let parsed: Value = serde_json::from_str(&text(&opened)).unwrap();
    assert_eq!(parsed["workspace"]["name"], "Basic API");
    assert!(parsed["tree"].is_array());

    let got = client
        .peer()
        .call_tool(call("request.get", json!({ "id": "health" })))
        .await
        .unwrap();
    assert_eq!(got.is_error, Some(false), "{}", text(&got));
    let got: Value = serde_json::from_str(&text(&got)).unwrap();
    assert_eq!(got["request"]["name"], "Health");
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

/// The tools an agent loads by default, and what they cost it.
const DEFAULT_TOOLS: &[&str] = &[
    "request.create",
    "request.from_curl",
    "request.get",
    "request.send",
    "request.update",
    "response.get",
    "workspace.list",
    "workspace.open",
];

/// The budget for the default `tools/list` result, in bytes of compact
/// JSON (about 4 KB of tokens). Raise it only for a tool that earns it.
const DEFAULT_TOOLS_BUDGET: usize = 16 * 1024;

#[tokio::test(flavor = "multi_thread")]
async fn the_default_tool_list_is_small() {
    let (client, _dir) = connect().await;
    let list = client.peer().list_tools(None).await.unwrap();
    let mut names: Vec<&str> = list.tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(names, DEFAULT_TOOLS);

    let size = serde_json::to_string(&list).unwrap().len();
    eprintln!("default tools/list: {} tools, {size} bytes", names.len());
    assert!(
        size <= DEFAULT_TOOLS_BUDGET,
        "the default tools/list is {size} bytes, over the {DEFAULT_TOOLS_BUDGET}-byte budget"
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn groups_add_tools_but_never_unusable_ones() {
    let (client, _dir) = connect_with(ToolGroups::ALL).await;
    let tools = client.peer().list_tools(None).await.unwrap().tools;
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    for name in [
        "request.delete",
        "import.curl",
        "import.har",
        "browser.status",
    ] {
        assert!(names.contains(&name), "{name} with all: {names:?}");
    }
    for name in &names {
        assert!(
            !name.ends_with(".allow")
                && !name.starts_with("browser.host.install")
                && !name.starts_with("browser.host.uninstall")
                && !name.starts_with("secret.")
                && !name.starts_with("approval.")
                && !name.starts_with("agent."),
            "{name} can never succeed for an MCP client"
        );
    }
    client.cancel().await.unwrap();

    let (client, _dir) = connect_with("core,browser".parse().unwrap()).await;
    let names: Vec<String> = client
        .peer()
        .list_tools(None)
        .await
        .unwrap()
        .tools
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect();
    assert!(names.iter().any(|n| n == "browser.status"), "{names:?}");
    assert!(!names.iter().any(|n| n == "request.delete"), "{names:?}");
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn tools_outside_the_groups_cannot_be_called() {
    let (client, _dir) = connect().await;
    for name in ["request.delete", "browser.status", "browser.cookies.allow"] {
        let error = client
            .peer()
            .call_tool(call(name, json!({})))
            .await
            .expect_err(name);
        assert!(
            error.to_string().contains("unknown tool"),
            "{name}: {error}"
        );
    }
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn instructions_carry_the_workflow() {
    let (client, _dir) = connect().await;
    let info = client.peer().peer_info().unwrap();
    let instructions = info.instructions.as_deref().unwrap();
    assert!(instructions.contains("request.send"), "{instructions}");
    assert!(instructions.contains("--tools"), "{instructions}");
    assert!(instructions.len() < 1500, "{} bytes", instructions.len());
    client.cancel().await.unwrap();
}
