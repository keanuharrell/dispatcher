//! Quarry's approval policy (the kernel's `ApprovalPolicy` trait).
//!
//! The user's own clients (`Ui`, `Cli`) may run anything. For agents (MCP
//! clients, the built-in agent, coding agents running `quarry`):
//!
//! | what | decision |
//! |---|---|
//! | `secret.*` | deny, always |
//! | any call on a connection tagged `prod` | ask, every time (no session grant) |
//! | a read (`connection.test`, `schema.describe`, `query.explain`, a `query.run` that only reads) | allow |
//! | a `query.run` that writes or changes the schema | ask; a session grant covers that connection and kind |
//! | a `query.run` whose SQL is unknown or doesn't parse | ask, every time |
//! | other actions | by side effect: reads allowed, the rest ask |
//!
//! The kernel's policy API knows only HTTP targets (`RequestTarget`,
//! `TargetCheck`), so the target Quarry decided on ([`DbTarget`]) travels to
//! the handler through [`TargetLedger`] instead. See
//! `docs/plans/quarry-friction.md`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use dispatcher_core::action::{
    ActionSpec, ApprovalContext, ApprovalPolicy, AskRequest, Caller, Decision, GrantScope,
    SideEffect,
};
use dispatcher_core::policy::{caller_label, caller_text, sanitize};
use serde_json::Value;

use crate::classify::{StatementKind, classify};
use crate::state::WorkspaceHandle;
use crate::workspace::Workspace;

/// What a call would touch, resolved before it runs: the connection, its
/// tags and, for `query.run`, the statement kind and the SQL itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbTarget {
    pub connection: String,
    pub tags: Vec<String>,
    pub prod: bool,
    pub kind: StatementKind,
    pub statements: usize,
    /// The SQL that will run (`query.run` and `query.explain`).
    pub sql: Option<String>,
}

impl DbTarget {
    /// One line for prompts: `a write on "app" (prod): UPDATE users SET ...`.
    pub fn describe(&self) -> String {
        let prod = if self.prod { " (tagged prod)" } else { "" };
        match &self.sql {
            Some(sql) => format!(
                "{} {} on {:?}{prod}: {}",
                article(self.kind),
                self.kind,
                self.connection,
                summary(sql, 300)
            ),
            None => format!("connection {:?}{prod}", self.connection),
        }
    }
}

fn article(kind: StatementKind) -> &'static str {
    match kind {
        StatementKind::Unknown => "an",
        _ => "a",
    }
}

/// `sql` on one line, at most `max` characters.
pub fn summary(sql: &str, max: usize) -> String {
    let flat = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    sanitize(&flat, max)
}

/// Actions that take a `connection` and touch it.
const CONNECTION_ACTIONS: &[&str] = &[
    "connection.test",
    "schema.describe",
    "query.run",
    "query.explain",
];

/// Resolves the target of `action` with `input`, reading the workspace
/// from disk. `Ok(None)`: the action touches no connection.
pub fn resolve(
    workspace: &Workspace,
    action: &str,
    input: &Value,
) -> Result<Option<DbTarget>, String> {
    if !CONNECTION_ACTIONS.contains(&action) {
        return Ok(None);
    }
    let name = input
        .get("connection")
        .and_then(Value::as_str)
        .ok_or("no connection in the input")?;
    let connection = workspace.connection(name).map_err(|e| e.to_string())?;
    let mut target = DbTarget {
        connection: connection.name.clone(),
        prod: connection.is_prod(),
        tags: connection.file.tags.clone(),
        kind: StatementKind::Read,
        statements: 0,
        sql: None,
    };
    if action == "query.run" || action == "query.explain" {
        let sql = sql_of(workspace, input)?;
        if action == "query.run" {
            let c = classify(connection.file.engine, &sql);
            target.kind = c.kind;
            target.statements = c.statements;
        }
        target.sql = Some(sql);
    }
    Ok(Some(target))
}

/// The SQL of a `query.run`/`query.explain` input: `sql`, or the saved
/// query `query`.
pub fn sql_of(workspace: &Workspace, input: &Value) -> Result<String, String> {
    match (
        input.get("sql").and_then(Value::as_str),
        input.get("query").and_then(Value::as_str),
    ) {
        (Some(sql), None) => Ok(sql.to_owned()),
        (None, Some(query)) => workspace.saved_query(query).map_err(|e| e.to_string()),
        (Some(_), Some(_)) => Err("give either `sql` or `query`, not both".to_owned()),
        (None, None) => Err("give `sql` or `query` (a saved query name)".to_owned()),
    }
}

