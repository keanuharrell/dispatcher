//! What `notes mcp` serves: tool groups, hidden actions and instructions
//! for `windlass-mcp`.

use std::sync::Arc;

use windlass_core::Product;
use windlass_mcp::{GroupSet, HiddenActions, McpProduct, Text, ToolCatalog, ToolGroupDef};

use crate::{NOTES, Notes};

pub const INSTRUCTIONS: &str = "Notes is the user's Markdown notes, in a workspace (notes.toml \
and notes/*.md). Find notes with note.search or note.list, read one with note.get. note.create \
and note.update wait for the user's approval in `notes approvals watch`; a denied or unanswered \
approval is a tool error. Notes tagged private are never shown to you. More tools \
(note.delete, note.publish): `notes mcp --tools all`.";

pub fn product() -> Arc<McpProduct> {
    let mut hidden = HiddenActions::default();
    // Only the user creates and approves workspaces.
    hidden.ids.push("workspace.init".into());
    Arc::new(McpProduct {
        identity: NOTES,
        instructions: INSTRUCTIONS.into(),
        tools: ToolCatalog {
            groups: vec![
                ToolGroupDef::new("core").ids([
                    "note.list",
                    "note.get",
                    "note.search",
                    "note.create",
                    "note.update",
                ]),
                ToolGroupDef::new("extra"),
            ],
            fallback: 1,
            default: GroupSet::of(0),
            example: "core,extra".into(),
            hidden,
            // `notes mcp` fills the workspace in from its own directory.
            hidden_arguments: vec![(Text::Borrowed("note.*"), Text::Borrowed("workspace"))],
            shape_by_reference: Vec::new(),
        },
        approval_hint: Notes::APPROVAL_HINT.into(),
    })
}

/// Parses `--tools`: `core`, `extra`, a list of both, or `all`.
pub fn parse_tools(s: &str) -> Result<GroupSet, String> {
    product().tools.parse(s)
}
