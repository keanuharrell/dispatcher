//! Pins Quarry's approval decisions: a table of (caller, action, input,
//! connection tags) cases and what the registry did with each, through the
//! public pipeline (resolver, policy, broker, handler). It must keep passing
//! whatever implements the policy.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use quarry_core::{
    ApprovalBroker, ConnectionFile, Engine, KnownWorkspaces, Options, Registry, Workspace,
    WorkspaceHandle,
};
use serde_json::{Value, json};
use windlass_core::action::{ApprovalDecision, Caller, Invocation};
use windlass_core::secrets::MemorySecretStore;

fn user() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn agent() -> Caller {
    Caller::AgentCli {
        harness: "claude-code".into(),
    }
}

fn mcp() -> Caller {
    Caller::Mcp {
        client: "cursor".into(),
    }
}

fn sqlite(path: &str, tags: &[&str]) -> ConnectionFile {
    ConnectionFile {
        engine: Engine::Sqlite,
        host: None,
        port: None,
        database: None,
        user: None,
        path: Some(path.into()),
        sslmode: None,
        tags: tags.iter().map(|t| (*t).to_owned()).collect(),
    }
}

struct Fixture {
    _dirs: Vec<tempfile::TempDir>,
    rogue: String,
    elsewhere: String,
    registry: Arc<Registry>,
    broker: ApprovalBroker,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::init(dir.path(), Some("pinned")).unwrap();
    workspace
        .write_connection("local", &sqlite("app.db", &["dev"]))
        .unwrap();
    workspace
        .write_connection("live", &sqlite("app.db", &["prod"]))
        .unwrap();
    workspace
        .write_connection("stage", &sqlite("app.db", &["Production", "eu"]))
        .unwrap();
    std::fs::write(dir.path().join("queries/purge.sql"), "DELETE FROM t").unwrap();
    // An empty file is an empty SQLite database.
    std::fs::write(dir.path().join("app.db"), "").unwrap();
    // A workspace the user never approved, with its own connection.
    let rogue_dir = tempfile::tempdir().unwrap();
    let rogue = Workspace::init(rogue_dir.path(), Some("rogue")).unwrap();
    rogue
        .write_connection("local", &sqlite("app.db", &[]))
        .unwrap();
    let elsewhere = tempfile::tempdir().unwrap();

    let known = Arc::new(KnownWorkspaces::memory());
    known.add(&workspace).unwrap();
    let broker = ApprovalBroker::interactive();
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::new(dir.path()),
        secrets: Arc::new(MemorySecretStore::new()),
        known,
        policy_file: None,
        audit: None,
        approvals: Some(broker.clone()),
    })
    .unwrap();
    Fixture {
        rogue: std::fs::canonicalize(rogue.root())
            .unwrap()
            .display()
            .to_string(),
        elsewhere: elsewhere.path().join("new").display().to_string(),
        _dirs: vec![dir, rogue_dir, elsewhere],
        registry,
        broker,
    }
}

