//! Who may run what without asking: rules as data ([`FIXED_RULES`],
//! [`BUILTIN_RULES`], the user's `policy.toml`) on the kernel's rule engine.
//!
//! The user's own clients (the `notes` CLI run by a person) may do
//! anything. For agents (MCP clients, coding agents running `notes`), the
//! first matching rule decides:
//!
//! | rule | what | decision |
//! |---|---|---|
//! | `fixed:workspace-init` | `workspace.init` | deny |
//! | `fixed:known-roots` | a workspace the user didn't approve | deny |
//! | `fixed:private` | any `note.*` on a note tagged `private` | deny |
//! | `builtin:delete` | `note.delete` | ask, every time |
//! | `builtin:external` | `note.publish` (leaves the app) | ask, every time |
//! | `builtin:writes` | `note.create`, `note.update` | ask; "allow for session" |
//! | `builtin:reads` | `note.list`, `note.get`, `note.search` | allow |
//! | `builtin:ask` | anything else | ask |
//!
//! A [`TargetResolver`] reads what each call touches before the rules run
//! ([`NoteTarget`]: the workspace, whether it is approved, the note and its
//! tags). `note.list` and `note.search` touch many notes; they drop every
//! note the rules would deny `note.get` on ([`visible`]), so a private note
//! never shows up for an agent there either.

mod rule;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windlass_core::action::{
    ActionError, ActionSpec, ApprovalContext, ApprovalPolicy, ApprovalTarget, Ask, Caller,
    Decision, GrantScope, ResolveContext, ResolveFn, Resolvers, Services, SideEffect, TargetCheck,
    TargetResolver,
};
use windlass_core::known_roots::KnownRoots;
use windlass_core::policy::{
    CompiledRule, Evaluation, PolicyEngine, PolicyFile, RuleDecision, RuleSource, Subject,
};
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
    #[serde(skip)]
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
    if cx.caller().acts_for_user() {
        return Ok(TargetCheck::NotApplicable);
    }
    let missing = |what| ActionError::internal(format!("the {what} service is not installed"));
    let home = cx
        .service::<NotesHome>()
        .ok_or_else(|| missing("NotesHome"))?;
    let known = cx
        .service::<KnownRoots>()
        .ok_or_else(|| missing("KnownRoots"))?;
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

fn rules(text: &str, source: RuleSource) -> Vec<CompiledRule<NoteRule>> {
    // Both files ship with the crate and are tested to parse.
    PolicyFile::<NoteRule>::parse(text, source)
        .map(|f| f.rules)
        .unwrap_or_default()
}

pub type NotesEngine = PolicyEngine<NoteRule>;

/// The engine with the app's fixed and built-in rules.
pub fn engine() -> NotesEngine {
    PolicyEngine::new(
        rules(FIXED_RULES, RuleSource::Fixed),
        rules(BUILTIN_RULES, RuleSource::Builtin),
    )
}

/// The app's [`ApprovalPolicy`]: the engine plus the words of its prompts.
#[derive(Debug, Clone)]
pub struct NotesPolicy {
    engine: Arc<NotesEngine>,
}

impl Default for NotesPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl NotesPolicy {
    pub fn new() -> Self {
        Self {
            engine: Arc::new(engine()),
        }
    }

    /// Also the user's rules in `path` (re-read when it changes).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        Self {
            engine: Arc::new(engine().with_file(path)),
        }
    }
}

impl ApprovalPolicy for NotesPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.decide(caller, spec, input, TargetCheck::NotApplicable)
            .0
    }

    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        _input: &Value,
        target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        let note = target.target().and_then(|t| t.get::<NoteTarget>());
        let subject = Subject {
            caller,
            action: spec.id.as_str(),
            effect: spec.side_effect,
            target: note,
        };
        let evaluation = self.engine.evaluate(&subject, None);
        (decision(&evaluation, caller, spec, note), target)
    }

    fn resolvers(&self) -> Resolvers {
        let resolver: Arc<dyn TargetResolver> = Arc::new(ResolveFn(resolve));
        RESOLVED
            .iter()
            .map(|id| ((*id).to_owned(), Arc::clone(&resolver)))
            .collect()
    }

    fn shared_services(&self) -> Services {
        let mut services = Services::new();
        services.insert_arc(Arc::clone(&self.engine));
        services
    }
}

/// What `evaluation` means for this call, in the app's words.
fn decision(
    evaluation: &Evaluation,
    caller: &Caller,
    spec: &ActionSpec,
    note: Option<&NoteTarget>,
) -> Decision {
    let who = caller_label(caller);
    let id = spec.id.as_str();
    let reason = match (evaluation.rule.as_str(), note) {
        (
            "fixed:known-roots",
            Some(NoteTarget {
                unapproved: Some(why),
                ..
            }),
        ) => why.clone(),
        _ => evaluation.reason.clone(),
    };
    match evaluation.decision {
        RuleDecision::Allow => Decision::Allow,
        RuleDecision::Deny => Decision::Deny(format!("{who} cannot run {id}: {reason}")),
        RuleDecision::Ask => {
            let on = note
                .and_then(|n| n.note.as_deref())
                .map(|n| format!(" on {n:?}"))
                .unwrap_or_default();
            let scope = if evaluation.allow_session {
                GrantScope::Action
            } else {
                GrantScope::Never
            };
            Ask::new(format!("{who} wants to run {id}{on}"))
                .with_scope(scope)
                .with_context(ApprovalContext {
                    rule: evaluation.rule.clone(),
                    reason,
                    target: note.map(|n| ApprovalTarget::new(TARGET_KEY, n.clone())),
                })
                .into()
        }
    }
}

/// Whether `caller` may see `note` in a listing: the rules wouldn't deny it
/// `note.get`. The user's clients see everything.
pub fn visible(engine: &NotesEngine, caller: &Caller, workspace: &Workspace, note: &Note) -> bool {
    let target = NoteTarget::of(workspace, note);
    let subject = Subject {
        caller,
        action: "note.get",
        effect: SideEffect::Read,
        target: Some(&target),
    };
    engine.evaluate(&subject, None).decision != RuleDecision::Deny
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn the_rule_files_parse() {
        for (text, source, n) in [
            (FIXED_RULES, RuleSource::Fixed, 3),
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
