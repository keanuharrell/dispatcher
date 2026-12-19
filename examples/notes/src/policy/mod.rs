//! Who may run what without asking: rules as data ([`FIXED_RULES`],
//! [`BUILTIN_RULES`], the user's `policy.toml`) on the kernel's rule engine
//! and its approval policy ([`EnginePolicy`]).
//!
//! The user's own clients (the `notes` CLI run by a person) may do
//! anything. For agents (MCP clients, coding agents running `notes`), the
//! first matching rule decides:
//!
//! | rule | what | decision |
//! |---|---|---|
//! | `fixed:workspace-init` | `workspace.init` | deny |
//! | `fixed:policy` | `policy.rules`, `policy.test` | deny |
//! | `fixed:known-roots` | a workspace the user didn't approve | deny |
//! | `fixed:private` | any `note.*` on a note tagged `private` | deny |
//! | `builtin:delete` | `note.delete` | ask, every time |
//! | `builtin:external` | `note.publish` (leaves the app) | ask, every time |
//! | `builtin:writes` | `note.create`, `note.update` | ask; "allow for session" |
//! | `builtin:reads` | `note.list`, `note.get`, `note.search` | allow |
//! | `builtin:ask` | anything else | ask |
//!
//! A resolver reads what each call touches before the rules run
//! ([`NoteTarget`]: the workspace, whether it is approved, the note and its
//! tags). `note.list` and `note.search` touch many notes; they drop every
//! note the rules would deny `note.get` on ([`PolicyEngine::visible`]), so a
//! private note never shows up for an agent there either.

mod rule;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windlass_core::action::{ActionError, ApprovalTarget, ResolveContext, ResolveFn, TargetCheck};
use windlass_core::known_roots::KnownRoots;
use windlass_core::policy::{Call, EnginePolicy, PolicyEngine, PolicyHooks};
use windlass_core::text::caller_label;

pub use rule::{NoteRule, WorkspaceMatch};

use crate::NotesHome;
use crate::workspace::{Note, Workspace};

pub const FIXED_RULES: &str = include_str!("fixed.toml");
pub const BUILTIN_RULES: &str = include_str!("builtin.toml");

/// The key approvals show a [`NoteTarget`] under.
pub const TARGET_KEY: &str = "note";

/// What an agent's call touches, worked out before the rules run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteTarget {
    pub workspace: PathBuf,
    /// The note the call names (`None` for `note.list`, `note.search`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub tags: Vec<String>,
    /// Why the workspace isn't approved for agents, if it isn't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unapproved: Option<String>,
}

impl NoteTarget {
    /// The target of reading `note` in `workspace` (approved).
    pub fn of(workspace: &Workspace, note: &Note) -> Self {
        Self {
            workspace: workspace.root().to_owned(),
            note: Some(note.id.clone()),
            tags: note.tags.clone(),
            unapproved: None,
        }
    }
}

/// The actions whose calls are resolved.
const RESOLVED: &[&str] = &[
    "note.list",
    "note.get",
    "note.create",
    "note.update",
    "note.delete",
    "note.search",
    "note.publish",
];

fn resolve(cx: &ResolveContext<'_>, input: &Value) -> Result<TargetCheck, ActionError> {
    let home = cx.service::<NotesHome>()?;
    let known = cx.service::<KnownRoots>()?;
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    // A workspace that can't be opened: the action reports why.
    let named = text("workspace").or_else(|| cx.client_root().and_then(|p| p.to_str()));
    let Ok(ws) = home.open(named) else {
        return Ok(TargetCheck::Unresolved);
    };
    let how = format!("Ask the user to run `notes init {}`.", ws.root().display());
    let mut target = NoteTarget {
        workspace: ws.root().to_owned(),
        note: text("id").map(str::to_owned),
        tags: Vec::new(),
        unapproved: known
            .check_caller(cx.caller(), ws.root(), ws.id(), &how)
            .err(),
    };
    if cx.spec().id.as_str() == "note.create" {
        target.note = text("title").map(str::to_owned);
        target.tags = serde_json::from_value(input["tags"].clone()).unwrap_or_default();
    } else if let Some(Ok(note)) = target.note.as_deref().map(|id| ws.get(id)) {
        target.tags = note.tags;
    }
    Ok(TargetCheck::Resolved(ApprovalTarget::new(
        TARGET_KEY, target,
    )))
}

pub type NotesEngine = PolicyEngine<NoteRule>;
pub type NotesPolicy = EnginePolicy<NoteRule>;

/// The engine with the app's fixed and built-in rules.
pub fn engine() -> NotesEngine {
    PolicyEngine::from_rule_files(FIXED_RULES, BUILTIN_RULES)
}

/// The app's approval policy: the engine (plus the user's rules in
/// `user_file`, re-read when it changes), the resolver and the prompt.
pub fn policy(user_file: Option<PathBuf>) -> NotesPolicy {
    let engine = match user_file {
        Some(path) => engine().with_file(path),
        None => engine(),
    };
    EnginePolicy::new(engine)
        .hooks(Words)
        .resolve(RESOLVED, ResolveFn(resolve))
}

/// The prompt names the note.
struct Words;

impl PolicyHooks<NoteRule> for Words {
    fn prompt(&self, call: &Call<'_, NoteTarget>) -> String {
        let on = call
            .target
            .and_then(|n| n.note.as_deref())
            .map(|n| format!(" on {n:?}"))
            .unwrap_or_default();
        format!(
            "{} wants to run {}{on}",
            caller_label(call.caller),
            call.spec.id
        )
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windlass_core::policy::{PolicyFile, RuleSource};

    use super::*;

    #[test]
    fn the_rule_files_parse() {
        for (text, source, n) in [
            (FIXED_RULES, RuleSource::Fixed, 4),
            (BUILTIN_RULES, RuleSource::Builtin, 5),
        ] {
            assert_eq!(
                PolicyFile::<NoteRule>::parse(text, source)
                    .unwrap()
                    .rules
                    .len(),
                n
            );
        }
    }
}
