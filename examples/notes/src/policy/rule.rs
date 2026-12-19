//! [`NoteRule`]: one `[[rule]]` of the notes policy files. The kernel's
//! fields plus two conditions of the app's own: `tags` and `workspace`.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::policy::{Condition, Rule, RuleError, RuleHead, Subject};

use super::NoteTarget;

/// A rule's `workspace` condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMatch {
    /// The user approved the call's workspace for agents (`notes init`).
    Approved,
    /// The call's workspace isn't one the user approved, or it moved.
    Unapproved,
}

windlass_core::policy_rule! {
    /// One `[[rule]]`; the first rule whose conditions all match decides.
    pub struct NoteRule {
        /// Whether the user approved the call's workspace for agents.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace: Option<WorkspaceMatch>,
        /// Matches when the note carries any of these tags (case-insensitive).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tags: Option<Vec<String>>,
    }
}

impl Rule for NoteRule {
    type Target = NoteTarget;
    const USER_CLIENTS_REASON: &'static str = "your own `notes` commands act for you";
    const LIST_HINT: &'static str = "";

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

    fn describe(&self) -> String {
        format!("{:?} workspace", self.0).to_lowercase()
    }

    /// Which workspace isn't approved, and how to approve it.
    fn explain(&self, s: &Subject<'_, NoteTarget>, _: &RuleHead<'_>) -> Option<String> {
        s.target?.unapproved.clone()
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

    fn describe(&self) -> String {
        format!("tagged {}", self.0.join(", "))
    }
}
