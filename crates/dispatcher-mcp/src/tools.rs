//! Action specs as MCP tools, and action results as MCP tool results.
//!
//! # Tool names
//!
//! A tool is named exactly like its action (`request.send`). The MCP tool
//! name rules (SEP-986, in the `2025-11-25` revision and later, which rmcp
//! 3.13 implements) allow `A-Z a-z 0-9 _ - .`, so action ids, which are
//! dotted lowercase segments, need no mapping. [`tool_name`] and
//! [`action_id`] are the identity, kept as the one place to change should a
//! client ever need a mapping.
//!
//! (The built-in agent maps `.` to `_` because the Messages API forbids dots
//! in tool names; MCP does not.)

use std::sync::Arc;

use dispatcher_core::action::{APPROVAL_HINT, ActionError, ActionSpec, ErrorCode, SideEffect};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::Value;

/// Action id prefixes never offered as tools: `approval.*` (no MCP client
/// may answer its own approval) and `agent.*` (the built-in agent is for the
/// app; an MCP client is already an agent) and `secret.*` (writing or
/// deleting keychain secrets is hard-denied to MCP callers, so they aren't
/// listed either).
pub const EXCLUDED_PREFIXES: &[&str] = &["approval.", "agent.", "secret."];

/// Whether an action is offered as an MCP tool.
pub fn is_exposed(id: &str) -> bool {
    !EXCLUDED_PREFIXES.iter().any(|p| id.starts_with(p))
}

/// The MCP tool name for an action id: the id itself (see the module docs).
pub fn tool_name(action_id: &str) -> &str {
    action_id
}

/// The action id for an MCP tool name: the name itself (see the module docs).
pub fn action_id(tool_name: &str) -> &str {
    tool_name
}

/// The tool for an action spec.
///
/// - Description: `<title>. <description>`, plus a note for actions that
///   need the user's approval.
/// - `inputSchema`: the action's input schema.
/// - `outputSchema`: the action's output schema, if its root is an object
///   (MCP requires `type: "object"` there).
/// - Annotations: `read` is read-only; `write` is not destructive (edits)
///   except for `*.delete`; `external` is open-world.
pub fn tool_for(spec: &ActionSpec) -> Tool {
    let id = spec.id.as_str();
    let mut description = spec.title.trim_end_matches('.').to_owned();
    if !spec.description.is_empty() {
        description.push_str(". ");
        description.push_str(&spec.description);
    }
    match spec.side_effect {
        SideEffect::Read => {}
        SideEffect::Write => description.push_str(" (writes files; requires user approval)"),
        SideEffect::External => {
            description.push_str(" (sends network requests; requires user approval)");
        }
    }

    let annotations = ToolAnnotations::with_title(spec.title.clone());
    let annotations = match spec.side_effect {
        SideEffect::Read => annotations.read_only(true).open_world(false),
        SideEffect::Write => annotations
            .read_only(false)
            .destructive(id.ends_with(".delete"))
            .open_world(false),
        SideEffect::External => annotations.read_only(false).open_world(true),
    };

    let mut tool = Tool::new(
        tool_name(id).to_owned(),
        description,
        Arc::new(object_schema(&spec.input_schema)),
    )
    .with_title(spec.title.clone())
    .with_annotations(annotations);
    if let Value::Object(output) = &spec.output_schema
        && output.get("type").and_then(Value::as_str) == Some("object")
    {
        tool.output_schema = Some(Arc::new(output.clone()));
    }
    tool
}

/// `schema` as a JSON object; anything else becomes `{ "type": "object" }`.
fn object_schema(schema: &Value) -> JsonObject {
    match schema {
        Value::Object(map) => map.clone(),
        _ => {
            let mut map = JsonObject::new();
            map.insert("type".into(), Value::String("object".into()));
            map
        }
    }
}

/// A successful action output: `structuredContent` (when the output is an
/// object, as MCP requires) plus the same output as pretty JSON text, which
/// is all many clients read.
pub fn success_result(output: Value) -> CallToolResult {
    let text = serde_json::to_string_pretty(&output).unwrap_or_else(|_| output.to_string());
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    if output.is_object() {
        result.structured_content = Some(output);
    }
    result
}

