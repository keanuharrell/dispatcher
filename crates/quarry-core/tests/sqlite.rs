//! Quarry's actions against SQLite temp files, through the kernel's
//! registry: classification, read-only enforcement, approvals for agent
//! callers, audit and secrets.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use quarry_core::audit::file_audit;
use quarry_core::engine::{self, Limits};
use quarry_core::{
    ApprovalBroker, ConnectionFile, Engine, Options, QuarryPolicy, Registry, Workspace,
    WorkspaceHandle,
};
use serde_json::{Value, json};
use windlass_core::action::{ApprovalDecision, Caller, ErrorCode, Invocation};
use windlass_core::secrets::{MemorySecretStore, SecretStore};

/// The workspace, approved for agents.
fn known(workspace: &quarry_core::Workspace) -> Arc<quarry_core::KnownWorkspaces> {
    let known = Arc::new(quarry_core::KnownWorkspaces::memory());
    known.add(workspace).unwrap();
    known
}

struct Fixture {
    dir: tempfile::TempDir,
    workspace: Workspace,
    registry: Arc<Registry>,
    audit: std::path::PathBuf,
    sink: Arc<windlass_core::file_audit::FileAudit>,
}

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

fn sqlite_connection(path: &str, tags: &[&str]) -> ConnectionFile {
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

fn postgres_connection() -> ConnectionFile {
    ConnectionFile {
        engine: Engine::Postgres,
        host: Some("127.0.0.1".into()),
        // Nothing listens here: tests that use it never connect.
        port: Some(1),
        database: Some("app".into()),
        user: Some("app".into()),
        path: None,
        sslmode: Some("disable".into()),
        tags: vec![],
    }
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::init(dir.path(), Some("test")).unwrap();
    workspace
        .write_connection("local", &sqlite_connection("app.db", &["dev"]))
        .unwrap();
    workspace
        .write_connection("live", &sqlite_connection("app.db", &["prod"]))
        .unwrap();
    workspace
        .write_connection("pg", &postgres_connection())
        .unwrap();
    let audit = dir.path().join("state/audit.jsonl");
    let sink = Arc::new(file_audit(&audit).unwrap());
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::new(dir.path()),
        secrets: Arc::new(MemorySecretStore::new()),
        known: known(&workspace),
        audit: Some(sink.clone()),
        approvals: None,
    })
    .unwrap();
    let f = Fixture {
        dir,
        workspace,
        registry,
        audit,
        sink,
    };
    f.run(
        user(),
        "query.run",
        json!({
            "connection": "local",
            "sql": "CREATE TABLE teams (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
                    CREATE TABLE users (
                        id INTEGER PRIMARY KEY,
                        email TEXT NOT NULL,
                        team_id INTEGER REFERENCES teams(id),
                        score REAL DEFAULT 0
                    );
                    CREATE INDEX users_email ON users (email);
                    INSERT INTO teams (name) VALUES ('core'), ('web');
                    INSERT INTO users (email, team_id, score) VALUES
                        ('ada@example.com', 1, 9.5), ('bob@example.com', 2, 7),
                        ('cy@example.com', 1, NULL);"
        }),
    )
    .await
    .unwrap();
    f
}

impl Fixture {
    async fn run(
        &self,
        caller: Caller,
        action: &str,
        input: Value,
    ) -> Result<Value, windlass_core::action::ActionError> {
        self.registry
            .invoke(Invocation::new(action, input, caller))
            .await
    }

