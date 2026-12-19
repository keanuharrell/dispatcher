//! Quarry's approval policy (the kernel's `ApprovalPolicy` trait).
//!
//! The user's own clients (`Ui`, `Cli`) may run anything. For agents (MCP
//! clients, the built-in agent, coding agents running `quarry`):
//!
//! | what | decision |
//! |---|---|
//! | `secret.*`, `approval.*`, `workspace.add` | deny, always |
//! | anything in a workspace that isn't [known](crate::known) (id and location) | deny |
//! | any call on a connection tagged `prod` | ask, every time (no session grant) |
//! | a read (`connection.test`, `schema.describe`, `query.explain`, a `query.run` that only reads) | allow |
//! | a `query.run` that writes or changes the schema | ask; a session grant covers that connection and kind |
//! | a `query.run` whose SQL is unknown, doesn't parse or calls a function with side effects (`classify::DANGEROUS_FUNCTIONS`) | ask, every time |
//! | `query.list` | allow |
//! | `query.save` | ask; a session grant covers later saves |
//! | `connection.add` | ask, every time |
//! | other actions | by side effect: reads allowed, the rest ask |
//!
//! The policy is also Quarry's target resolver: it returns the [`DbTarget`]
//! it decided on as the kernel's `ApprovalTarget` (shown in approvals under
//! `database`), and handlers read it back with `cx.approved_target()` to
//! refuse running anything else.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windlass_core::action::{
    ActionSpec, ApprovalContext, ApprovalPolicy, ApprovalTarget, Ask, Caller, Decision, GrantScope,
    SideEffect, TargetCheck,
};
use windlass_core::text::{caller_label, effect_word, sanitize};

use crate::classify::{StatementKind, classify};
use crate::known::KnownWorkspaces;
use crate::state::{WORKSPACE_ACTIONS, WorkspaceHandle};
use crate::workspace::Workspace;

