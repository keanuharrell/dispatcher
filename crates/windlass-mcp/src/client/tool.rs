//! An external MCP tool as an action: its spec and its handler.

use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, Tool};
use rmcp::service::ServiceError;
use rmcp::{Peer, RoleClient};
use serde_json::{Map, Value, json};
use windlass_core::action::{
    ActionContext, ActionError, ActionId, ActionSpec, ErasedHandler, SideEffect,
};

/// The spec for `tool` of server `server` (its name in `mcp.toml`), with
/// action id `mcp.<server_segment>.<tool_segment>`.
///
/// - Title: the tool's title (or its annotations' title), else its name.
/// - Description: prefixed with ``[MCP server `<server>`]``.
/// - Input schema: the tool's `inputSchema`. A root without `type` gets
///   `"type": "object"`; a root of another type is refused (`Err` with the
///   reason, so the caller can skip the tool with a warning).
/// - Output schema: `{}` (anything); MCP output schemas are optional and
///   results are passed through.
pub fn spec_for(
    server: &str,
    server_segment: &str,
    tool_segment: &str,
    tool: &Tool,
    side_effect: SideEffect,
) -> Result<ActionSpec, String> {
    let id =
        ActionId::new(format!("mcp.{server_segment}.{tool_segment}")).map_err(|e| e.to_string())?;
    let input_schema = object_schema(&tool.input_schema)?;
    let title = tool
        .title
        .clone()
        .or_else(|| tool.annotations.as_ref().and_then(|a| a.title.clone()))
        .unwrap_or_else(|| tool.name.to_string());
    let description = match tool.description.as_deref().map(str::trim) {
        Some(text) if !text.is_empty() => format!("[MCP server `{server}`] {text}"),
        _ => format!("[MCP server `{server}`] The `{}` tool.", tool.name),
    };
    Ok(ActionSpec {
        id,
        title,
        description,
        side_effect,
        long_running: false,
        input_schema,
        output_schema: json!({}),
    })
}

fn object_schema(schema: &Map<String, Value>) -> Result<Value, String> {
    let mut schema = schema.clone();
    match schema.get("type") {
        Some(Value::String(t)) if t == "object" => {}
        None => {
            schema.insert("type".into(), json!("object"));
        }
        Some(other) => {
            return Err(format!(
                "its inputSchema root is {other}, not an object schema"
            ));
        }
    }
    Ok(Value::Object(schema))
}

/// Calls one tool on a connected server.
pub struct ToolHandler {
    pub server: String,
    /// The tool's original name.
    pub tool: String,
    pub peer: Peer<RoleClient>,
    /// The product's display name, for errors about what it can't do.
    pub app: &'static str,
}

impl std::fmt::Debug for ToolHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolHandler")
            .field("server", &self.server)
            .field("tool", &self.tool)
            .finish_non_exhaustive()
    }
}

impl ErasedHandler for ToolHandler {
    fn call(
        &self,
        _cx: ActionContext,
        input: Value,
    ) -> BoxFuture<'static, Result<Value, ActionError>> {
        let peer = self.peer.clone();
        let server = self.server.clone();
        let tool = self.tool.clone();
        let app = self.app;
        async move {
            let arguments = match input {
                Value::Object(map) => map,
                // The registry validated against an object schema.
                _ => Map::new(),
            };
            let params = CallToolRequestParams::new(tool.clone()).with_arguments(arguments);
            // `call_tool_once` sends `notifications/cancelled` if this future
            // is dropped first, which is how the registry cancels.
            let response = peer
                .call_tool_once(params)
                .await
                .map_err(|e| call_error(&server, &tool, &e))?;
            match response {
                CallToolResponse::Complete(result) => result_to_output(&server, &tool, result),
                CallToolResponse::InputRequired(_) => Err(ActionError::unsupported(format!(
                    "MCP server `{server}` asked for more input to run `{tool}` \
                     (multi-round-trip requests), which {app} doesn't support yet"
                ))),
                CallToolResponse::Task(_) => Err(ActionError::unsupported(format!(
                    "MCP server `{server}` ran `{tool}` as a task, which {app} doesn't \
                     support yet"
                ))),
                _ => Err(ActionError::unsupported(format!(
                    "MCP server `{server}` answered `{tool}` with a result kind {app} \
                     doesn't support yet"
                ))),
            }
        }
        .boxed()
    }
}

