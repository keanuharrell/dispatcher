//! Quarry's [`McpProduct`]: what `quarry mcp` serves.
//!
//! - Tool groups: `core` (the default: `connection.list`, `schema.describe`,
//!   `query.run`, `query.explain`, `query.list`) and `extra` (every other
//!   action an agent may call: `connection.test`, `connection.add`,
//!   `query.save`, `workspace.init`).
//! - Never offered: the kernel's `approval.*` and `secret.*`,
//!   `workspace.add` (the user approves workspaces) and `policy.*` (the
//!   rules are explained to the user).
//! - The `workspace` argument is left out of every tool: `quarry mcp` fills
//!   it in from its own current directory ([`CallDefaults`](crate::CallDefaults)).

use std::sync::{Arc, LazyLock};

use quarry_core::{WORKSPACE_ACTIONS, WORKSPACE_FIELD};
use windlass_core::Product;
use windlass_mcp::{GroupSet, HiddenActions, McpProduct, Text, ToolCatalog, ToolGroupDef};

use crate::QUARRY;

/// The default tools: find the connections and the schema, then read.
pub const CORE_TOOLS: &[&str] = &[
    "connection.list",
    "schema.describe",
    "query.run",
    "query.explain",
    "query.list",
];

/// The group names, in display order.
pub const GROUPS: &[&str] = &["core", "extra"];

/// The server instructions.
pub const INSTRUCTIONS: &str = "Quarry runs SQL on the user's databases (SQLite, Postgres) from a \
workspace: quarry.toml, connections/<name>.toml and saved queries in queries/. Start with \
connection.list, then schema.describe on a connection, then query.run with `sql` (or a saved \
`query` from query.list). Reads run read-only and are allowed. Writes, DDL, SQL that can't be \
classified, and anything on a connection tagged prod wait for the user's approval in `quarry \
approvals watch`; a denied or unanswered approval is a tool error, so tell the user what you \
wanted to run. Rows are capped (`limit`) and statements time out (`timeout_ms`). Passwords are \
never visible to you. More tools (connection.test, connection.add, query.save): \
`quarry mcp --tools core,extra` or `--tools all`.";

static PRODUCT: LazyLock<Arc<McpProduct>> = LazyLock::new(|| {
    let groups = vec![
        ToolGroupDef::new("core").ids(CORE_TOOLS.iter().copied()),
        ToolGroupDef::new("extra"),
    ];
    // Only the user approves workspaces for agents (the policy denies it too).
    let mut hidden = HiddenActions::default();
    hidden.ids.push("workspace.add".into());
    // The approval rules are explained to the user (the policy denies them).
    hidden.ids.push("policy.rules".into());
    hidden.ids.push("policy.test".into());
    let hidden_arguments = WORKSPACE_ACTIONS
        .iter()
        .map(|id| (Text::Borrowed(id), Text::Borrowed(WORKSPACE_FIELD)))
        .collect();
    Arc::new(McpProduct {
        identity: QUARRY,
        instructions: INSTRUCTIONS.into(),
        tools: ToolCatalog {
            groups,
            fallback: 1,
            default: GroupSet::of(0),
            example: "core,extra".into(),
            hidden,
            hidden_arguments,
            shape_by_reference: Vec::new(),
        },
        approval_hint: quarry_core::Quarry::APPROVAL_HINT.into(),
    })
});

/// Quarry's [`McpProduct`].
pub fn product() -> Arc<McpProduct> {
    Arc::clone(&PRODUCT)
}

/// Parses `--tools`: a comma-separated list of [`GROUPS`], or `all`.
pub fn parse_tools(s: &str) -> Result<GroupSet, String> {
    PRODUCT.tools.parse(s)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn groups_and_hidden_actions() {
        let tools = &product().tools;
        let core = parse_tools("core").unwrap();
        for id in CORE_TOOLS {
            assert!(tools.offers(core, id), "{id}");
        }
        assert!(!tools.offers(core, "query.save"));
        let all = parse_tools("all").unwrap();
        assert!(tools.offers(all, "query.save"));
        assert!(tools.offers(parse_tools("extra").unwrap(), "connection.add"));
        for id in [
            "secret.set",
            "secret.delete",
            "approval.list",
            "approval.respond",
            "workspace.add",
            "policy.rules",
            "policy.test",
        ] {
            assert!(!tools.offers(all, id), "{id}");
        }
        assert!(parse_tools("nope").is_err());
    }
}