    fn audit_lines(&self) -> Vec<Value> {
        self.sink.flush();
        std::fs::read_to_string(&self.audit)
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn user_runs_reads_and_writes() {
    let f = fixture().await;
    let out = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT id, email, score FROM users ORDER BY id" }),
        )
        .await
        .unwrap();
    assert_eq!(out["kind"], "read");
    assert_eq!(out["read_only"], true);
    assert_eq!(out["row_count"], 3);
    let set = &out["result_sets"][0];
    assert_eq!(set["columns"][1]["name"], "email");
    assert_eq!(set["rows"][0], json!([1, "ada@example.com", 9.5]));
    assert_eq!(set["rows"][2][2], Value::Null);

    let out = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "UPDATE users SET score = 1 WHERE team_id = 1" }),
        )
        .await
        .unwrap();
    assert_eq!(out["kind"], "write");
    assert_eq!(out["read_only"], false);
    assert_eq!(out["rows_affected"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_results_keep_their_columns() {
    let f = fixture().await;
    let out = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT id, email FROM users WHERE id < 0" }),
        )
        .await
        .unwrap();
    assert_eq!(out["row_count"], 0);
    assert_eq!(out["result_sets"][0]["columns"][1]["name"], "email");
}

#[tokio::test(flavor = "multi_thread")]
async fn row_limit_truncates() {
    let f = fixture().await;
    let out = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT * FROM users", "limit": 2 }),
        )
        .await
        .unwrap();
    assert_eq!(out["row_count"], 2);
    assert_eq!(out["truncated"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_run_read_only_even_if_misclassified() {
    let f = fixture().await;
    let connection = f.workspace.connection("local").unwrap();
    let limits = Limits {
        row_limit: 10,
        timeout: Duration::from_secs(5),
    };
    let mut db = engine::connect(&f.workspace, &connection, None, true, limits)
        .await
        .unwrap();
    let err = db
        .run("DELETE FROM users", true, limits)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("readonly") || err.contains("read-only") || err.contains("query_only"),
        "{err}"
    );
    db.close().await;

    let out = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT count(*) AS n FROM users" }),
        )
        .await
        .unwrap();
    assert_eq!(
        out["result_sets"][0]["rows"][0][0], 3,
        "nothing was deleted"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_may_read_but_writes_ddl_and_unknown_ask() {
    let f = fixture().await;
    let read = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT * FROM teams" }),
        )
        .await
        .unwrap();
    assert_eq!(read["row_count"], 2);
    for action in ["connection.test", "schema.describe"] {
        f.run(agent(), action, json!({ "connection": "local" }))
            .await
            .unwrap();
    }
    f.run(agent(), "connection.list", json!({})).await.unwrap();

    for (sql, kind) in [
        ("DELETE FROM users", "write"),
        ("DROP TABLE users", "ddl"),
        ("SELECT 1; DROP TABLE users", "ddl"),
        ("VACUUM", "unknown"),
        ("SELEC oops", "unknown"),
    ] {
        let err = f
            .run(
                agent(),
                "query.run",
                json!({ "connection": "local", "sql": sql }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ApprovalRequired, "{sql}: {err}");
        assert!(err.message.contains(kind), "{sql}: {}", err.message);
        assert!(err.message.contains("Claude Code"), "{}", err.message);
    }
    let out = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT count(*) FROM users" }),
        )
        .await
        .unwrap();
    assert_eq!(
        out["result_sets"][0]["rows"][0][0], 3,
        "the asks didn't run"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn prod_connections_always_ask_agents() {
    let f = fixture().await;
    for (action, input) in [
        (
            "query.run",
            json!({ "connection": "live", "sql": "SELECT 1" }),
        ),
        ("schema.describe", json!({ "connection": "live" })),
        ("connection.test", json!({ "connection": "live" })),
        (
            "query.explain",
            json!({ "connection": "live", "sql": "SELECT 1" }),
        ),
    ] {
        let err = f.run(agent(), action, input).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::ApprovalRequired, "{action}");
        assert!(err.message.contains("prod"), "{}", err.message);
    }
    // The user's own CLI is not asked.
    f.run(
        user(),
        "query.run",
        json!({ "connection": "live", "sql": "SELECT 1" }),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_queries_are_classified_too() {
    let f = fixture().await;
    std::fs::create_dir_all(f.dir.path().join("queries/admin")).unwrap();
    std::fs::write(
        f.dir.path().join("queries/top.sql"),
        "SELECT email FROM users ORDER BY score DESC",
    )
    .unwrap();
    std::fs::write(
        f.dir.path().join("queries/admin/purge.sql"),
        "DELETE FROM users",
    )
    .unwrap();
    let out = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "query": "top" }),
        )
        .await
        .unwrap();
    assert_eq!(out["result_sets"][0]["rows"][0][0], "ada@example.com");
    let err = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "query": "admin/purge" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    let err = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "query": "../quarry" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput, "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_query_edited_during_the_approval_does_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::init(dir.path(), None).unwrap();
    workspace
        .write_connection("local", &sqlite_connection("app.db", &[]))
        .unwrap();
    std::fs::write(
        dir.path().join("queries/fix.sql"),
        "CREATE TABLE t (a INTEGER)",
    )
    .unwrap();
    let handle = WorkspaceHandle::new(dir.path());
    let approved = known(&handle.open().unwrap());
    let broker = ApprovalBroker::interactive();
    let mut builder = Registry::builder()
        .policy(QuarryPolicy::new(
            Arc::new(handle.clone()),
            Arc::clone(&approved),
        ))
        .approvals(broker.clone());
    quarry_core::register(
        &mut builder,
        handle,
        Arc::new(MemorySecretStore::new()),
        approved,
    )
    .unwrap();
    let registry = builder.build();

    let call = {
        let registry = Arc::clone(&registry);
        tokio::spawn(async move {
            registry
                .invoke(Invocation::new(
                    "query.run",
                    json!({ "connection": "local", "query": "fix" }),
                    agent(),
                ))
                .await
        })
    };
    let pending = loop {
        if let Some(p) = broker.pending().into_iter().next() {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert!(
        pending.summary.contains("CREATE TABLE t"),
        "{}",
        pending.summary
    );
    let context = pending.context.as_ref().unwrap();
    assert_eq!(context.rule, "builtin:ddl");
    // The structured target travels with the approval.
    let target = context.target.as_ref().unwrap();
    assert_eq!(target.key(), "database");
    assert_eq!(target.to_json()["connection"], "local");
    assert_eq!(target.to_json()["kind"], "ddl");
    assert_eq!(target.to_json()["sql"], "CREATE TABLE t (a INTEGER)");
    // Swapped while the user looks at the prompt.
    std::fs::write(dir.path().join("queries/fix.sql"), "DROP TABLE everything").unwrap();
    broker
        .respond(
            registry.events(),
            &pending.approval_id,
            ApprovalDecision::AllowOnce,
            None,
            &user(),
        )
        .unwrap();
    let err = call.await.unwrap().unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict, "{err}");

    // Unchanged, an approved call runs.
    std::fs::write(
        dir.path().join("queries/fix.sql"),
        "CREATE TABLE t (a INTEGER)",
    )
    .unwrap();
    let call = {
        let registry = Arc::clone(&registry);
        tokio::spawn(async move {
            registry
                .invoke(Invocation::new(
                    "query.run",
                    json!({ "connection": "local", "query": "fix" }),
                    agent(),
                ))
                .await
        })
    };
    let pending = loop {
        if let Some(p) = broker.pending().into_iter().next() {
            break p;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    broker
        .respond(
            registry.events(),
            &pending.approval_id,
            ApprovalDecision::AllowOnce,
            None,
            &user(),
        )
        .unwrap();
    let out = call.await.unwrap().unwrap();
    assert_eq!(out["kind"], "ddl");
}

#[tokio::test(flavor = "multi_thread")]
async fn schema_describe_lists_columns_indexes_and_foreign_keys() {
    let f = fixture().await;
    let out = f
        .run(
            user(),
            "schema.describe",
            json!({ "connection": "local", "table": "users" }),
        )
        .await
        .unwrap();
    let tables = out["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1);
    let users = &tables[0];
    assert_eq!(users["kind"], "table");
    let columns: Vec<&str> = users["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(columns, ["id", "email", "team_id", "score"]);
    assert_eq!(users["columns"][0]["primary_key"], true);
    assert_eq!(users["columns"][1]["nullable"], false);
    assert_eq!(users["columns"][3]["default"], "0");
    assert_eq!(users["indexes"][0]["name"], "users_email");
    assert_eq!(users["indexes"][0]["columns"], json!(["email"]));
    assert_eq!(users["foreign_keys"][0]["references_table"], "teams");
    assert_eq!(users["foreign_keys"][0]["columns"], json!(["team_id"]));
    assert_eq!(
        users["foreign_keys"][0]["references_columns"],
        json!(["id"])
    );

    let all = f
        .run(agent(), "schema.describe", json!({ "connection": "local" }))
        .await
        .unwrap();
    assert_eq!(all["tables"].as_array().unwrap().len(), 2);
    let teams = &all["tables"][0];
    assert_eq!(teams["name"], "teams");
    assert!(
        teams["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["unique"] == true)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn explain_plans_without_running() {
    let f = fixture().await;
    let out = f
        .run(
            agent(),
            "query.explain",
            json!({ "connection": "local", "sql": "SELECT * FROM users WHERE email = 'x'" }),
        )
        .await
        .unwrap();
    assert!(
        out["text"].as_str().unwrap().contains("users_email"),
        "{out}"
    );
    // A write is planned, not run, and agents may explain it.
    let out = f
        .run(
            agent(),
            "query.explain",
            json!({ "connection": "local", "sql": "DELETE FROM users" }),
        )
        .await
        .unwrap();
    assert_eq!(out["kind"], "write");
    let count = f
        .run(
            user(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT count(*) FROM users" }),
        )
        .await
        .unwrap();
    assert_eq!(count["result_sets"][0]["rows"][0][0], 3);
    for sql in [
        "SELECT 1; SELECT 2",
        "DROP TABLE users",
        "EXPLAIN ANALYZE SELECT 1",
    ] {
        let err = f
            .run(
                agent(),
                "query.explain",
                json!({ "connection": "local", "sql": sql }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidInput, "{sql}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn passwords_are_user_only_and_never_leak() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::init(dir.path(), None).unwrap();
    workspace
        .write_connection("pg", &postgres_connection())
        .unwrap();
    let audit = dir.path().join("audit.jsonl");
    let sink = Arc::new(file_audit(&audit).unwrap());
    let store = Arc::new(MemorySecretStore::new());
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::new(dir.path()),
        secrets: store.clone(),
        known: known(&workspace),
        audit: Some(sink.clone()),
        approvals: None,
    })
    .unwrap();
    let password = "hunter2-very-secret";
    let invoke = |caller: Caller, action: &str, input: Value| {
        registry.invoke(Invocation::new(action, input, caller))
    };

    let err = invoke(
        agent(),
        "secret.set",
        json!({ "connection": "pg", "value": password }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied);
    let out = invoke(
        user(),
        "secret.set",
        json!({ "connection": "pg", "value": password }),
    )
    .await
    .unwrap();
    assert_eq!(out["store"], "memory");
    assert_eq!(
        store
            .get(&workspace.password_key("pg"))
            .unwrap()
            .unwrap()
            .expose(),
        password
    );

    let list = invoke(agent(), "connection.list", json!({})).await.unwrap();
    assert_eq!(list["connections"][0]["password_stored"], true);
    // Nothing listens on port 1: the error must not echo the password.
    let err = invoke(user(), "connection.test", json!({ "connection": "pg" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Transport, "{err}");

    sink.flush();
    let everything = format!(
        "{list}\n{err:?}\n{}\n{:?}\n{:?}",
        std::fs::read_to_string(&audit).unwrap(),
        registry,
        store
    );
    assert!(!everything.contains(password), "{everything}");
    for config in std::fs::read_dir(dir.path().join("connections")).unwrap() {
        let text = std::fs::read_to_string(config.unwrap().path()).unwrap();
        assert!(!text.contains(password));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn every_call_is_audited() {
    let f = fixture().await;
    f.run(
        agent(),
        "query.run",
        json!({ "connection": "local", "sql": "SELECT 1" }),
    )
    .await
    .unwrap();
    f.run(
        agent(),
        "query.run",
        json!({ "connection": "local", "sql": "DELETE FROM users" }),
    )
    .await
    .unwrap_err();
    let lines = f.audit_lines();
    let last = &lines[lines.len() - 1];
    assert_eq!(last["action"], "query.run");
    assert_eq!(
        last["caller"],
        json!({ "kind": "agent_cli", "harness": "claude-code" })
    );
    assert_eq!(last["input"]["sql"], "DELETE FROM users");
    assert_eq!(last["outcome"]["status"], "failed");
    assert_eq!(last["outcome"]["code"], "approval_required");
    let before = &lines[lines.len() - 2];
    assert_eq!(before["outcome"]["status"], "completed");

    // Literals never reach the log: a password, an email.
    f.run(
        user(),
        "query.run",
        json!({ "connection": "local", "sql": "UPDATE users SET email = 'x@example.com' WHERE id = 7" }),
    )
    .await
    .unwrap();
    let lines = f.audit_lines();
    let last = &lines[lines.len() - 1];
    assert_eq!(
        last["input"]["sql"],
        "UPDATE users SET email = ? WHERE id = ?"
    );
    assert!(last["invocation_id"].is_string(), "{last}");
}

#[tokio::test(flavor = "multi_thread")]
async fn statement_timeout_applies() {
    let f = fixture().await;
    let err = f
        .run(
            user(),
            "query.run",
            json!({
                "connection": "local",
                "sql": "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT count(*) FROM r",
                "timeout_ms": 200
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert!(err.message.contains("200 ms"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn query_run_emits_query_finished() {
    let f = fixture().await;
    let mut events = f.registry.events().subscribe();
    f.run(
        agent(),
        "query.run",
        json!({ "connection": "local", "sql": "SELECT * FROM teams" }),
    )
    .await
    .unwrap();
    let mut found = None;
    while let Ok(event) = events.try_recv() {
        if let quarry_core::QuarryEvent::Quarry(e) = event {
            found = Some(e);
        }
    }
    assert_eq!(
        found,
        Some(quarry_core::DomainEvent::QueryFinished {
            connection: "local".into(),
            kind: quarry_core::StatementKind::Read,
            row_count: 2,
            rows_affected: 0,
            truncated: false,
        })
    );
    let json = serde_json::to_value(quarry_core::QuarryEvent::Quarry(found.unwrap())).unwrap();
    assert_eq!(json["type"], "query_finished");
}

#[tokio::test(flavor = "multi_thread")]
async fn row_limits_stop_an_endless_query() {
    let f = fixture().await;
    let started = std::time::Instant::now();
    let out = f
        .run(
            agent(),
            "query.run",
            json!({
                "connection": "local",
                "sql": "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r",
                "limit": 3,
                "timeout_ms": 30000
            }),
        )
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(out["result_sets"][0]["rows"], json!([[1], [2], [3]]));
    assert_eq!(out["truncated"], true);
}

#[tokio::test(flavor = "multi_thread")]
async fn describe_and_explain_time_out_too() {
    let f = fixture().await;
    let mut ddl = String::new();
    for i in 0..300 {
        ddl.push_str(&format!(
            "CREATE TABLE t{i} (id INTEGER PRIMARY KEY, a TEXT, u INTEGER REFERENCES users(id));
             CREATE INDEX t{i}_a ON t{i} (a);"
        ));
    }
    f.run(
        user(),
        "query.run",
        json!({ "connection": "local", "sql": ddl }),
    )
    .await
    .unwrap();
    let connection = f.workspace.connection("local").unwrap();
    let limits = Limits {
        row_limit: 10,
        timeout: Duration::from_millis(1),
    };
    let mut db = engine::connect(
        &f.workspace,
        &connection,
        None,
        true,
        Limits {
            timeout: Duration::from_secs(5),
            ..limits
        },
    )
    .await
    .unwrap();
    let err = db
        .describe(&quarry_core::schema::Filter::default(), limits)
        .await
        .unwrap_err();
    assert!(matches!(err, engine::EngineError::Timeout(1)), "{err}");
    db.close().await;

    // With room to finish, both work on a connection with the handler armed.
    let generous = Limits {
        row_limit: 10,
        timeout: Duration::from_secs(10),
    };
    let mut db = engine::connect(&f.workspace, &connection, None, true, generous)
        .await
        .unwrap();
    let tables = db
        .describe(&quarry_core::schema::Filter::default(), generous)
        .await
        .unwrap();
    assert!(tables.len() > 300);
    db.close().await;
    let mut db = engine::connect(&f.workspace, &connection, None, true, generous)
        .await
        .unwrap();
    let plan = db
        .explain("SELECT * FROM t1 WHERE a = 'x'", generous)
        .await
        .unwrap();
    assert!(plan.text.contains("t1_a"), "{}", plan.text);
    db.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn side_effecting_functions_ask_agents() {
    let f = fixture().await;
    let err = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "sql": "SELECT load_extension('x')" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    assert!(err.message.contains("an unknown"), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_queries_list_and_save() {
    let f = fixture().await;
    let save = json!({ "name": "reports/top", "sql": "-- Top scores\nSELECT email FROM users ORDER BY score DESC" });
    // Agents ask before saving; listing is a read.
    let err = f
        .run(agent(), "query.save", save.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    assert!(
        err.message
            .contains("queries/reports/top.sql: -- Top scores SELECT email"),
        "{err}"
    );
    let out = f.run(user(), "query.save", save.clone()).await.unwrap();
    assert_eq!(
        out,
        json!({ "name": "reports/top", "path": "queries/reports/top.sql" })
    );
    let again = f.run(user(), "query.save", save).await.unwrap_err();
    assert_eq!(again.code, ErrorCode::Conflict, "{again}");
    let empty = f
        .run(user(), "query.save", json!({ "name": "x", "sql": "  " }))
        .await
        .unwrap_err();
    assert_eq!(empty.code, ErrorCode::InvalidInput);

    let list = f.run(agent(), "query.list", json!({})).await.unwrap();
    assert_eq!(
        list["queries"],
        json!([{ "name": "reports/top", "path": "queries/reports/top.sql", "description": "Top scores" }])
    );
    let out = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "local", "query": "reports/top" }),
        )
        .await
        .unwrap();
    assert_eq!(out["result_sets"][0]["rows"][0][0], "ada@example.com");
}

#[tokio::test(flavor = "multi_thread")]
async fn connection_add_never_takes_a_password_and_always_asks_agents() {
    let f = fixture().await;
    let input = json!({
        "name": "app",
        "engine": "postgres",
        "host": "db.internal",
        "database": "app",
        "user": "agent_ro",
        "tags": ["prod"]
    });
    let err = f
        .run(agent(), "connection.add", input.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    assert!(err.message.contains("host db.internal"), "{err}");
    assert!(err.message.contains("tags [prod]"), "{err}");
    // A session grant would not cover the next one.
    let spec = f.registry.spec("connection.add").unwrap();
    let policy = QuarryPolicy::new(
        Arc::new(WorkspaceHandle::new(f.dir.path())),
        known(&f.workspace),
    );
    match windlass_core::action::ApprovalPolicy::check(&policy, &agent(), &spec, &input) {
        windlass_core::action::Decision::AskWith(ask) => {
            assert_eq!(ask.scope, windlass_core::action::GrantScope::Never);
        }
        other => panic!("{other:?}"),
    }

    let mut with_password = input.clone();
    with_password["password"] = json!("hunter2");
    let err = f
        .run(user(), "connection.add", with_password)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput, "{err}");
    assert!(!err.message.contains("hunter2"), "{err}");

    let out = f
        .run(user(), "connection.add", input.clone())
        .await
        .unwrap();
    assert_eq!(out["path"], "connections/app.toml");
    assert_eq!(out["needs_password"], true);
    let text = std::fs::read_to_string(f.dir.path().join("connections/app.toml")).unwrap();
    assert!(!text.contains("password ="), "{text}");
    let list = f.run(agent(), "connection.list", json!({})).await.unwrap();
    let app = &list["connections"][0];
    assert_eq!(app["name"], "app");
    assert_eq!(app["prod"], true);
    assert_eq!(app["password_stored"], false);

    let err = f.run(user(), "connection.add", input).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Conflict);
    let err = f
        .run(
            user(),
            "connection.add",
            json!({ "name": "x", "engine": "sqlite" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let err = f
        .run(
            user(),
            "connection.add",
            json!({ "name": "x", "engine": "postgres", "sslmode": "sometimes" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput);
    let out = f
        .run(
            user(),
            "connection.add",
            json!({ "name": "scratch", "engine": "sqlite", "path": ":memory:" }),
        )
        .await
        .unwrap();
    assert_eq!(out["needs_password"], false);
    let ran = f
        .run(
            agent(),
            "query.run",
            json!({ "connection": "scratch", "sql": "SELECT 1 AS one" }),
        )
        .await
        .unwrap();
    assert_eq!(ran["result_sets"][0]["rows"][0][0], 1);
}

/// A daemon's registry has no workspace of its own: each call names one
/// (an absolute path), and the policy resolves the target in that one.
#[tokio::test(flavor = "multi_thread")]
async fn calls_name_their_workspace() {
    let f = fixture().await;
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::named_only(),
        secrets: Arc::new(MemorySecretStore::new()),
        known: known(&f.workspace),
        audit: None,
        approvals: None,
    })
    .unwrap();
    let invoke = |caller: Caller, action: &str, input: Value| {
        registry.invoke(Invocation::new(action, input, caller))
    };
    let root = f.dir.path().display().to_string();

    let err = invoke(user(), "connection.list", json!({}))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
    assert!(err.message.contains("no workspace given"), "{err}");
    let err = invoke(user(), "connection.list", json!({ "workspace": "ws" }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidInput, "{err}");

    let list = invoke(user(), "connection.list", json!({ "workspace": root }))
        .await
        .unwrap();
    assert_eq!(list["connections"].as_array().unwrap().len(), 3);
    let read = invoke(
        agent(),
        "query.run",
        json!({ "workspace": root, "connection": "local", "sql": "SELECT count(*) FROM users" }),
    )
    .await
    .unwrap();
    assert_eq!(read["kind"], "read");
    // The prod tag is read from the named workspace.
    let err = invoke(
        agent(),
        "query.run",
        json!({ "workspace": root, "connection": "live", "sql": "SELECT 1" }),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired, "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_never_answer_approvals() {
    let f = fixture().await;
    for (action, input) in [
        ("approval.list", json!({})),
        (
            "approval.respond",
            json!({ "approval_id": "a", "decision": "allow_once" }),
        ),
        ("approval.grants", json!({})),
        ("approval.revoke", json!({ "grant_id": "g" })),
    ] {
        let err = f.run(agent(), action, input).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{action}: {err}");
    }
    // Without a broker (embedded), the user is told where approvals live.
    let err = f.run(user(), "approval.list", json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unsupported, "{err}");
    assert!(err.message.contains("quarry daemon start"), "{err}");
}

/// F26: agents use only the workspaces the user approved, at the place
/// they approved them. A copy of an approved quarry.toml (same id, so the
/// same keychain entries) with an untagged connection to the same database
/// gets neither passwords nor a way around `prod`.
#[tokio::test(flavor = "multi_thread")]
async fn agents_only_use_approved_workspaces() {
    let f = fixture().await;
    let store = Arc::new(MemorySecretStore::new());
    store
        .set(&f.workspace.password_key("pg"), &"hunter2".into())
        .unwrap();
    store
        .set(&f.workspace.password_key("live"), &"hunter2".into())
        .unwrap();
    let approved = known(&f.workspace);
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::named_only(),
        secrets: store,
        known: Arc::clone(&approved),
        audit: None,
        approvals: None,
    })
    .unwrap();
    let invoke = |caller: Caller, action: &str, input: Value| {
        registry.invoke(Invocation::new(action, input, caller))
    };

    // The copy: same id, `live` without the prod tag, on the same file.
    let copy = tempfile::tempdir().unwrap();
    std::fs::copy(
        f.dir.path().join("quarry.toml"),
        copy.path().join("quarry.toml"),
    )
    .unwrap();
    let copied = Workspace::open(copy.path()).unwrap();
    assert_eq!(copied.manifest().id, f.workspace.manifest().id);
    let db = f.dir.path().join("app.db").display().to_string();
    copied
        .write_connection("live", &sqlite_connection(&db, &[]))
        .unwrap();
    copied
        .write_connection("pg", &postgres_connection())
        .unwrap();
    let root = copy.path().display().to_string();

    for (action, input) in [
        (
            "query.run",
            json!({ "workspace": root, "connection": "live", "sql": "DELETE FROM users" }),
        ),
        (
            "query.run",
            json!({ "workspace": root, "connection": "live", "sql": "SELECT * FROM users" }),
        ),
        ("connection.list", json!({ "workspace": root })),
        (
            "connection.test",
            json!({ "workspace": root, "connection": "pg" }),
        ),
    ] {
        let err = invoke(agent(), action, input).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied, "{action}: {err}");
        assert!(err.message.contains("quarry workspace add"), "{err}");
        assert!(!err.message.contains("hunter2"));
    }
    // Agents can't approve it themselves.
    let err = invoke(agent(), "workspace.add", json!({ "path": root }))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Denied, "{err}");
    let users = invoke(
        user(),
        "query.run",
        json!({ "workspace": f.dir.path().display().to_string(), "connection": "local", "sql": "SELECT count(*) FROM users" }),
    )
    .await
    .unwrap();
    assert_eq!(users["result_sets"][0]["rows"][0][0], 3, "nothing deleted");

    // The user's own client may use it, and approve it.
    invoke(user(), "connection.list", json!({ "workspace": root }))
        .await
        .unwrap();
    invoke(user(), "workspace.add", json!({ "path": root }))
        .await
        .unwrap();
    invoke(agent(), "connection.list", json!({ "workspace": root }))
        .await
        .unwrap();
}

/// A workspace the user creates is approved; one an agent creates isn't.
#[tokio::test(flavor = "multi_thread")]
async fn init_approves_only_the_users_workspaces() {
    let tmp = tempfile::tempdir().unwrap();
    let approved = Arc::new(quarry_core::KnownWorkspaces::memory());
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::named_only(),
        secrets: Arc::new(MemorySecretStore::new()),
        known: Arc::clone(&approved),
        audit: None,
        approvals: None,
    })
    .unwrap();
    let path = tmp.path().join("mine").display().to_string();
    let out = registry
        .invoke(Invocation::new(
            "workspace.init",
            json!({ "path": path }),
            user(),
        ))
        .await
        .unwrap();
    assert_eq!(out["known"], true);
    assert_eq!(approved.list().len(), 1);
    registry
        .invoke(Invocation::new(
            "connection.list",
            json!({ "workspace": path }),
            agent(),
        ))
        .await
        .unwrap();
}