impl Fixture {
    /// What happened to the call, in one line. An ask is answered with
    /// `answer`.
    async fn outcome(
        &self,
        caller: Caller,
        action: &str,
        input: Value,
        answer: ApprovalDecision,
    ) -> String {
        let call = {
            let registry = Arc::clone(&self.registry);
            let action = action.to_owned();
            tokio::spawn(async move {
                registry
                    .invoke(Invocation::new(action, input, caller))
                    .await
            })
        };
        let mut asked = None;
        for _ in 0..1000 {
            if call.is_finished() {
                break;
            }
            if let Some(p) = self.broker.pending().into_iter().next() {
                let context = p.context.as_ref().unwrap();
                asked = Some(format!(
                    "ask {} scope={} target={}: {} | {}",
                    context.rule,
                    if p.grantable {
                        p.grant_scope.clone().unwrap_or_else(|| "action".into())
                    } else {
                        "never".into()
                    },
                    context
                        .target
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), |t| t.key().to_owned()),
                    p.summary,
                    context.reason,
                ));
                self.broker
                    .respond(
                        self.registry.events(),
                        &p.approval_id,
                        answer,
                        None,
                        &user(),
                    )
                    .unwrap();
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let result = call.await.unwrap();
        if let Some(asked) = asked {
            return asked;
        }
        match result {
            Ok(_) => "allow".to_owned(),
            Err(e) => {
                let code = serde_json::to_value(e.code).unwrap();
                let code = code.as_str().unwrap();
                if code == "denied" {
                    format!("deny: {}", e.message)
                } else {
                    format!("allow, then {code}")
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn quarrys_policy_decisions_are_pinned() {
    let f = fixture();
    let deny = ApprovalDecision::Deny;
    let cases: Vec<(&str, Caller, &str, Value, &str)> = vec![
        // Reads on untagged and dev connections.
        (
            "read",
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT 1" }),
            "allow",
        ),
        (
            "explain",
            agent(),
            "query.explain",
            json!({ "connection": "local", "sql": "SELECT 1" }),
            "allow",
        ),
        (
            "describe",
            mcp(),
            "schema.describe",
            json!({ "connection": "local" }),
            "allow",
        ),
        (
            "test",
            agent(),
            "connection.test",
            json!({ "connection": "local" }),
            "allow",
        ),
        ("list", mcp(), "connection.list", json!({}), "allow"),
        ("queries", agent(), "query.list", json!({}), "allow"),
        // Writes, DDL and unknown statements.
        (
            "write",
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "DELETE FROM t" }),
            "ask builtin:write scope=local:write target=database: Claude Code (via the CLI) \
             wants to run a write on \"local\": DELETE FROM t | write statements ask",
        ),
        (
            "write over MCP",
            mcp(),
            "query.run",
            json!({ "connection": "local", "sql": "UPDATE t SET a = 1" }),
            "ask builtin:write scope=local:write target=database: MCP client \"cursor\" wants \
             to run a write on \"local\": UPDATE t SET a = 1 | write statements ask",
        ),
        (
            "ddl",
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "DROP TABLE t" }),
            "ask builtin:ddl scope=local:ddl target=database: Claude Code (via the CLI) wants \
             to run a ddl on \"local\": DROP TABLE t | ddl statements ask",
        ),
        (
            "saved write",
            agent(),
            "query.run",
            json!({ "connection": "local", "query": "purge" }),
            "ask builtin:write scope=local:write target=database: Claude Code (via the CLI) \
             wants to run a write on \"local\": DELETE FROM t | write statements ask",
        ),
        (
            "unknown",
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "VACUUM" }),
            "ask builtin:unknown scope=never target=database: Claude Code (via the CLI) wants \
             to run an unknown on \"local\": VACUUM | statements Quarry can't classify ask \
             every time",
        ),
        (
            "side effects",
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT pg_terminate_backend(1)" }),
            "ask builtin:unknown scope=never target=database: Claude Code (via the CLI) wants \
             to run an unknown on \"local\": SELECT pg_terminate_backend(1) | it calls \
             functions with side effects (pg_terminate_backend): asks every time",
        ),
        // Connections tagged prod (or Production) ask every time.
        (
            "prod read",
            agent(),
            "query.run",
            json!({ "connection": "live", "sql": "SELECT 1" }),
            "ask builtin:prod scope=never target=database: Claude Code (via the CLI) wants to \
             run query.run, a read on \"live\" (tagged prod): SELECT 1 | connection \"live\" is \
             tagged prod: every agent call asks",
        ),
        (
            "production write",
            mcp(),
            "query.run",
            json!({ "connection": "stage", "sql": "DELETE FROM t" }),
            "ask builtin:prod scope=never target=database: MCP client \"cursor\" wants to run \
             query.run, a write on \"stage\" (tagged prod): DELETE FROM t | connection \"stage\" \
             is tagged prod: every agent call asks",
        ),
        (
            "prod describe",
            agent(),
            "schema.describe",
            json!({ "connection": "live" }),
            "ask builtin:prod scope=never target=database: Claude Code (via the CLI) wants to \
             run schema.describe, connection \"live\" (tagged prod) | connection \"live\" is \
             tagged prod: every agent call asks",
        ),
        (
            "prod explain",
            agent(),
            "query.explain",
            json!({ "connection": "live", "sql": "SELECT 1" }),
            "ask builtin:prod scope=never target=database: Claude Code (via the CLI) wants to \
             run query.explain, a read on \"live\" (tagged prod): SELECT 1 | connection \"live\" \
             is tagged prod: every agent call asks",
        ),
        (
            "prod test",
            agent(),
            "connection.test",
            json!({ "connection": "live" }),
            "ask builtin:prod scope=never target=database: Claude Code (via the CLI) wants to \
             run connection.test, connection \"live\" (tagged prod) | connection \"live\" is \
             tagged prod: every agent call asks",
        ),
        // Workspace writes.
        (
            "save",
            agent(),
            "query.save",
            json!({ "name": "top", "sql": "SELECT 1" }),
            "ask builtin:query-save scope=action target=-: Claude Code (via the CLI) wants to \
             save queries/top.sql: SELECT 1 | saved queries are run by people later: saving \
             one asks",
        ),
        (
            "save over",
            agent(),
            "query.save",
            json!({ "name": "purge", "sql": "SELECT 1", "overwrite": true }),
            "ask builtin:query-save scope=action target=-: Claude Code (via the CLI) wants to \
             save (replacing) queries/purge.sql: SELECT 1 | saved queries are run by people \
             later: saving one asks",
        ),
        (
            "add connection",
            mcp(),
            "connection.add",
            json!({ "name": "new", "engine": "postgres", "host": "db", "database": "app",
                    "user": "app", "tags": ["dev"] }),
            "ask builtin:connection-add scope=never target=-: MCP client \"cursor\" wants to \
             add the connection \"new\" (postgres, host db, database app, user app, tags [dev]) \
             | a new connection decides what agents can reach: asks every time",
        ),
        (
            "new workspace",
            agent(),
            "workspace.init",
            json!({ "path": f.elsewhere }),
            "ask builtin:ask scope=action target=-: Claude Code (via the CLI) wants to run \
             workspace.init (New Workspace) | write actions ask",
        ),
        // Never for agents.
        (
            "password",
            agent(),
            "secret.set",
            json!({ "connection": "local", "value": "x" }),
            "deny: Claude Code (via the CLI) cannot run secret.set: passwords are set by the \
             user only",
        ),
        (
            "forget password",
            mcp(),
            "secret.delete",
            json!({ "connection": "local" }),
            "deny: MCP client \"cursor\" cannot run secret.delete: passwords are set by the \
             user only",
        ),
        (
            "approve workspace",
            agent(),
            "workspace.add",
            json!({ "path": f.rogue }),
            "deny: Claude Code (via the CLI) cannot run workspace.add: only the user approves \
             workspaces for agents",
        ),
        (
            "approvals",
            mcp(),
            "approval.list",
            json!({}),
            "deny: MCP client \"cursor\" cannot run approval.list: approvals are answered by \
             the user only",
        ),
        (
            "answer",
            agent(),
            "approval.respond",
            json!({ "approval_id": "x", "decision": "allow_once" }),
            "deny: Claude Code (via the CLI) cannot run approval.respond: approvals are \
             answered by the user only",
        ),
        (
            "explain the rules",
            mcp(),
            "policy.test",
            json!({ "action": "query.run" }),
            "deny: MCP client \"cursor\" cannot run policy.test: the approval rules are \
             explained to the user only",
        ),
        // Known workspaces (F26).
        (
            "unknown workspace",
            agent(),
            "query.run",
            json!({ "workspace": f.rogue, "connection": "local", "sql": "SELECT 1" }),
            "UNKNOWN_WORKSPACE query.run",
        ),
        (
            "unknown workspace list",
            mcp(),
            "connection.list",
            json!({ "workspace": f.rogue }),
            "UNKNOWN_WORKSPACE connection.list",
        ),
        (
            "unknown workspace password",
            agent(),
            "secret.set",
            json!({ "workspace": f.rogue, "connection": "local", "value": "x" }),
            "deny: Claude Code (via the CLI) cannot run secret.set: passwords are set by the \
             user only",
        ),
        // Nothing to resolve: the action reports why.
        (
            "missing connection",
            agent(),
            "query.run",
            json!({ "connection": "nope", "sql": "DELETE FROM t" }),
            "allow, then not_found",
        ),
        (
            "missing saved query",
            agent(),
            "query.run",
            json!({ "connection": "local", "query": "nope" }),
            "allow, then invalid_input",
        ),
        (
            "missing workspace",
            agent(),
            "connection.list",
            json!({ "workspace": f.elsewhere }),
            "allow, then not_found",
        ),
        (
            "missing workspace write",
            mcp(),
            "query.run",
            json!({ "workspace": f.elsewhere, "connection": "local", "sql": "DROP TABLE t" }),
            "allow, then not_found",
        ),
        // The user's own clients run anything.
        (
            "user prod write",
            user(),
            "query.run",
            json!({ "connection": "live", "sql": "CREATE TABLE IF NOT EXISTS t (a INTEGER)" }),
            "allow",
        ),
        (
            "user password",
            user(),
            "secret.set",
            json!({ "connection": "local", "value": "x" }),
            "allow",
        ),
        (
            "user unknown workspace",
            user(),
            "connection.list",
            json!({ "workspace": f.rogue }),
            "allow",
        ),
    ];
    let mut failures = Vec::new();
    for (name, caller, action, input, expected) in cases {
        let expected = match expected.strip_prefix("UNKNOWN_WORKSPACE ") {
            Some(id) => format!(
                "deny: {} cannot run {id}: {} is not a workspace the user has approved for \
                 agents. Ask the user to run `quarry workspace add {}` in their own terminal if \
                 they want agents to use it.",
                windlass_core::text::caller_label(&caller),
                f.rogue,
                f.rogue
            ),
            None => expected.to_owned(),
        };
        let got = f.outcome(caller, action, input, deny).await;
        if got != expected {
            failures.push(format!("{name}:\n  expected {expected}\n  got      {got}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// "Allow for session" on a write covers that connection and kind only.
#[tokio::test(flavor = "multi_thread")]
async fn session_grants_cover_one_connection_and_kind() {
    let f = fixture();
    f.registry
        .invoke(Invocation::new(
            "query.run",
            json!({ "connection": "local", "sql": "CREATE TABLE t (a INTEGER)" }),
            user(),
        ))
        .await
        .unwrap();
    let write = json!({ "connection": "local", "sql": "INSERT INTO t VALUES (1)" });
    let first = f
        .outcome(
            agent(),
            "query.run",
            write.clone(),
            ApprovalDecision::AllowSession,
        )
        .await;
    assert!(first.starts_with("ask builtin:write"), "{first}");
    let again = f
        .outcome(agent(), "query.run", write, ApprovalDecision::Deny)
        .await;
    assert_eq!(again, "allow");
    // Another kind, another caller, or a prod connection asks again.
    let ddl = f
        .outcome(
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "DROP TABLE t" }),
            ApprovalDecision::Deny,
        )
        .await;
    assert!(ddl.starts_with("ask builtin:ddl"), "{ddl}");
    let other = f
        .outcome(
            mcp(),
            "query.run",
            json!({ "connection": "local", "sql": "INSERT INTO t VALUES (2)" }),
            ApprovalDecision::Deny,
        )
        .await;
    assert!(other.starts_with("ask builtin:write"), "{other}");
    // An unknown statement is never granted.
    for answer in [ApprovalDecision::AllowSession, ApprovalDecision::Deny] {
        let unknown = f
            .outcome(
                agent(),
                "query.run",
                json!({ "connection": "local", "sql": "VACUUM" }),
                answer,
            )
            .await;
        assert!(unknown.starts_with("ask builtin:unknown"), "{unknown}");
    }
}

/// `policy.test` knows every action's title and declared side effect.
#[test]
fn policy_test_knows_every_action() {
    let f = fixture();
    let specs = f.registry.specs();
    assert_eq!(specs.len(), quarry_core::policy::actions::ACTIONS.len());
    for spec in specs {
        let (_, title, effect) = quarry_core::policy::actions::ACTIONS
            .iter()
            .find(|(id, ..)| *id == spec.id.as_str())
            .unwrap_or_else(|| panic!("{} is missing", spec.id));
        assert_eq!((*title, *effect), (spec.title.as_str(), spec.side_effect));
    }
}
