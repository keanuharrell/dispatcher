//! `mcp.servers`, `mcp.reload` and `mcp.server_tools`.

use std::time::Duration;

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{McpClients, ServerStatus, ToolInfo};

/// Longest `wait_ms` honoured.
const MAX_WAIT: Duration = Duration::from_secs(60);

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServersInput {
    /// Wait up to this many milliseconds (max 60000) for servers that are
    /// still connecting.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct McpServersOutput {
    /// The config file, `<config dir>/dispatcher/mcp.toml` by default.
    pub config_path: Option<String>,
    pub servers: Vec<ServerStatus>,
}

async fn servers_output(clients: &McpClients, wait_ms: Option<u64>) -> McpServersOutput {
    if let Some(ms) = wait_ms {
        clients
            .wait_settled(Duration::from_millis(ms).min(MAX_WAIT))
            .await;
    }
    McpServersOutput {
        config_path: clients
            .options()
            .config_path
            .as_ref()
            .map(|p| p.display().to_string()),
        servers: clients.statuses(),
    }
}

/// `mcp.servers`: the configured MCP servers and their state.
#[derive(Debug)]
pub struct McpServersAction;

impl Action for McpServersAction {
    const ID: &'static str = "mcp.servers";
    const TITLE: &'static str = "List MCP Servers";
    const DESCRIPTION: &'static str = "Lists the external MCP servers from mcp.toml with their kind \
        (stdio or http), status (disabled, connecting, ready, failed, with the error), tool count \
        and action prefix. Their tools are the actions mcp.<server>.<tool>.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = McpServersInput;
    type Output = McpServersOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: McpServersInput,
    ) -> BoxFuture<'static, Result<McpServersOutput, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            Ok(servers_output(&clients, input.wait_ms).await)
        }
        .boxed()
    }
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpReloadInput {
    /// Wait up to this many milliseconds (max 60000) for the servers to
    /// connect before answering.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// `mcp.reload`: re-read `mcp.toml` and reconnect every server.
#[derive(Debug)]
pub struct McpReloadAction;

impl Action for McpReloadAction {
    const ID: &'static str = "mcp.reload";
    const TITLE: &'static str = "Reload MCP Servers";
    const DESCRIPTION: &'static str = "Re-reads mcp.toml, disconnects every external MCP server \
        (stopping stdio servers) and connects again. Returns the servers' state.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = McpReloadInput;
    type Output = McpServersOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: McpReloadInput,
    ) -> BoxFuture<'static, Result<McpServersOutput, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            clients.reload().await;
            Ok(servers_output(&clients, input.wait_ms).await)
        }
        .boxed()
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpServerToolsInput {
    /// The server's name in mcp.toml (or its action segment).
    pub server: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct McpServerToolsOutput {
    /// The server's name in mcp.toml.
    pub server: String,
    pub tools: Vec<ToolInfo>,
}

/// `mcp.server_tools`: one server's tools and their action ids.
#[derive(Debug)]
pub struct McpServerToolsAction;

impl Action for McpServerToolsAction {
    const ID: &'static str = "mcp.server_tools";
    const TITLE: &'static str = "List an MCP Server's Tools";
    const DESCRIPTION: &'static str = "Lists the tools an external MCP server registered: each \
        tool's name on the server, its action id (mcp.<server>.<tool>) and side effect.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = McpServerToolsInput;
    type Output = McpServerToolsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: McpServerToolsInput,
    ) -> BoxFuture<'static, Result<McpServerToolsOutput, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            let (server, tools) = clients.tools(&input.server).ok_or_else(|| {
                let known: Vec<String> = clients.statuses().into_iter().map(|s| s.name).collect();
                ActionError::not_found(format!("no MCP server named {:?}", input.server))
                    .with_details(serde_json::json!({ "servers": known }))
            })?;
            Ok(McpServerToolsOutput { server, tools })
        }
        .boxed()
    }
}
