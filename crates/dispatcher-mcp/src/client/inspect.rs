//! The MCP inspector (ARCHITECTURE.md §8d): look inside a connected server
//! and talk to it directly.
//!
//! - `mcp.inspect`: server info, negotiated protocol version, capabilities,
//!   instructions, and every tool (full schemas and annotations), resource,
//!   resource template and prompt, as the server sent them.
//! - `mcp.call`, `mcp.read_resource`, `mcp.get_prompt`: one request each,
//!   returned as the JSON-RPC request Dispatcher built and the raw result.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, GetPromptRequestParams, GetPromptResponse, JsonObject,
    ReadResourceRequestParams, ReadResourceResponse,
};
use rmcp::service::ServiceError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{McpClients, ServerStatus};

/// Longest `wait_ms` honoured.
const MAX_WAIT: Duration = Duration::from_secs(60);
/// `mcp.inspect` waits this long for a connecting server by default.
const DEFAULT_WAIT: Duration = Duration::from_secs(5);

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn service_error(what: &str, e: ServiceError) -> ActionError {
    match e {
        ServiceError::McpError(error) => {
            ActionError::failed(format!("{what}: {}", error.message)).with_details(json!({
                "jsonrpc_error": { "code": error.code.0, "message": error.message, "data": error.data }
            }))
        }
        ServiceError::TransportClosed | ServiceError::TransportSend(_) => {
            ActionError::transport(format!("{what}: the connection to the server is gone: {e}"))
        }
        other => ActionError::failed(format!("{what}: {other}")),
    }
}

fn to_value<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn arguments(value: Option<Value>) -> Result<Option<JsonObject>, ActionError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => Ok(Some(map)),
        Some(_) => Err(ActionError::invalid_input(
            "`arguments` must be a JSON object",
        )),
    }
}

