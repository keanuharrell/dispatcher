//! Quarry's approval policy, on the kernel's rule engine
//! ([`windlass_core::policy::PolicyEngine`] of [`QuarryRule`]s).
//!
//! The user's own clients (`Ui`, `Cli`) may run anything. For agents (MCP
//! clients, the built-in agent, coding agents running `quarry`), rules are
//! checked in this order and the first match decides:
//!
//! 1. the fixed rules ([`FIXED_RULES`], `fixed.toml`), which no file can
//!    change;
//! 2. the user's `policy.toml` (`$QUARRY_POLICY_FILE`, else
//!    `<config dir>/quarry/policy.toml`), if any;
//! 3. the built-in rules ([`BUILTIN_RULES`], `builtin.toml`).
//!
//! | rule | what | decision |
//! |---|---|---|
//! | `fixed:secrets` | `secret.*` | deny |
//! | `fixed:workspace-add` | `workspace.add` | deny |
//! | `fixed:known-workspaces` | a workspace that isn't [known](crate::known) (id and location) | deny |
//! | `fixed:approvals` | `approval.*` | deny |
//! | `fixed:policy` | `policy.*` (`policy.rules`, `policy.test`) | deny |
//! | `builtin:query-save` | `query.save` | ask; a session grant covers later saves |
//! | `builtin:connection-add` | `connection.add` | ask, every time |
//! | `builtin:unresolved` | the workspace, connection or saved query named doesn't exist | allow (the action reports why) |
//! | `builtin:prod` | any call on a connection tagged `prod` or `production` | ask, every time |
//! | `builtin:reads` | a read (`connection.test`, `schema.describe`, `query.explain`, a `query.run` that only reads) | allow |
//! | `builtin:write`, `builtin:ddl` | a `query.run` that writes or changes the schema | ask; a session grant covers that connection and kind |
//! | `builtin:unknown` | a `query.run` whose SQL is unknown, doesn't parse or calls a function with side effects (`classify::DANGEROUS_FUNCTIONS`) | ask, every time |
//! | `builtin:read-actions` | other actions that only read (`connection.list`, `query.list`) | allow |
//! | `builtin:ask` | anything else | ask |
//!
//! What a call touches is worked out before the policy decides, by a
//! resolver ([`resolve_call`]): the workspace (and
//! whether the user approved it), the connection, its tags and, for
//! `query.run`, the statement kind. A `query.run` whose SQL writes reports
//! that effect ([`ApprovalTarget::with_effect`]). The policy hands the
//! [`DbTarget`] it decided on to the handler (`cx.approved_target()`),
//! which refuses to run anything else, and shows it in approvals under
//! `database`. The kernel's [`EnginePolicy`] does the rest; [`Words`] are
//! Quarry's prompts, reasons and grant keys.

pub mod actions;
mod rule;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windlass_core::action::{
    ActionError, ApprovalTarget, ResolveContext, ResolveFn, SideEffect, TargetCheck,
};
use windlass_core::policy::{Call, EnginePolicy, PolicyEngine, PolicyHooks};
use windlass_core::text::{caller_label, effect_word, sanitize};

