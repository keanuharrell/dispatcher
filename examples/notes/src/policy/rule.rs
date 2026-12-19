//! [`NoteRule`]: one `[[rule]]` of the notes policy files. The kernel's
//! fields (id, note, caller, action, effect, decision, allow_session) plus
//! two conditions of the app's own: `tags` and `workspace`.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::policy::{
    Condition, EffectMatch, Rule, RuleDecision, RuleError, RuleHead, Subject,
};

use super::NoteTarget;

fn star() -> String {
    "*".to_owned()
}
fn is_star(s: &str) -> bool {
    s == "*"
}
fn yes() -> bool {
    true
}
fn is_true(b: &bool) -> bool {
    *b
}

/// A rule's `workspace` condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMatch {
    /// The user approved the call's workspace for agents (`notes init`).
    Approved,
    /// The call's workspace isn't one the user approved, or it moved.
    Unapproved,
}

/// One `[[rule]]`; the first rule whose conditions all match decides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NoteRule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub caller: String,
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectMatch>,
    /// Matches when the note carries any of these tags (case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceMatch>,
    pub decision: RuleDecision,
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub allow_session: bool,
}

impl Rule for NoteRule {
    type Target = NoteTarget;
    const USER_CLIENTS_REASON: &'static str = "your own `notes` commands act for you";
    const LIST_HINT: &'static str = "";

    fn new(decision: RuleDecision) -> Self {
        Self {
            id: None,
            note: None,
            caller: star(),
            action: star(),
            effect: None,
            tags: None,
            workspace: None,
            decision,
            allow_session: true,
        }
    }

    fn head(&self) -> RuleHead<'_> {
        RuleHead {
            id: self.id.as_deref(),
            note: self.note.as_deref(),
            caller: &self.caller,
            action: &self.action,
            effect: self.effect,
            decision: self.decision,
            allow_session: self.allow_session,
        }
    }

    fn set_id(&mut self, id: Option<String>) {
        self.id = id;
    }

    fn set_note(&mut self, note: Option<String>) {
        self.note = note;
    }

    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<NoteTarget>>>, RuleError> {
        let mut out: Vec<Arc<dyn Condition<NoteTarget>>> = Vec::new();
        if let Some(workspace) = self.workspace {
            out.push(Arc::new(Workspace(workspace)));
        }
        if let Some(tags) = &self.tags {
            if tags.is_empty() {
                return Err(RuleError::Condition("`tags = []` matches nothing".into()));
            }
            out.push(Arc::new(Tags(tags.clone())));
        }
        Ok(out)
    }

    fn describe_conditions(&self, parts: &mut Vec<String>) {
        if let Some(workspace) = self.workspace {
            parts.push(format!("{workspace:?} workspace").to_lowercase());
        }
        if let Some(tags) = &self.tags {
            parts.push(format!("tagged {}", tags.join(", ")));
        }
    }

    fn write_conditions(&self, table: &mut toml_edit::Table) {
        if let Some(workspace) = self.workspace {
            let word = format!("{workspace:?}").to_lowercase();
            table["workspace"] = toml_edit::value(word);
        }
        if let Some(tags) = &self.tags {
            table["tags"] = toml_edit::value(
                tags.iter()
                    .map(String::as_str)
                    .collect::<toml_edit::Array>(),
            );
        }
    }
}

/// `workspace = "approved" | "unapproved"`.
#[derive(Debug)]
struct Workspace(WorkspaceMatch);

impl Condition<NoteTarget> for Workspace {
    fn check(&self, s: &Subject<'_, NoteTarget>, _: &RuleHead<'_>) -> Result<(), String> {
        let target = s.target.ok_or("the call names no workspace")?;
        match (self.0, target.unapproved.is_some()) {
            (WorkspaceMatch::Unapproved, true) | (WorkspaceMatch::Approved, false) => Ok(()),
            (WorkspaceMatch::Unapproved, false) => Err("the workspace is approved".into()),
            (WorkspaceMatch::Approved, true) => Err("the workspace is not approved".into()),
        }
    }
}

/// `tags = [...]`: any of them on the note.
#[derive(Debug)]
struct Tags(Vec<String>);

impl Condition<NoteTarget> for Tags {
    fn check(&self, s: &Subject<'_, NoteTarget>, _: &RuleHead<'_>) -> Result<(), String> {
        let target = s.target.ok_or("the call names no note")?;
        let tagged = target
            .tags
            .iter()
            .any(|t| self.0.iter().any(|want| t.eq_ignore_ascii_case(want)));
        if tagged {
            Ok(())
        } else {
            Err(format!("the note is not tagged {}", self.0.join(", ")))
        }
    }
}
