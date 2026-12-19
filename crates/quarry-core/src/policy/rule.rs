//! [`QuarryRule`]: one `[[rule]]` of Quarry's policy files, on the kernel's
//! rule engine ([`windlass_core::policy`]), and its conditions.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::policy::{
    Condition, OneOrMany, Rule, RuleError, RuleHead, Subject, wildcard_matches,
};

use super::CallTarget;
use crate::classify::StatementKind;

/// A rule's `workspace` condition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMatch {
    /// The call's workspace is one the user approved for agents (or the
    /// action names none).
    Approved,
    /// The call names a workspace the user didn't approve, or one that
    /// moved or changed its id.
    Unapproved,
}

impl WorkspaceMatch {
    fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Unapproved => "unapproved",
        }
    }
}

windlass_core::policy_rule! {
    /// One `[[rule]]`. Every condition is optional; a rule matches when all of
    /// its conditions do, and the first matching rule decides. See the
    /// [module docs](super) for the order rules are checked in.
    pub struct QuarryRule {
        /// `approved` or `unapproved`: whether the call's workspace is one the
        /// user approved for agents (`quarry workspace add`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace: Option<WorkspaceMatch>,
        /// `false`: what the call names (its workspace, connection or saved
        /// query) can't be found, so there is nothing to decide on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub resolved: Option<bool>,
        /// Connection names, with `*` wildcards (`prod-*`). Only actions that
        /// touch a connection have one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub connection: Option<OneOrMany>,
        /// Statement kinds: `read`, `write`, `ddl`, `unknown`. A script is as
        /// dangerous as its worst statement; `connection.test` and
        /// `schema.describe` read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<OneOrMany>,
        /// Connection tags, case-insensitive: matches when any of them is on the
        /// connection.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tags: Option<OneOrMany>,
    }
}

/// Why a condition is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum ConditionError {
    #[error("invalid kind {0:?}: expected read, write, ddl or unknown")]
    Kind(String),
    #[error("invalid {0}: entries can't be empty")]
    Empty(&'static str),
    #[error("an empty {0} list matches nothing; leave the key out to match any")]
    EmptyList(&'static str),
}

impl From<ConditionError> for RuleError {
    fn from(e: ConditionError) -> Self {
        Self::Condition(e.to_string())
    }
}

fn entries(list: &OneOrMany, key: &'static str) -> Result<Vec<String>, ConditionError> {
    let items = list.list();
    if items.is_empty() {
        return Err(ConditionError::EmptyList(key));
    }
    items
        .into_iter()
        .map(|s| {
            let s = s.trim();
            if s.is_empty() {
                Err(ConditionError::Empty(key))
            } else {
                Ok(s.to_owned())
            }
        })
        .collect()
}

/// The list as written, for rule listings.
fn shown(list: &OneOrMany) -> String {
    list.list().join(", ")
}

fn parse_kind(s: &str) -> Result<StatementKind, ConditionError> {
    match s.to_ascii_lowercase().as_str() {
        "read" => Ok(StatementKind::Read),
        "write" => Ok(StatementKind::Write),
        "ddl" => Ok(StatementKind::Ddl),
        "unknown" => Ok(StatementKind::Unknown),
        _ => Err(ConditionError::Kind(s.to_owned())),
    }
}

impl Rule for QuarryRule {
    type Target = CallTarget;

    const USER_CLIENTS_REASON: &'static str = "your own `quarry` commands act for you";
    const LIST_HINT: &'static str = " (`quarry policy rules` shows the ids)";

    /// Checked in this order: workspace, resolved, connection, tags, kind.
    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<CallTarget>>>, RuleError> {
        let mut out: Vec<Arc<dyn Condition<CallTarget>>> = Vec::new();
        if let Some(workspace) = self.workspace {
            out.push(Arc::new(Workspace(workspace)));
        }
        if let Some(resolved) = self.resolved {
            out.push(Arc::new(Resolved(resolved)));
        }
        if let Some(list) = &self.connection {
            out.push(Arc::new(Connections(
                entries(list, "connection")?,
                shown(list),
            )));
        }
        if let Some(list) = &self.tags {
            out.push(Arc::new(Tags(entries(list, "tags")?, shown(list))));
        }
        if let Some(list) = &self.kind {
            let kinds = entries(list, "kind")?
                .iter()
                .map(|k| parse_kind(k))
                .collect::<Result<Vec<_>, _>>()?;
            out.push(Arc::new(Kinds(kinds, shown(list))));
        }
        Ok(out)
    }

    /// The first connection, else the first tag.
    fn id_subject(&self) -> Option<String> {
        [&self.connection, &self.tags]
            .into_iter()
            .flatten()
            .find_map(|l| l.list().first().map(|s| (*s).to_owned()))
    }
}

type QuarrySubject<'a> = Subject<'a, CallTarget>;

fn call<'a>(s: &QuarrySubject<'a>) -> Result<&'a CallTarget, String> {
    s.target
        .ok_or_else(|| format!("{} names no workspace", s.action))
}