/// What a call would touch, resolved before it runs: the connection, its
/// tags and, for `query.run`, the statement kind and the SQL itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbTarget {
    pub connection: String,
    pub tags: Vec<String>,
    pub prod: bool,
    pub kind: StatementKind,
    pub statements: usize,
    /// Functions with side effects the SQL calls (`query.run`), which make
    /// it `unknown`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<String>,
    /// The SQL that will run (`query.run` and `query.explain`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
        functions: Vec::new(),
        sql: None,
    };
    if action == "query.run" || action == "query.explain" {
        let sql = sql_of(workspace, input)?;
        if action == "query.run" {
            let c = classify(connection.file.engine, &sql);
            target.kind = c.kind;
            target.statements = c.statements;
            target.functions = c.functions;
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

/// The key approvals show a [`DbTarget`] under.
pub const TARGET_KEY: &str = "database";

/// The policy. Shares the workspace handle and the known workspaces with
/// the actions.
#[derive(Debug, Clone)]
pub struct QuarryPolicy {
    workspace: Arc<WorkspaceHandle>,
    known: Arc<KnownWorkspaces>,
}

impl QuarryPolicy {
    pub fn new(workspace: Arc<WorkspaceHandle>, known: Arc<KnownWorkspaces>) -> Self {
        Self { workspace, known }
    }

    fn ask(
        prompt: String,
        scope: GrantScope,
        rule: &str,
        reason: String,
        target: Option<&DbTarget>,
    ) -> Decision {
        Decision::AskWith(Box::new(Ask {
            prompt: sanitize(&prompt, 900),
            scope,
            context: Some(ApprovalContext {
                rule: rule.to_owned(),
                reason: sanitize(&reason, 400),
                target: target.map(|t| ApprovalTarget::new(TARGET_KEY, t.clone())),
            }),
        }))
    }
}

impl ApprovalPolicy for QuarryPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.check_with_target(caller, spec, input).0
    }

    fn check_with_target(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Decision, TargetCheck) {
        if caller.acts_for_user() {
            return (Decision::Allow, TargetCheck::NotApplicable);
        }
        let id = spec.id.as_str();
        let who = caller_label(caller);
        if id.starts_with("secret.") {
            return (
                Decision::Deny(format!(
                    "{who} cannot run {id}: passwords are set by the user only"
                )),
                TargetCheck::NotApplicable,
            );
        }
        // Approving a workspace for agents is the user's call.
        if id == "workspace.add" {
            return (
                Decision::Deny(format!(
                    "{who} cannot run {id}: only the user approves workspaces for agents"
                )),
                TargetCheck::NotApplicable,
            );
        }
        // Only workspaces the user approved, at the place they approved
        // them: never one an agent wrote, nor a copy of a real one.
        if WORKSPACE_ACTIONS.contains(&id)
            && let Ok(workspace) = self.workspace.open_for(input)
            && let Err(why) = self.known.check(&workspace)
        {
            return (
                Decision::Deny(format!("{who} cannot run {id}: {why}")),
                TargetCheck::NotApplicable,
            );
        }
        // Or an agent could approve its own call.
        if id.starts_with("approval.") {
            return (
                Decision::Deny(format!(
                    "{who} cannot run {id}: approvals are answered by the user only"
                )),
                TargetCheck::NotApplicable,
            );
        }
        // Writes to the workspace: show what would be written.
        match id {
            "query.save" => {
                let name = input.get("name").and_then(Value::as_str).unwrap_or("?");
                let sql = input.get("sql").and_then(Value::as_str).unwrap_or("");
                let overwrite = input
                    .get("overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let verb = if overwrite {
                    "save (replacing)"
                } else {
                    "save"
                };
                return (
                    Self::ask(
                        format!(
                            "{who} wants to {verb} queries/{name}.sql: {}",
                            summary(sql, 300)
                        ),
                        GrantScope::Action,
                        "builtin:query-save",
                        "saved queries are run by people later: saving one asks".to_owned(),
                        None,
                    ),
                    TargetCheck::NotApplicable,
                );
            }
            "connection.add" => {
                let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("");
                let mut what = format!("{:?} ({}", text("name"), text("engine"));
                for key in ["host", "database", "user", "path"] {
                    if !text(key).is_empty() {
                        what.push_str(&format!(", {key} {}", text(key)));
                    }
                }
                let tags: Vec<&str> = input
                    .get("tags")
                    .and_then(Value::as_array)
                    .map(|t| t.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                what.push_str(&format!(
                    ", tags [{}])",
                    if tags.is_empty() {
                        "none".to_owned()
                    } else {
                        tags.join(", ")
                    }
                ));
                return (
                    Self::ask(
                        format!("{who} wants to add the connection {what}"),
                        GrantScope::Never,
                        "builtin:connection-add",
                        "a new connection decides what agents can reach: asks every time"
                            .to_owned(),
                        None,
                    ),
                    TargetCheck::NotApplicable,
                );
            }
            _ => {}
        }
        let target = match self.workspace.open_for(input) {
            Ok(workspace) => resolve(&workspace, id, input),
            Err(e) => Err(e.to_string()),
        };
        let target = match target {
            Ok(target) => target,
            // The handler resolves again and reports the error properly;
            // until then, nothing to approve. `Unresolved` makes a target
            // that appears in between (a connection file created during the
            // call) a conflict rather than an unchecked run.
            Err(_) => return (Decision::Allow, TargetCheck::Unresolved),
        };
        let Some(target) = target else {
            let decision = match spec.side_effect {
                SideEffect::Read => Decision::Allow,
                SideEffect::Write | SideEffect::External => Self::ask(
                    format!("{who} wants to run {id} ({})", spec.title),
                    GrantScope::Action,
                    "builtin:ask",
                    format!("{} actions ask", effect_word(spec.side_effect)),
                    None,
                ),
            };
            return (decision, TargetCheck::NotApplicable);
        };
        let check = TargetCheck::Resolved(ApprovalTarget::new(TARGET_KEY, target.clone()));
        let what = target.describe();
        let decision = if target.prod {
            Self::ask(
                format!("{who} wants to run {id}, {what}"),
                GrantScope::Never,
                "builtin:prod",
                format!(
                    "connection {:?} is tagged prod: every agent call asks",
                    target.connection
                ),
                Some(&target),
            )
        } else {
            match target.kind {
                StatementKind::Read => Decision::Allow,
                StatementKind::Write | StatementKind::Ddl => Self::ask(
                    format!("{who} wants to run {what}"),
                    GrantScope::Key(format!("{}:{}", target.connection, target.kind)),
                    &format!("builtin:{}", target.kind),
                    format!("{} statements ask", target.kind),
                    Some(&target),
                ),
                StatementKind::Unknown => Self::ask(
                    format!("{who} wants to run {what}"),
                    GrantScope::Never,
                    "builtin:unknown",
                    if target.functions.is_empty() {
                        "statements Quarry can't classify ask every time".to_owned()
                    } else {
                        format!(
                            "it calls functions with side effects ({}): asks every time",
                            target.functions.join(", ")
                        )
                    },
                    Some(&target),
                ),
            }
        };
        (decision, check)
    }
}