// ------------------------------------------------------------------ inspect

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpInspectInput {
    /// The server's name in mcp.toml (or its action segment).
    pub server: String,
    /// Wait up to this many milliseconds (default 5000, max 60000) for a
    /// server that is still connecting.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// One tool as the server describes it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct InspectedTool {
    /// The tool's Dispatcher action id, if it is registered as one.
    pub action: Option<String>,
    /// `read`, `write` or `external`, if registered.
    pub side_effect: Option<String>,
    /// The tool definition as sent: name, title, description, inputSchema,
    /// outputSchema, annotations.
    pub definition: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct McpInspectOutput {
    pub server: ServerStatus,
    /// `name`, `version`, `title`, ... from `initialize`.
    pub server_info: Value,
    pub protocol_version: Option<String>,
    /// What the server said it supports.
    pub capabilities: Value,
    pub instructions: Option<String>,
    pub tools: Vec<InspectedTool>,
    /// `resources/list`, as sent (empty if not supported).
    pub resources: Vec<Value>,
    pub resource_templates: Vec<Value>,
    pub prompts: Vec<Value>,
    /// Listings that failed (`resources/list: ...`).
    pub errors: Vec<String>,
}

/// `mcp.inspect`.
#[derive(Debug)]
pub struct McpInspectAction;

impl Action for McpInspectAction {
    const ID: &'static str = "mcp.inspect";
    const TITLE: &'static str = "Inspect an MCP Server";
    const DESCRIPTION: &'static str = "Shows what a connected external MCP server offers: its \
        server info, protocol version, capabilities and instructions, every tool with its full \
        input and output schemas and annotations (and its Dispatcher action id), resources, \
        resource templates and prompts.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = McpInspectInput;
    type Output = McpInspectOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: McpInspectInput,
    ) -> BoxFuture<'static, Result<McpInspectOutput, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            let wait = input
                .wait_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_WAIT)
                .min(MAX_WAIT);
            clients.wait_settled(wait).await;
            let (status, peer) = clients.peer(&input.server)?;
            let info = peer.peer_info();
            let capabilities = info.as_ref().map(|i| i.capabilities.clone());
            let actions: HashMap<String, (String, String)> = clients
                .tools(&status.name)
                .map(|(_, tools)| {
                    tools
                        .into_iter()
                        .map(|t| (t.tool, (t.action, t.side_effect)))
                        .collect()
                })
                .unwrap_or_default();

            let mut errors = Vec::new();
            let tools = match peer.list_all_tools().await {
                Ok(tools) => tools
                    .iter()
                    .map(|t| {
                        let registered = actions.get(t.name.as_ref());
                        InspectedTool {
                            action: registered.map(|(a, _)| a.clone()),
                            side_effect: registered.map(|(_, s)| s.clone()),
                            definition: to_value(t),
                        }
                    })
                    .collect(),
                Err(e) => {
                    errors.push(format!("tools/list: {e}"));
                    Vec::new()
                }
            };
            let has_resources = capabilities.as_ref().is_some_and(|c| c.resources.is_some());
            let has_prompts = capabilities.as_ref().is_some_and(|c| c.prompts.is_some());
            let mut resources = Vec::new();
            let mut resource_templates = Vec::new();
            if has_resources {
                match peer.list_all_resources().await {
                    Ok(list) => resources = list.iter().map(to_value).collect(),
                    Err(e) => errors.push(format!("resources/list: {e}")),
                }
                match peer.list_all_resource_templates().await {
                    Ok(list) => resource_templates = list.iter().map(to_value).collect(),
                    Err(e) => errors.push(format!("resources/templates/list: {e}")),
                }
            }
            let mut prompts = Vec::new();
            if has_prompts {
                match peer.list_all_prompts().await {
                    Ok(list) => prompts = list.iter().map(to_value).collect(),
                    Err(e) => errors.push(format!("prompts/list: {e}")),
                }
            }
            Ok(McpInspectOutput {
                server: status,
                server_info: info
                    .as_ref()
                    .and_then(|i| i.server_info.as_ref())
                    .map(to_value)
                    .unwrap_or(Value::Null),
                protocol_version: info
                    .as_ref()
                    .map(|i| to_value(&i.protocol_version))
                    .and_then(|v| v.as_str().map(str::to_owned)),
                capabilities: capabilities.as_ref().map(to_value).unwrap_or(Value::Null),
                instructions: info.as_ref().and_then(|i| i.instructions.clone()),
                tools,
                resources,
                resource_templates,
                prompts,
                errors,
            })
        }
        .boxed()
    }
}

// ------------------------------------------------------------------ exchanges

/// One request and its raw result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct McpExchange {
    /// The server's name in mcp.toml.
    pub server: String,
    /// The JSON-RPC request as Dispatcher built it (`{jsonrpc, method,
    /// params}`; the client library assigns the id on the wire).
    pub request: Value,
    /// The raw `result` object.
    pub response: Value,
    /// `tools/call` only: the result's `isError`.
    pub is_error: bool,
    pub duration_ms: u64,
}