fn database<'a>(s: &QuarrySubject<'a>) -> Result<&'a super::DbTarget, String> {
    call(s)?
        .db
        .as_ref()
        .ok_or_else(|| format!("{} touches no connection", s.action))
}

/// `workspace = ...`.
#[derive(Debug)]
struct Workspace(WorkspaceMatch);

impl Condition<CallTarget> for Workspace {
    fn check(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let unapproved = call(s)?.unapproved.is_some();
        match (self.0, unapproved) {
            (WorkspaceMatch::Unapproved, true) | (WorkspaceMatch::Approved, false) => Ok(()),
            (WorkspaceMatch::Unapproved, false) => {
                Err("the workspace is approved for agents".to_owned())
            }
            (WorkspaceMatch::Approved, true) => {
                Err("the workspace is not approved for agents".to_owned())
            }
        }
    }

    fn describe(&self) -> String {
        format!("{} workspace", self.0.as_str())
    }

    /// Which workspace isn't approved, and how to approve it.
    fn explain(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Option<String> {
        s.target?.unapproved.clone()
    }
}

/// `resolved = ...`.
#[derive(Debug)]
struct Resolved(bool);

impl Condition<CallTarget> for Resolved {
    fn check(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        match (self.0, call(s)?.resolved) {
            (true, true) | (false, false) => Ok(()),
            (true, false) => Err("what the call names can't be found".to_owned()),
            (false, true) => Err("what the call names exists".to_owned()),
        }
    }

    fn describe(&self) -> String {
        if self.0 { "resolved" } else { "unresolved" }.to_owned()
    }
}

/// `connection = ...`.
#[derive(Debug)]
struct Connections(Vec<String>, String);

impl Condition<CallTarget> for Connections {
    fn check(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let db = database(s)?;
        if self.0.iter().any(|p| wildcard_matches(p, &db.connection)) {
            Ok(())
        } else {
            Err(format!(
                "connection {} is not {}",
                db.connection,
                self.0.join(", ")
            ))
        }
    }

    fn describe(&self) -> String {
        format!("connection {}", self.1)
    }
}

/// `tags = ...`.
#[derive(Debug)]
struct Tags(Vec<String>, String);

impl Condition<CallTarget> for Tags {
    fn check(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let db = database(s)?;
        let tagged = db
            .tags
            .iter()
            .any(|t| self.0.iter().any(|want| t.eq_ignore_ascii_case(want)));
        if tagged {
            Ok(())
        } else {
            Err(format!(
                "connection {} is not tagged {}",
                db.connection,
                self.0.join(", ")
            ))
        }
    }

    fn describe(&self) -> String {
        format!("tagged {}", self.1)
    }
}

/// `kind = ...`.
#[derive(Debug)]
struct Kinds(Vec<StatementKind>, String);

impl Condition<CallTarget> for Kinds {
    fn check(&self, s: &QuarrySubject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let db = database(s)?;
        if self.0.contains(&db.kind) {
            Ok(())
        } else {
            let kinds: Vec<&str> = self.0.iter().map(|k| k.as_str()).collect();
            Err(format!(
                "the call is a {}, not {}",
                db.kind,
                kinds.join(", ")
            ))
        }
    }

    fn describe(&self) -> String {
        format!("kind {}", self.1)
    }
}