fn call_error(server: &str, tool: &str, error: &ServiceError) -> ActionError {
    match error {
        ServiceError::McpError(data) => ActionError::failed(format!(
            "MCP server `{server}` rejected `{tool}`: {}",
            data.message
        ))
        .with_details(json!({ "mcp_code": data.code.0, "data": data.data })),
        other => ActionError::transport(format!(
            "MCP server `{server}` is unreachable while calling `{tool}`: {other}"
        )),
    }
}

/// A tool result as the action's output.
///
/// - `isError: true` → an `ActionError` with code `failed` (message: the
///   text blocks, details: the result), so agents see a tool error.
/// - `structuredContent` present → returned as is.
/// - Otherwise `{ "text": <text blocks joined by newlines>, "content":
///   [<content blocks>] }`.
pub fn result_to_output(
    server: &str,
    tool: &str,
    result: CallToolResult,
) -> Result<Value, ActionError> {
    let content: Vec<Value> = result
        .content
        .iter()
        .filter_map(|block| serde_json::to_value(block).ok())
        .collect();
    let text = content
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if result.is_error == Some(true) {
        let message = if text.is_empty() {
            format!("`{tool}` on MCP server `{server}` reported an error")
        } else {
            text.clone()
        };
        let mut details = json!({ "server": server, "tool": tool, "content": content });
        if let Some(structured) = result.structured_content {
            details["structured_content"] = structured;
        }
        return Err(ActionError::failed(message).with_details(details));
    }
    if let Some(structured) = result.structured_content {
        return Ok(structured);
    }
    Ok(json!({ "text": text, "content": content }))
}

/// A boxed [`ToolHandler`].
pub fn handler(
    server: &str,
    tool: &str,
    peer: &Peer<RoleClient>,
    app: &'static str,
) -> Arc<dyn ErasedHandler> {
    Arc::new(ToolHandler {
        server: server.to_owned(),
        tool: tool.to_owned(),
        peer: peer.clone(),
        app,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rmcp::model::ContentBlock;
    use windlass_core::action::ErrorCode;

    use super::*;

    fn tool(name: &str, schema: Value) -> Tool {
        let Value::Object(schema) = schema else {
            panic!("object")
        };
        Tool::new(name.to_owned(), "Does things.", Arc::new(schema))
    }

    #[test]
    fn builds_specs_and_coerces_schemas() {
        let t = tool(
            "getUser",
            json!({"type": "object", "properties": {"id": {"type": "string"}}}),
        );
        let spec = spec_for(
            "my-server",
            "my_server",
            "get_user",
            &t,
            SideEffect::External,
        )
        .unwrap();
        assert_eq!(spec.id.as_str(), "mcp.my_server.get_user");
        assert_eq!(spec.title, "getUser");
        assert_eq!(spec.description, "[MCP server `my-server`] Does things.");
        assert_eq!(spec.input_schema["properties"]["id"]["type"], "string");
        assert_eq!(spec.output_schema, json!({}));

        let untyped = tool("x", json!({"properties": {}}));
        let spec = spec_for("s", "s", "x", &untyped, SideEffect::Read).unwrap();
        assert_eq!(spec.input_schema["type"], "object");
        assert_eq!(spec.side_effect, SideEffect::Read);

        let bad = tool("y", json!({"type": "string"}));
        assert!(
            spec_for("s", "s", "y", &bad, SideEffect::Read)
                .unwrap_err()
                .contains("not an object")
        );
    }

    #[test]
    fn converts_results() {
        let structured = CallToolResult::structured(json!({"sum": 3}));
        assert_eq!(
            result_to_output("s", "add", structured).unwrap(),
            json!({"sum": 3})
        );

        let text = CallToolResult::success(vec![ContentBlock::text("a"), ContentBlock::text("b")]);
        let out = result_to_output("s", "echo", text).unwrap();
        assert_eq!(out["text"], "a\nb");
        assert_eq!(out["content"].as_array().unwrap().len(), 2);

        let error = CallToolResult::error(vec![ContentBlock::text("boom")]);
        let err = result_to_output("s", "fail", error).unwrap_err();
        assert_eq!(err.code, ErrorCode::Failed);
        assert_eq!(err.message, "boom");
        assert_eq!(err.details.unwrap()["tool"], "fail");
    }
}