fn request(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpCallInput {
    pub server: String,
    /// The tool's name on the server (not the action id).
    pub tool: String,
    /// The tool's arguments, a JSON object.
    #[serde(default)]
    pub arguments: Option<Value>,
}

/// `mcp.call`.
#[derive(Debug)]
pub struct McpCallAction;

impl Action for McpCallAction {
    const ID: &'static str = "mcp.call";
    const TITLE: &'static str = "Call an MCP Tool (Inspector)";
    const DESCRIPTION: &'static str = "Calls a tool on an external MCP server by its name on the \
        server and returns the JSON-RPC tools/call request and the raw result (content, \
        structuredContent, isError), with the duration. A tool error is a result \
        (is_error: true), not an action error.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = McpCallInput;
    type Output = McpExchange;

    fn run(
        &self,
        cx: ActionContext,
        input: McpCallInput,
    ) -> BoxFuture<'static, Result<McpExchange, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            let (status, peer) = clients.peer(&input.server)?;
            let mut params = CallToolRequestParams::new(input.tool.clone());
            if let Some(args) = arguments(input.arguments)? {
                params = params.with_arguments(args);
            }
            let request = request("tools/call", to_value(&params));
            let started = Instant::now();
            let response = peer
                .call_tool_once(params)
                .await
                .map_err(|e| service_error("tools/call", e))?;
            let result = match response {
                CallToolResponse::Complete(result) => result,
                CallToolResponse::InputRequired(_) => {
                    return Err(ActionError::unsupported(
                        "the server asked for more input (MRTR), which the inspector doesn't support",
                    ));
                }
                _ => {
                    return Err(ActionError::unsupported(
                        "the server started a task, which the inspector doesn't support",
                    ));
                }
            };
            Ok(McpExchange {
                server: status.name,
                request,
                is_error: result.is_error.unwrap_or(false),
                response: to_value(&result),
                duration_ms: elapsed_ms(started),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpReadResourceInput {
    pub server: String,
    pub uri: String,
}

/// `mcp.read_resource`.
#[derive(Debug)]
pub struct McpReadResourceAction;

impl Action for McpReadResourceAction {
    const ID: &'static str = "mcp.read_resource";
    const TITLE: &'static str = "Read an MCP Resource (Inspector)";
    const DESCRIPTION: &'static str = "Reads a resource from an external MCP server \
        (resources/read) and returns the request and the raw result.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = McpReadResourceInput;
    type Output = McpExchange;

    fn run(
        &self,
        cx: ActionContext,
        input: McpReadResourceInput,
    ) -> BoxFuture<'static, Result<McpExchange, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            let (status, peer) = clients.peer(&input.server)?;
            let params = ReadResourceRequestParams::new(input.uri);
            let request = request("resources/read", to_value(&params));
            let started = Instant::now();
            let response = peer
                .read_resource_once(params)
                .await
                .map_err(|e| service_error("resources/read", e))?;
            let ReadResourceResponse::Complete(result) = response else {
                return Err(ActionError::unsupported(
                    "the server asked for more input (MRTR), which the inspector doesn't support",
                ));
            };
            Ok(McpExchange {
                server: status.name,
                request,
                response: to_value(&result),
                is_error: false,
                duration_ms: elapsed_ms(started),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct McpGetPromptInput {
    pub server: String,
    /// The prompt's name.
    pub name: String,
    /// The prompt's arguments, a JSON object of strings.
    #[serde(default)]
    pub arguments: Option<Value>,
}

/// `mcp.get_prompt`.
#[derive(Debug)]
pub struct McpGetPromptAction;

impl Action for McpGetPromptAction {
    const ID: &'static str = "mcp.get_prompt";
    const TITLE: &'static str = "Get an MCP Prompt (Inspector)";
    const DESCRIPTION: &'static str = "Gets a prompt from an external MCP server (prompts/get) \
        with the given arguments and returns the request and the raw result (its messages).";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = McpGetPromptInput;
    type Output = McpExchange;

    fn run(
        &self,
        cx: ActionContext,
        input: McpGetPromptInput,
    ) -> BoxFuture<'static, Result<McpExchange, ActionError>> {
        async move {
            let clients = cx.service::<McpClients>()?;
            let (status, peer) = clients.peer(&input.server)?;
            let mut params = GetPromptRequestParams::new(input.name);
            if let Some(args) = arguments(input.arguments)? {
                params = params.with_arguments(args);
            }
            let request = request("prompts/get", to_value(&params));
            let started = Instant::now();
            let response = peer
                .get_prompt_once(params)
                .await
                .map_err(|e| service_error("prompts/get", e))?;
            let GetPromptResponse::Complete(result) = response else {
                return Err(ActionError::unsupported(
                    "the server asked for more input (MRTR), which the inspector doesn't support",
                ));
            };
            Ok(McpExchange {
                server: status.name,
                request,
                response: to_value(&result),
                is_error: false,
                duration_ms: elapsed_ms(started),
            })
        }
        .boxed()
    }
}