pub use rule::{QuarryRule, WorkspaceMatch};
pub use windlass_core::policy::OneOrMany;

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

    /// What the call does to the database: a write for statements that
    /// write, change the schema or can't be classified.
    pub fn effect(&self) -> SideEffect {
        match self.kind {
            StatementKind::Read => SideEffect::Read,
            StatementKind::Write | StatementKind::Ddl | StatementKind::Unknown => SideEffect::Write,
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

/// Resolves the database target of `action` with `input`, reading the
/// workspace from disk. `Ok(None)`: the action touches no connection.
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

/// What the rules match an agent's call against: its workspace, whether
/// what it names exists, and the database target. The resolver builds it;
/// handlers and approvals get only [`db`](Self::db) ([`Words::hand_off`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallTarget {
    /// Why the call's workspace isn't one the user approved for agents;
    /// `None` when it is, or when the action names none.
    pub unapproved: Option<String>,
    /// Whether the workspace, connection and saved query the call names
    /// were found.
    pub resolved: bool,
    /// The connection the call touches.
    pub db: Option<DbTarget>,
    /// What the call would do, for prompts (`save queries/top.sql: ...`),
    /// when the action says more than its title.
    pub summary: Option<String>,
}

/// The actions [`resolve_call`] works out a target for: every action that
/// reads a workspace, and `workspace.init`.
pub const RESOLVED_ACTIONS: &[&str] = &[
    "connection.add",
    "connection.list",
    "connection.test",
    "query.explain",
    "query.list",
    "query.run",
    "query.save",
    "schema.describe",
    "secret.delete",
    "secret.set",
    "workspace.init",
];

/// What an agent's call of `action` with `input` would touch, reading the
/// workspace it names (else the connection's `client_root`, else
/// `handle`'s) from disk. Never reads a secret.
pub fn resolve_call(
    handle: &WorkspaceHandle,
    known: &KnownWorkspaces,
    action: &str,
    input: &Value,
    client_root: Option<&Path>,
) -> CallTarget {
    let mut call = CallTarget {
        unapproved: None,
        resolved: false,
        db: None,
        summary: summary_of(action, input),
    };
    let Ok(workspace) = handle.open_for(input, client_root) else {
        // The action opens it again and reports the error.
        return call;
    };
    if WORKSPACE_ACTIONS.contains(&action) {
        call.unapproved = known.check(&workspace).err();
    }
    if let Ok(db) = resolve(&workspace, action, input) {
        call.resolved = true;
        call.db = db;
    }
    call
}

/// The prompt text of the actions that write to the workspace: what would
/// be written.
fn summary_of(action: &str, input: &Value) -> Option<String> {
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or("");
    match action {
        "query.save" => {
            let overwrite = input
                .get("overwrite")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verb = if overwrite {
                "save (replacing)"
            } else {
                "save"
            };
            let name = input.get("name").and_then(Value::as_str).unwrap_or("?");
            Some(format!(
                "{verb} queries/{name}.sql: {}",
                summary(text("sql"), 300)
            ))
        }
        "connection.add" => {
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
            Some(format!("add the connection {what}"))
        }
        _ => None,
    }
}

/// The resolver of every action in [`RESOLVED_ACTIONS`]: [`resolve_call`]
/// on the registry's workspace handle and known workspaces.
fn resolve_target(cx: &ResolveContext<'_>, input: &Value) -> Result<TargetCheck, ActionError> {
    let handle = cx.service::<WorkspaceHandle>()?;
    let known = cx.service::<KnownWorkspaces>()?;
    let call = resolve_call(
        &handle,
        &known,
        cx.spec().id.as_str(),
        input,
        cx.client_root(),
    );
    let effect = call.db.as_ref().map(DbTarget::effect);
    let mut target = ApprovalTarget::new(TARGET_KEY, call);
    if let Some(effect) = effect {
        target = target.with_effect(effect);
    }
    Ok(TargetCheck::Resolved(target))
}

/// Quarry's rule engine.
pub type QuarryEngine = PolicyEngine<QuarryRule>;

/// Quarry's approval policy.
pub type QuarryPolicy = EnginePolicy<QuarryRule>;

/// The fixed rules, as data.
pub const FIXED_RULES: &str = include_str!("fixed.toml");

/// The built-in rules, as data.
pub const BUILTIN_RULES: &str = include_str!("builtin.toml");

/// The engine with Quarry's fixed and built-in rules, and no user rules.
pub fn engine() -> QuarryEngine {
    PolicyEngine::from_rule_files(FIXED_RULES, BUILTIN_RULES)
}

/// The policy: the fixed and built-in rules, the user's rules from the
/// policy file at `user_file` if any (missing: none; re-read when it
/// changes; a file that doesn't parse keeps the last good rules), the
/// resolver and Quarry's [`Words`].
pub fn policy(user_file: Option<PathBuf>) -> QuarryPolicy {
    let engine = match user_file {
        Some(path) => engine().with_file(path),
        None => engine(),
    };
    EnginePolicy::new(engine)
        .hooks(Words)
        .resolve(RESOLVED_ACTIONS, ResolveFn(resolve_target))
}

/// Quarry's prompts, reasons and grant keys.
#[derive(Debug, Clone, Copy)]
pub struct Words;

impl PolicyHooks<QuarryRule> for Words {
    /// What would be saved or added, else the database target, else the
    /// action's title.
    fn prompt(&self, call: &Call<'_, CallTarget>) -> String {
        let who = caller_label(call.caller);
        let id = &call.spec.id;
        let db = call.target.and_then(|c| c.db.as_ref());
        match (call.target.and_then(|c| c.summary.as_deref()), db) {
            (Some(what), _) => format!("{who} wants to {what}"),
            (None, Some(db)) if db.prod => format!("{who} wants to run {id}, {}", db.describe()),
            (None, Some(db)) => format!("{who} wants to run {}", db.describe()),
            (None, None) => format!("{who} wants to run {id} ({})", call.spec.title),
        }
    }

    /// The call's specifics for the rules whose reason depends on it.
    fn reason(&self, call: &Call<'_, CallTarget>) -> String {
        let db = call.target.and_then(|c| c.db.as_ref());
        match (call.evaluation.rule.as_str(), db) {
            ("builtin:prod", Some(db)) => format!(
                "connection {:?} is tagged prod: every agent call asks",
                db.connection
            ),
            ("builtin:unknown", Some(db)) if !db.functions.is_empty() => format!(
                "it calls functions with side effects ({}): asks every time",
                db.functions.join(", ")
            ),
            ("builtin:ask", _) => format!("{} actions ask", effect_word(call.spec.side_effect)),
            _ => call.evaluation.reason.clone(),
        }
    }

    /// A session grant covers the same connection and statement kind.
    fn grant_key(&self, call: &Call<'_, CallTarget>) -> Option<String> {
        let db = call.target?.db.as_ref()?;
        Some(format!("{}:{}", db.connection, db.kind))
    }

    /// What the handler checks it runs: the database target decided on.
    fn hand_off(&self, call: &CallTarget, _resolved: ApprovalTarget) -> TargetCheck {
        match &call.db {
            _ if !call.resolved => TargetCheck::Unresolved,
            Some(db) => TargetCheck::Resolved(
                ApprovalTarget::new(TARGET_KEY, db.clone()).with_effect(db.effect()),
            ),
            None => TargetCheck::NotApplicable,
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use windlass_core::action::Caller;
    use windlass_core::policy::{PolicyFile, RuleDecision, RuleSource, Subject, describe};

    use super::*;

    #[test]
    fn the_rule_files_parse() {
        let fixed = PolicyFile::<QuarryRule>::parse(FIXED_RULES, RuleSource::Fixed).unwrap();
        let builtin = PolicyFile::<QuarryRule>::parse(BUILTIN_RULES, RuleSource::Builtin).unwrap();
        let ids =
            |f: &PolicyFile<QuarryRule>| f.rules.iter().map(|r| r.reference()).collect::<Vec<_>>();
        assert_eq!(
            ids(&fixed),
            [
                "fixed:secrets",
                "fixed:workspace-add",
                "fixed:known-workspaces",
                "fixed:approvals",
                "fixed:policy"
            ]
        );
        assert_eq!(
            ids(&builtin),
            [
                "builtin:query-save",
                "builtin:connection-add",
                "builtin:unresolved",
                "builtin:prod",
                "builtin:reads",
                "builtin:write",
                "builtin:ddl",
                "builtin:unknown",
                "builtin:read-actions",
                "builtin:ask"
            ]
        );
        assert_eq!(
            builtin.rules.last().unwrap().rule(),
            &{
                let mut r = QuarryRule::new(RuleDecision::Ask);
                r.id = Some("ask".into());
                r.note = Some("other actions ask".into());
                r
            },
            "the last built-in rule matches everything"
        );
    }

    #[test]
    fn rules_parse_and_explain_themselves() {
        let engine = engine()
            .with_toml(
                r#"
                [[rule]]
                id = "eu-writes"
                caller = "mcp"
                connection = ["eu-*"]
                kind = ["write", "ddl"]
                decision = "deny"
                note = "no writes to the EU replicas over MCP"
                "#,
            )
            .unwrap();
        let caller = Caller::Mcp {
            client: "cursor".into(),
        };
        let call = |connection: &str, kind| CallTarget {
            unapproved: None,
            resolved: true,
            db: Some(DbTarget {
                connection: connection.into(),
                tags: vec![],
                prod: false,
                kind,
                statements: 1,
                functions: vec![],
                sql: Some("x".into()),
            }),
            summary: None,
        };
        let explain = |c: &CallTarget| {
            let subject = Subject {
                caller: &caller,
                action: "query.run",
                effect: SideEffect::External,
                target: Some(c),
            };
            engine.explain(&subject, None)
        };
        let eu = call("eu-1", StatementKind::Ddl);
        let explained = explain(&eu);
        assert_eq!(explained.evaluation.rule, "user:eu-writes");
        assert_eq!(explained.evaluation.decision, RuleDecision::Deny);
        let us = call("us-1", StatementKind::Write);
        let explained = explain(&us);
        assert_eq!(explained.evaluation.rule, "builtin:write");
        let step = explained
            .trace
            .iter()
            .find(|s| s.rule == "user:eu-writes")
            .unwrap();
        assert_eq!(step.why_not, "connection us-1 is not eu-*");

        for bad in [
            "[[rule]]\nkind = \"delete\"\ndecision = \"ask\"",
            "[[rule]]\ntags = []\ndecision = \"ask\"",
            "[[rule]]\nworkspace = \"maybe\"\ndecision = \"ask\"",
            "[[rule]]\nhost = \"x\"\ndecision = \"ask\"",
        ] {
            assert!(super::engine().with_toml(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn new_rules_are_written_with_quarrys_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        let engine = engine().with_file(&path);
        let mut rule = QuarryRule::new(RuleDecision::Allow);
        rule.connection = Some(OneOrMany::One("scratch".into()));
        rule.kind = Some(OneOrMany::Many(vec!["write".into(), "ddl".into()]));
        let added = engine.add_rule(rule, true).unwrap();
        assert_eq!(added.id.as_deref(), Some("allow-scratch"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "[[rule]]\nid = \"allow-scratch\"\nconnection = \"scratch\"\nkind = [\"write\", \"ddl\"]\ndecision = \"allow\"\n"
        );
        assert_eq!(engine.user_rules().len(), 1);
        assert_eq!(describe(&added), "connection scratch, kind write, ddl");
    }
}