/// The targets the policy decided on, by caller and input, for the handler
/// to compare with what it is about to run (a saved query or connection
/// file edited while an approval was pending must not run unapproved).
///
/// A stand-in for the kernel carrying a generic target from the policy to
/// the handler, which today it does only for HTTP (`TargetCheck`).
#[derive(Debug, Default)]
pub struct TargetLedger {
    map: Mutex<HashMap<String, Option<DbTarget>>>,
}

impl TargetLedger {
    fn key(caller: &Caller, action: &str, input: &Value) -> String {
        format!(
            "{}\u{0}{action}\u{0}{}",
            caller_text(caller),
            canonical(input)
        )
    }

    fn record(&self, caller: &Caller, action: &str, input: &Value, target: Option<DbTarget>) {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(Self::key(caller, action, input), target);
    }

    /// Takes the target recorded for this call. `None`: nothing was recorded
    /// (a user's own client, which the policy doesn't resolve for).
    pub fn take(&self, caller: &Caller, action: &str, input: &Value) -> Option<Option<DbTarget>> {
        self.map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&Self::key(caller, action, input))
    }
}

/// The policy. Shares the workspace handle and the ledger with the actions.
#[derive(Debug, Clone)]
pub struct QuarryPolicy {
    workspace: Arc<WorkspaceHandle>,
    ledger: Arc<TargetLedger>,
}

impl QuarryPolicy {
    pub fn new(workspace: Arc<WorkspaceHandle>, ledger: Arc<TargetLedger>) -> Self {
        Self { workspace, ledger }
    }

    fn ask(prompt: String, scope: GrantScope, rule: &str, reason: String) -> Decision {
        Decision::AskWith(Box::new(AskRequest {
            prompt: sanitize(&prompt, 900),
            scope,
            context: Some(ApprovalContext {
                rule: rule.to_owned(),
                reason: sanitize(&reason, 400),
                // HTTP-only (`RequestTarget`): nothing to put here for a
                // database. The target is in the prompt and the reason.
                request: None,
            }),
        }))
    }
}

impl ApprovalPolicy for QuarryPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        if caller.acts_for_user() {
            return Decision::Allow;
        }
        let id = spec.id.as_str();
        let who = caller_label(caller);
        if id.starts_with("secret.") {
            return Decision::Deny(format!(
                "{who} cannot run {id}: passwords are set by the user only"
            ));
        }
        let target = match self.workspace.open() {
            Ok(workspace) => resolve(&workspace, id, input),
            Err(e) => Err(e.to_string()),
        };
        let target = match target {
            Ok(target) => target,
            // The handler resolves again and reports the error properly;
            // until then, nothing to approve. Record that, so a target that
            // appears in between (a connection file created during the
            // call) is refused rather than run unchecked.
            Err(_) => {
                self.ledger.record(caller, id, input, None);
                return Decision::Allow;
            }
        };
        self.ledger.record(caller, id, input, target.clone());
        let Some(target) = target else {
            return match spec.side_effect {
                SideEffect::Read => Decision::Allow,
                SideEffect::Write | SideEffect::External => Self::ask(
                    format!("{who} wants to run {id} ({})", spec.title),
                    GrantScope::Action,
                    "builtin:ask",
                    format!("{} actions ask", effect(spec.side_effect)),
                ),
            };
        };
        let what = target.describe();
        if target.prod {
            return Self::ask(
                format!("{who} wants to run {id}, {what}"),
                GrantScope::Never,
                "builtin:prod",
                format!(
                    "connection {:?} is tagged prod: every agent call asks",
                    target.connection
                ),
            );
        }
        match target.kind {
            StatementKind::Read => Decision::Allow,
            StatementKind::Write | StatementKind::Ddl => Self::ask(
                format!("{who} wants to run {what}"),
                GrantScope::Key(format!("{}:{}", target.connection, target.kind)),
                &format!("builtin:{}", target.kind),
                format!("{} statements ask", target.kind),
            ),
            StatementKind::Unknown => Self::ask(
                format!("{who} wants to run {what}"),
                GrantScope::Never,
                "builtin:unknown",
                "statements Quarry can't classify ask every time".to_owned(),
            ),
        }
    }
}

/// `value` as text with object keys sorted and `null` members dropped, so
/// the policy's raw input and the handler's re-serialized typed input give
/// the same key.
fn canonical(value: &Value) -> String {
    fn walk(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map
                    .iter()
                    .filter(|(_, v)| !v.is_null())
                    .map(|(k, _)| k)
                    .collect();
                keys.sort();
                out.push('{');
                for (i, key) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(key.clone()).to_string());
                    out.push(':');
                    if let Some(v) = map.get(key) {
                        walk(v, out);
                    }
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    walk(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    walk(value, &mut out);
    out
}

fn effect(side_effect: SideEffect) -> &'static str {
    match side_effect {
        SideEffect::Read => "read",
        SideEffect::Write => "write",
        SideEffect::External => "external",
    }
}