/// An [`ActionError`] as a tool result with `isError: true`, so the model
/// can read the code, message and details (a protocol error would hide
/// them from it).
pub fn error_result(error: &ActionError) -> CallToolResult {
    let mut text = format!("{}: {}", error.code.as_str(), error.message);
    if let Some(details) = &error.details {
        let details = serde_json::to_string_pretty(details).unwrap_or_else(|_| details.to_string());
        text.push_str("\ndetails: ");
        text.push_str(&details);
    }
    if error.code == ErrorCode::ApprovalRequired {
        text.push_str("\nhint: ");
        text.push_str(APPROVAL_HINT);
    }
    CallToolResult::error(vec![ContentBlock::text(text)])
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use dispatcher_core::action::ActionId;
    use serde_json::json;

    use super::*;

    fn spec(id: &str, side_effect: SideEffect) -> ActionSpec {
        ActionSpec {
            id: ActionId::new(id).unwrap(),
            title: "Do It".into(),
            description: "Does it.".into(),
            side_effect,
            long_running: false,
            input_schema: json!({ "type": "object", "properties": { "x": { "type": "string" } } }),
            output_schema: json!({ "type": "object" }),
        }
    }

    #[test]
    fn names_round_trip_and_are_valid_mcp_tool_names() {
        for id in [
            "request.send",
            "workspace.open",
            "response.get",
            "a_b.c_d.e",
        ] {
            let name = tool_name(id);
            assert_eq!(action_id(name), id);
            assert!(name.len() <= 128);
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')),
                "{name}"
            );
        }
    }

    #[test]
    fn excludes_approval_agent_and_secret_actions() {
        assert!(!is_exposed("approval.respond"));
        assert!(!is_exposed("agent.run"));
        assert!(!is_exposed("secret.set"));
        assert!(!is_exposed("secret.delete"));
        assert!(is_exposed("secrets.list"), "prefix match is per segment");
        assert!(is_exposed("request.send"));
        assert!(is_exposed("agents.list"));
    }

    #[test]
    fn annotates_by_side_effect() {
        let read = tool_for(&spec("request.get", SideEffect::Read));
        let a = read.annotations.unwrap();
        assert_eq!(a.read_only_hint, Some(true));
        assert_eq!(read.description.as_deref(), Some("Do It. Does it."));

        let write = tool_for(&spec("request.update", SideEffect::Write));
        let a = write.annotations.unwrap();
        assert_eq!(a.read_only_hint, Some(false));
        assert_eq!(a.destructive_hint, Some(false));
        assert!(
            write
                .description
                .unwrap()
                .ends_with("(writes files; requires user approval)")
        );

        let delete = tool_for(&spec("request.delete", SideEffect::Write));
        assert_eq!(delete.annotations.unwrap().destructive_hint, Some(true));

        let send = tool_for(&spec("request.send", SideEffect::External));
        let a = send.annotations.unwrap();
        assert_eq!(a.open_world_hint, Some(true));
        assert!(
            send.description
                .unwrap()
                .ends_with("(sends network requests; requires user approval)")
        );
    }

    #[test]
    fn output_schema_only_for_objects() {
        let mut s = spec("request.get", SideEffect::Read);
        assert!(tool_for(&s).output_schema.is_some());
        s.output_schema = json!({ "type": "array" });
        assert!(tool_for(&s).output_schema.is_none());
        s.output_schema = json!(true);
        assert!(tool_for(&s).output_schema.is_none());
    }

    #[test]
    fn errors_carry_code_message_and_details() {
        let error = ActionError::invalid_input("missing variables")
            .with_details(json!({ "missing": ["token"] }));
        let result = error_result(&error);
        assert_eq!(result.is_error, Some(true));
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(
            text.starts_with("invalid_input: missing variables"),
            "{text}"
        );
        assert!(text.contains("\"token\""), "{text}");
    }

    #[test]
    fn approval_errors_say_how_to_approve() {
        let result = error_result(&ActionError::approval_required("send it?"));
        let text = serde_json::to_value(&result.content[0]).unwrap();
        let text = text["text"].as_str().unwrap();
        assert!(text.contains("dispatch approvals watch"), "{text}");
    }

    #[test]
    fn success_has_structured_and_text_content() {
        let result = success_result(json!({ "a": 1 }));
        assert_eq!(result.structured_content, Some(json!({ "a": 1 })));
        assert_eq!(result.is_error, Some(false));
        let scalar = success_result(json!(3));
        assert!(scalar.structured_content.is_none());
    }
}
