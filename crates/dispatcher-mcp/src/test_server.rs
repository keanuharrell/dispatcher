//! A tiny MCP server for the client tests (feature `test-server`). The
//! `dispatcher-mcp-test-server` binary serves it over stdio; HTTP tests serve
//! it in-process.
//!
//! Tools:
//! - `echo {text}` → the text.
//! - `add {a, b}` → structured `{sum}`.
//! - `fail {}` → `isError: true`, "it failed on purpose".
//! - `slow {ms, marker?}` → sleeps; if the call is cancelled first, writes
//!   `cancelled` to the `marker` file.
//! - `env {name}` → the value of an environment variable.
//! - `toggle {}` → adds (or removes) the `extra` tool and sends
//!   `notifications/tools/list_changed`.
//! - `crash {}` → exits the process.
//! - `Get-User.Info {}` → "info" (name sanitization).
//! - `untyped {}` → its inputSchema has no `type` (coerced to object).
//! - `weird` → its inputSchema root is a string schema (skipped).
//!
//! Resources: `test://greeting` (text). Prompts: `greet {name}`.

#![allow(missing_docs)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResponse, GetPromptResult, Implementation, JsonObject, ListPromptsResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, Prompt, PromptArgument,
    PromptMessage, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Resource,
    ResourceContents, Role, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Value, json};

/// The test server. Cheap to clone; clones share the `extra` toggle.
#[derive(Debug, Clone, Default)]
pub struct TestServer {
    extra: Arc<AtomicBool>,
}

fn schema(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}

fn tool(name: &str, description: &str, input: Value) -> Tool {
    Tool::new(name.to_owned(), description.to_owned(), schema(input))
}

fn text(value: impl Into<String>) -> CallToolResponse {
    CallToolResult::success(vec![ContentBlock::text(value)]).into()
}

impl TestServer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tools(&self) -> Vec<Tool> {
        let empty = || json!({"type": "object", "properties": {}});
        let mut tools = vec![
            tool(
                "echo",
                "Echoes the text.",
                json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}),
            ),
            tool(
                "add",
                "Adds two numbers.",
                json!({"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}, "required": ["a", "b"]}),
            ),
            tool("fail", "Always fails.", empty()),
            tool(
                "slow",
                "Sleeps.",
                json!({"type": "object", "properties": {"ms": {"type": "integer"}, "marker": {"type": "string"}}, "required": ["ms"]}),
            ),
            tool(
                "env",
                "Reads an environment variable.",
                json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
            ),
            tool("toggle", "Adds or removes the extra tool.", empty()),
            tool("crash", "Exits the server process.", empty()),
            tool("Get-User.Info", "A name that needs sanitizing.", empty()),
            tool(
                "untyped",
                "No type at the schema root.",
                json!({"properties": {}}),
            ),
            tool(
                "weird",
                "A non-object input schema.",
                json!({"type": "string"}),
            ),
        ];
        if self.extra.load(Ordering::SeqCst) {
            tools.push(tool("extra", "Appears after toggle.", empty()));
        }
        tools
    }
}

fn arg<'a>(request: &'a CallToolRequestParams, name: &str) -> Option<&'a Value> {
    request.arguments.as_ref().and_then(|a| a.get(name))
}

impl ServerHandler for TestServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_prompts()
                .enable_resources()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(Implementation::new("dispatcher-test-server", "0.0.1"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new("test://greeting", "greeting").with_description("A greeting."),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != "test://greeting" {
            return Err(ErrorData::resource_not_found(
                format!("no resource {}", request.uri),
                None,
            ));
        }
        Ok(ReadResourceResult::new(vec![ResourceContents::text("hello", request.uri)]).into())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
            "greet",
            Some("Greets someone."),
            Some(vec![PromptArgument::new("name").with_required(true)]),
        )]))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, ErrorData> {
        let name = request
            .arguments
            .as_ref()
            .and_then(|a| a.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("you");
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            format!("Say hello to {name}."),
        )])
        .into())
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        match request.name.as_ref() {
            "echo" => Ok(text(
                arg(&request, "text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            )),
            "add" => {
                let n = |k| arg(&request, k).and_then(Value::as_f64).unwrap_or(0.0);
                Ok(CallToolResult::structured(json!({"sum": n("a") + n("b")})).into())
            }
            "fail" => {
                Ok(CallToolResult::error(vec![ContentBlock::text("it failed on purpose")]).into())
            }
            "slow" => {
                let ms = arg(&request, "ms").and_then(Value::as_u64).unwrap_or(0);
                let marker = arg(&request, "marker")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(text("done")),
                    () = context.ct.cancelled() => {
                        if let Some(marker) = marker {
                            let _ = std::fs::write(marker, "cancelled");
                        }
                        Ok(text("cancelled"))
                    }
                }
            }
            "env" => {
                let name = arg(&request, "name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match std::env::var(name) {
                    Ok(value) => Ok(text(value)),
                    Err(_) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                        "{name} is not set"
                    ))])
                    .into()),
                }
            }
            "toggle" => {
                let now = !self.extra.fetch_xor(true, Ordering::SeqCst);
                let peer = context.peer.clone();
                // After the reply, like a real server reacting to a change.
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = peer.notify_tool_list_changed().await;
                });
                Ok(CallToolResult::structured(json!({"extra": now})).into())
            }
            "crash" => std::process::exit(3),
            "Get-User.Info" => Ok(text("info")),
            "untyped" => Ok(text("untyped")),
            "extra" if self.extra.load(Ordering::SeqCst) => Ok(text("extra")),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        }
    }
}
