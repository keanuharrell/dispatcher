//! Snapshots of what `dispatch mcp` shows a client: the tool names in each
//! `--tools` group, the full `tools/list` with every group, the server info
//! and instructions, and where the MCP client config lives. They pin the
//! behavior Dispatcher must keep while the crate becomes product-neutral
//! (docs/plans/windlass.md, W1-C).
//!
//! `tools/list` with every group is compared with
//! `tests/snapshots/tools-all.json`; after an intended change (an action's
//! description or schema), regenerate it with
//! `UPDATE_SNAPSHOTS=1 cargo test -p dispatcher-mcp --test snapshot`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dispatcher_host::Host;
use dispatcher_mcp::McpServer;
use dispatcher_mcp::client::McpClientOptions;
use dispatcher_mcp::dispatcher::{ToolGroups, product};
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation, Tool};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;

/// A host with every default module, MCP clients on (with an empty
/// `mcp.toml`, so only the management actions), and no user config read.
fn host(dir: &Path) -> Host {
    Host::builder()
        .memory_secrets()
        .browser_config(dir.join("browser.toml"))
        .agent_browsing(false)
        .mcp_client_options(McpClientOptions::with_config(
            &product(),
            dir.join("mcp.toml"),
        ))
        .build()
        .unwrap()
}

async fn connect(server: McpServer) -> RunningService<RoleClient, ClientConfig> {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("snapshot-client", "1.0"),
    )
    .serve(client_io)
    .await
    .unwrap()
}

async fn tools(groups: ToolGroups) -> Vec<Tool> {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path());
    let client = connect(McpServer::in_process(product(), Arc::new(host)).tools(groups)).await;
    let tools = client.peer().list_tools(None).await.unwrap().tools;
    client.cancel().await.unwrap();
    tools
}

