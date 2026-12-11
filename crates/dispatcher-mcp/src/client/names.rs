//! MCP tool and server names → `ActionId` segments, and back.
//!
//! An external tool becomes the action `mcp.<server>.<tool>`, where each
//! segment matches the `ActionId` grammar `[a-z][a-z0-9_]*`:
//!
//! 1. `camelCase` boundaries get an `_` (`getUser` → `get_user`), and ASCII
//!    letters are lowercased.
//! 2. Every other character outside `[a-z0-9_]` (`-`, `.`, spaces, non-ASCII)
//!    becomes `_`.
//! 3. A segment that is empty or doesn't start with a letter gets an `x_`
//!    prefix (`2fa` → `x_2fa`).
//! 4. Segments are cut to [`MAX_SEGMENT`] characters.
//! 5. Within one server, tools are mapped in name order and a collision
//!    (`get-user` and `get_user`) gets `_2`, `_3`, ….
//!
//! [`ToolNames`] keeps the reverse map so a call reaches the tool by its
//! original name.

use std::collections::BTreeMap;

/// Longest segment kept. Keeps `mcp.<server>.<tool>` within the 64
/// characters some LLM tool APIs allow, in the common case.
pub const MAX_SEGMENT: usize = 48;

/// `name` as one action id segment (see the module docs).
pub fn sanitize_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut after_lower_or_digit = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            if after_lower_or_digit {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            after_lower_or_digit = false;
        } else if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            after_lower_or_digit = true;
        } else {
            out.push('_');
            after_lower_or_digit = false;
        }
    }
    if !out.starts_with(|c: char| c.is_ascii_lowercase()) {
        out.insert_str(0, "x_");
    }
    out.truncate(MAX_SEGMENT);
    out
}

/// The action id prefix of a server's tools: `mcp.<server>.`.
pub fn action_prefix(server_segment: &str) -> String {
    format!("mcp.{server_segment}.")
}

/// Whether `id` names an MCP client tool (`mcp.<server>.<tool>`, three or
/// more segments), as opposed to a management action like `mcp.servers`.
pub fn is_client_tool(id: &str) -> bool {
    id.strip_prefix("mcp.")
        .is_some_and(|rest| rest.contains('.'))
}

/// Inspector actions that reach an external server's tools, resources or
/// prompts (not just list them). Treated like client tools: hidden from
/// Dispatcher's MCP server unless it exposes client tools.
pub const CLIENT_PASSTHROUGH_ACTIONS: &[&str] =
    &["mcp.call", "mcp.read_resource", "mcp.get_prompt"];

/// Whether `id` reaches an external MCP server's tools, resources or
/// prompts: a client tool (`mcp.<server>.<tool>`) or one of
/// [`CLIENT_PASSTHROUGH_ACTIONS`]. Listing actions (`mcp.servers`,
/// `mcp.server_tools`, `mcp.inspect`) don't.
pub fn reaches_client_tools(id: &str) -> bool {
    is_client_tool(id) || CLIENT_PASSTHROUGH_ACTIONS.contains(&id)
}

/// The tool segments of one server, both ways.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolNames {
    to_tool: BTreeMap<String, String>,
    to_segment: BTreeMap<String, String>,
}

impl ToolNames {
    /// Maps every tool name (deterministic for a given set).
    pub fn new<'a>(tools: impl IntoIterator<Item = &'a str>) -> Self {
        let mut tools: Vec<&str> = tools.into_iter().collect();
        tools.sort_unstable();
        tools.dedup();
        let mut names = Self::default();
        for tool in tools {
            let base = sanitize_segment(tool);
            let mut segment = base.clone();
            let mut n = 2;
            while names.to_tool.contains_key(&segment) {
                let suffix = format!("_{n}");
                let mut cut = base.clone();
                cut.truncate(MAX_SEGMENT - suffix.len());
                segment = format!("{cut}{suffix}");
                n += 1;
            }
            names.to_tool.insert(segment.clone(), tool.to_owned());
            names.to_segment.insert(tool.to_owned(), segment);
        }
        names
    }

    /// The original tool name for a segment.
    pub fn tool(&self, segment: &str) -> Option<&str> {
        self.to_tool.get(segment).map(String::as_str)
    }

    /// The segment for an original tool name.
    pub fn segment(&self, tool: &str) -> Option<&str> {
        self.to_segment.get(tool).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use dispatcher_core::action::ActionId;

    use super::*;

    #[test]
    fn sanitizes_to_the_action_id_grammar() {
        for (name, expected) in [
            ("echo", "echo"),
            ("getUser", "get_user"),
            ("getUserID", "get_user_id"),
            ("HTTPServer", "httpserver"),
            ("list-issues", "list_issues"),
            ("files.read", "files_read"),
            ("Get-User.Info", "get_user_info"),
            ("search docs", "search_docs"),
            ("2fa", "x_2fa"),
            ("_private", "x__private"),
            ("", "x_"),
            ("café", "caf_"),
            ("v2Api", "v2_api"),
        ] {
            let segment = sanitize_segment(name);
            assert_eq!(segment, expected, "{name:?}");
            assert!(
                ActionId::new(format!("mcp.srv.{segment}")).is_ok(),
                "{name:?} → {segment:?}"
            );
        }
        let long = "a".repeat(200);
        assert_eq!(sanitize_segment(&long).len(), MAX_SEGMENT);
    }

    #[test]
    fn round_trips_with_collisions() {
        let tools = ["get_user", "get-user", "getUser", "echo", "Echo", "x.y"];
        let names = ToolNames::new(tools);
        let mut segments: Vec<&str> = tools.iter().map(|t| names.segment(t).unwrap()).collect();
        for (tool, segment) in tools.iter().zip(&segments) {
            assert_eq!(names.tool(segment), Some(*tool), "{tool} → {segment}");
            assert!(ActionId::new(format!("mcp.s.{segment}")).is_ok());
        }
        segments.sort_unstable();
        segments.dedup();
        assert_eq!(segments.len(), tools.len(), "segments are unique");
        // Sorted order decides who keeps the plain name.
        assert_eq!(names.segment("Echo"), Some("echo"));
        assert_eq!(names.segment("echo"), Some("echo_2"));
        assert_eq!(names.segment("get-user"), Some("get_user"));
        assert_eq!(names.segment("getUser"), Some("get_user_2"));
        assert_eq!(names.segment("get_user"), Some("get_user_3"));
        assert_eq!(names, ToolNames::new(tools.iter().rev().copied()));

        let long = "b".repeat(100);
        let longer = format!("{long}!");
        let names = ToolNames::new([long.as_str(), longer.as_str()]);
        let a = names.segment(&long).unwrap();
        let b = names.segment(&longer).unwrap();
        assert_ne!(a, b);
        assert!(b.len() <= MAX_SEGMENT);
    }

    #[test]
    fn tells_client_tools_from_management_actions() {
        assert!(is_client_tool("mcp.github.list_issues"));
        assert!(!is_client_tool("mcp.servers"));
        assert!(!is_client_tool("mcp.reload"));
        assert!(!is_client_tool("request.send"));
        assert!(!is_client_tool("mcpx.a.b"));
        assert!(reaches_client_tools("mcp.github.list_issues"));
        assert!(reaches_client_tools("mcp.call"));
        assert!(reaches_client_tools("mcp.read_resource"));
        assert!(reaches_client_tools("mcp.get_prompt"));
        assert!(!reaches_client_tools("mcp.inspect"));
        assert!(!reaches_client_tools("mcp.servers"));
        assert!(!reaches_client_tools("mcp.server_tools"));
        assert_eq!(action_prefix("github"), "mcp.github.");
    }
}
