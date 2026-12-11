//! Actions as tools: which actions the agent sees, and the mapping between
//! action ids (`request.send`) and API tool names (`request_send`).

use std::collections::{BTreeMap, HashSet};

use dispatcher_core::action::{ActionSpec, SideEffect};

use crate::provider::ToolDef;

/// Action namespaces never offered to the model: the agent must not start
/// itself, answer its own approvals or write stored secrets (the policy
/// denies `secret.*` anyway; offering it would only waste a tool slot).
pub const EXCLUDED_NAMESPACES: &[&str] = &["agent", "approval", "secret"];

/// Whether `id` may be offered as a tool.
pub fn is_offered(id: &str) -> bool {
    let namespace = id.split('.').next().unwrap_or(id);
    !EXCLUDED_NAMESPACES.contains(&namespace)
}

/// Two-way map between action ids and tool names matching
/// `^[a-zA-Z0-9_-]{1,max_len}$`.
#[derive(Debug, Clone, Default)]
pub struct ToolNames {
    to_action: BTreeMap<String, String>,
    to_tool: BTreeMap<String, String>,
}

impl ToolNames {
    /// Maps every id. Dots (and anything else not allowed) become `_`;
    /// collisions (`a.b_c` vs `a_b.c`) and over-long names get a numeric
    /// suffix. Deterministic for a given set of ids.
    pub fn new<'a>(ids: impl IntoIterator<Item = &'a str>, max_len: usize) -> Self {
        let max_len = max_len.clamp(8, 128);
        let mut ids: Vec<&str> = ids.into_iter().collect();
        ids.sort_unstable();
        ids.dedup();
        let mut used = HashSet::new();
        let mut names = Self::default();
        for id in ids {
            let base: String = id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let mut name: String = base.chars().take(max_len).collect();
            let mut n = 2;
            while used.contains(&name) {
                let suffix = format!("_{n}");
                let keep = max_len.saturating_sub(suffix.len());
                name = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
                n += 1;
            }
            used.insert(name.clone());
            names.to_action.insert(name.clone(), id.to_owned());
            names.to_tool.insert(id.to_owned(), name);
        }
        names
    }

    pub fn action(&self, tool: &str) -> Option<&str> {
        self.to_action.get(tool).map(String::as_str)
    }

    pub fn tool(&self, action: &str) -> Option<&str> {
        self.to_tool.get(action).map(String::as_str)
    }
}

/// The offered specs as tool definitions (sorted by name, so the request
/// prefix is stable), plus the name map.
pub fn tools_for(specs: &[ActionSpec], max_len: usize) -> (Vec<ToolDef>, ToolNames) {
    let offered: Vec<&ActionSpec> = specs.iter().filter(|s| is_offered(s.id.as_str())).collect();
    let names = ToolNames::new(offered.iter().map(|s| s.id.as_str()), max_len);
    let mut tools: Vec<ToolDef> = offered
        .iter()
        .filter_map(|spec| {
            let name = names.tool(spec.id.as_str())?.to_owned();
            Some(ToolDef {
                name,
                description: describe(spec),
                input_schema: spec.input_schema.clone(),
            })
        })
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    (tools, names)
}

fn describe(spec: &ActionSpec) -> String {
    let effect = match spec.side_effect {
        SideEffect::Read => "read-only",
        SideEffect::Write => "changes local files or state; may wait for the user's approval",
        SideEffect::External => {
            "reaches outside this machine (network); may wait for the user's approval"
        }
    };
    let description = if spec.description.trim().is_empty() {
        spec.title.clone()
    } else {
        spec.description.clone()
    };
    format!("{description} (Dispatcher action `{}`, {effect}.)", spec.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_dots_and_resolves_collisions() {
        let names = ToolNames::new(["request.send", "a.b_c", "a_b.c"], 64);
        assert_eq!(names.tool("request.send"), Some("request_send"));
        assert_eq!(names.action("request_send"), Some("request.send"));
        let a = names.tool("a.b_c").unwrap();
        let b = names.tool("a_b.c").unwrap();
        assert_ne!(a, b);
        assert_eq!(names.action(a), Some("a.b_c"));
        assert_eq!(names.action(b), Some("a_b.c"));
    }

    #[test]
    fn long_names_are_cut() {
        let long = format!("x.{}", "y".repeat(200));
        let names = ToolNames::new([long.as_str()], 64);
        assert_eq!(names.tool(&long).unwrap().len(), 64);
    }

    #[test]
    fn excludes_agent_and_approval() {
        assert!(!is_offered("agent.run"));
        assert!(!is_offered("approval.respond"));
        assert!(is_offered("workspace.list"));
        assert!(is_offered("agentx.run"));
    }
}
