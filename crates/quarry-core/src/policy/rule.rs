//! [`QuarryRule`]: one `[[rule]]` of Quarry's policy files, on the kernel's
//! rule engine ([`windlass_core::policy`]), and its conditions.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::policy::{
    Condition, EffectMatch, Rule, RuleDecision, RuleError, RuleHead, Subject, wildcard_matches,
};

use super::CallTarget;
use crate::classify::StatementKind;

/// A string or a list of strings (`kind = "write"` or `kind = ["write",
/// "ddl"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    /// The entries.
    pub fn list(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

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

/// One `[[rule]]`. Every condition is optional; a rule matches when all of
/// its conditions do, and the first matching rule decides. See the
/// [module docs](super) for the order rules are checked in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuarryRule {
    /// A name for the rule, shown in prompts: lowercase letters, digits,
    /// `-` and `_`. Default: `rule-<position>` (1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Why the rule exists; shown in approval prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `any-agent` (or `*`, the default), `agent`, `agent:<session>`,
    /// `mcp`, `mcp:<client>`, `agent-cli` or `agent-cli:<harness>`. Names
    /// are what the client declares, not authentication.
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub caller: String,
    /// An action id, or a prefix ending in `*` such as `query.*`; `*` (the
    /// default) matches every action.
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub action: String,
    /// The call's side effect: `read`, `write` or `external`. A `query.run`
    /// whose SQL writes counts as at least a write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectMatch>,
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
    /// `approved` or `unapproved`: whether the call's workspace is one the
    /// user approved for agents (`quarry workspace add`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceMatch>,
    /// `false`: what the call names (its workspace, connection or saved
    /// query) can't be found, so there is nothing to decide on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<bool>,
    /// `allow`, `ask` or `deny`.
    pub decision: RuleDecision,
    /// For `ask`: whether "Allow for session" is offered (default `true`;
    /// a grant covers the same connection and statement kind). `false`
    /// asks every time.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub allow_session: bool,
}

impl QuarryRule {
    /// A rule matching everything with `decision`.
    pub fn new(decision: RuleDecision) -> Self {
        Self {
            id: None,
            note: None,
            caller: star(),
            action: star(),
            effect: None,
            connection: None,
            kind: None,
            tags: None,
            workspace: None,
            resolved: None,
            decision,
            allow_session: true,
        }
    }

    /// The conditions in words, e.g. `query.run, kind write, ddl`.
    pub fn conditions_text(&self) -> String {
        windlass_core::policy::describe(self)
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

    fn new(decision: RuleDecision) -> Self {
        Self::new(decision)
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
            out.push(Arc::new(Connections(entries(list, "connection")?)));
        }
        if let Some(list) = &self.tags {
            let tags = entries(list, "tags")?;
            out.push(Arc::new(Tags(tags)));
        }
        if let Some(list) = &self.kind {
            let kinds = entries(list, "kind")?
                .iter()
                .map(|k| parse_kind(k))
                .collect::<Result<Vec<_>, _>>()?;
            out.push(Arc::new(Kinds(kinds)));
        }
        Ok(out)
    }

    fn describe_conditions(&self, parts: &mut Vec<String>) {
        if let Some(workspace) = self.workspace {
            parts.push(format!("{} workspace", workspace.as_str()));
        }
        match self.resolved {
            Some(true) => parts.push("resolved".to_owned()),
            Some(false) => parts.push("unresolved".to_owned()),
            None => {}
        }
        if let Some(list) = &self.connection {
            parts.push(format!("connection {}", list.list().join(", ")));
        }
        if let Some(list) = &self.tags {
            parts.push(format!("tagged {}", list.list().join(", ")));
        }
        if let Some(list) = &self.kind {
            parts.push(format!("kind {}", list.list().join(", ")));
        }
    }

    fn write_conditions(&self, t: &mut toml_edit::Table) {
        if let Some(workspace) = self.workspace {
            t["workspace"] = toml_edit::value(workspace.as_str());
        }
        if let Some(resolved) = self.resolved {
            t["resolved"] = toml_edit::value(resolved);
        }
        for (key, list) in [
            ("connection", &self.connection),
            ("kind", &self.kind),
            ("tags", &self.tags),
        ] {
            match list {
                None => {}
                Some(OneOrMany::One(s)) => t[key] = toml_edit::value(s.as_str()),
                Some(OneOrMany::Many(v)) => {
                    let mut a = toml_edit::Array::new();
                    for s in v {
                        a.push(s.as_str());
                    }
                    t[key] = toml_edit::value(a);
                }
            }
        }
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
}

/// `connection = ...`.
#[derive(Debug)]
struct Connections(Vec<String>);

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
}

/// `tags = ...`.
#[derive(Debug)]
struct Tags(Vec<String>);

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
}

/// `kind = ...`.
#[derive(Debug)]
struct Kinds(Vec<StatementKind>);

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
}