async fn names(groups: &str) -> Vec<String> {
    let groups: ToolGroups = groups.parse().unwrap();
    let mut names: Vec<String> = tools(groups)
        .await
        .into_iter()
        .map(|t| t.name.into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread")]
async fn tool_names_per_group() {
    assert_eq!(
        names("core").await,
        [
            "request.create",
            "request.from_curl",
            "request.get",
            "request.send",
            "request.update",
            "response.get",
            "workspace.list",
            "workspace.open",
        ]
    );
    assert_eq!(names("extra").await, EXTRA);
    assert_eq!(names("browser").await, BROWSER);
    assert_eq!(names("mcp-servers").await, MCP_SERVERS);

    let mut all: Vec<String> = names("core").await;
    all.extend(EXTRA.iter().map(|s| (*s).to_owned()));
    all.extend(BROWSER.iter().map(|s| (*s).to_owned()));
    all.extend(MCP_SERVERS.iter().map(|s| (*s).to_owned()));
    all.sort();
    assert_eq!(names("all").await, all);
    assert_eq!(names("core,extra,browser,mcp-servers").await, all);
}

const EXTRA: &[&str] = &[
    "capture.clear",
    "capture.list",
    "environment.get",
    "environment.update",
    "export.http",
    "import.curl",
    "import.har",
    "import.http",
    "network.diagnose",
    "policy.rules",
    "policy.test",
    "request.delete",
    "request.from_inline",
    "request.to_curl",
    "transport.list",
    "workspace.create",
];
const BROWSER: &[&str] = &[
    "browser.agents.revoke",
    "browser.capture.clear",
    "browser.capture.groups",
    "browser.capture.import",
    "browser.capture.save",
    "browser.capture.start",
    "browser.capture.stop",
    "browser.cookies.list",
    "browser.cookies.revoke",
    "browser.cookies.sync",
    "browser.domains",
    "browser.host.status",
    "browser.impersonate.revoke",
    "browser.in_page.revoke",
    "browser.page_auth.revoke",
    "browser.status",
];
const MCP_SERVERS: &[&str] = &["mcp.reload", "mcp.server_tools", "mcp.servers"];

#[tokio::test(flavor = "multi_thread")]
async fn full_tool_list_with_every_group() {
    let tools = serde_json::to_value(tools(ToolGroups::ALL).await).unwrap();
    // Keys sorted: `serde_json/preserve_order`, which some workspace crate
    // turns on in `cargo test --workspace`, would otherwise reorder them.
    let mut actual = serde_json::to_string_pretty(&sorted(tools)).unwrap();
    actual.push('\n');
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/tools-all.json");
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    assert!(
        actual == expected,
        "tools/list changed; if intended, run with UPDATE_SNAPSHOTS=1\n--- actual ---\n{actual}"
    );
}

/// `value` with every object's keys in sorted order.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            Value::Object(entries.into_iter().map(|(k, v)| (k, sorted(v))).collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn server_info_and_instructions() {
    let dir = tempfile::tempdir().unwrap();
    let host = host(dir.path());
    let client = connect(McpServer::in_process(product(), Arc::new(host))).await;
    let info = client.peer().peer_info().unwrap().clone();
    let server = info.server_info.clone().unwrap();
    client.cancel().await.unwrap();

    assert_eq!(server.name, "dispatcher");
    assert_eq!(server.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(server.title.as_deref(), Some("Dispatcher"));
    assert_eq!(info.instructions.as_deref(), Some(INSTRUCTIONS));
    let capabilities = serde_json::to_value(&info.capabilities).unwrap();
    assert_eq!(
        capabilities,
        serde_json::json!({ "tools": { "listChanged": true } })
    );
}

const INSTRUCTIONS: &str = "Dispatcher sends HTTP requests for you and keeps saved ones as TOML files in a \
workspace (a directory with dispatcher.toml). To test an API, call request.send once per request: with `request` \
({method, url, headers?, body?}, sent without saving) or with `id` (a saved request; workspace.open returns the \
tree of ids). It returns status, headers and the body (first 32 KiB; when `body_truncated`, page with \
response.get and `offset`). {{variables}} in requests come from `vars`, the environment (`env`) and keychain \
secrets, whose values you never see. Save requests with request.from_curl, or request.create (name, method, \
url) then request.update (headers, query, body); request.create picks the id, so use the one it returns. Writes and sends wait for the user's approval in the Dispatcher app or `dispatch approvals \
watch`; a denied or unanswered approval is a tool error, so ask the user. More tools (imports, browser bridge, \
MCP servers) are opt-in: `dispatch mcp --tools core,extra,browser,mcp-servers` or `--tools all`.";

#[test]
fn group_names_parse_and_print() {
    assert_eq!(ToolGroups::default().to_string(), "core");
    assert_eq!(ToolGroups::ALL.to_string(), "all");
    assert_eq!(
        "mcp-servers,core"
            .parse::<ToolGroups>()
            .unwrap()
            .to_string(),
        "core,mcp-servers"
    );
    assert_eq!(
        "extra,browser".parse::<ToolGroups>().unwrap().to_string(),
        "extra,browser"
    );
    assert_eq!(
        "nope".parse::<ToolGroups>().unwrap_err(),
        "unknown tool group \"nope\"; expected a comma-separated list of core, extra, browser, mcp-servers, or all"
    );
    assert_eq!(
        " , ".parse::<ToolGroups>().unwrap_err(),
        "no tool group given; expected e.g. core,browser or all"
    );
}

/// `$DISPATCHER_MCP_CONFIG` if set (the CLI tests cover that case), else
/// `<config dir>/dispatcher/mcp.toml`.
#[test]
fn client_config_path() {
    let expected = match std::env::var_os("DISPATCHER_MCP_CONFIG").filter(|p| !p.is_empty()) {
        Some(path) => Some(PathBuf::from(path)),
        None => dirs::config_dir().map(|d| d.join("dispatcher").join("mcp.toml")),
    };
    assert_eq!(dispatcher_mcp::dispatcher::default_config_path(), expected);
    assert_eq!(
        dispatcher_mcp::dispatcher::CONFIG_PATH_ENV,
        "DISPATCHER_MCP_CONFIG"
    );
}
