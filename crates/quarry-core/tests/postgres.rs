//! Quarry against a real Postgres. Skipped (passing) unless
//! `QUARRY_TEST_POSTGRES_URL` is set, e.g.
//! `postgres://postgres:postgres@localhost:5432/postgres`. Each test works
//! in its own schema and drops it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::{Duration, Instant};

use quarry_core::Registry;
use quarry_core::engine::{self, Limits};
use quarry_core::{ConnectionFile, Engine, Options, Workspace, WorkspaceHandle};
use serde_json::{Value, json};
use windlass_core::action::{Caller, ErrorCode, Invocation};
use windlass_core::secrets::{MemorySecretStore, Secret, SecretStore};

const URL_ENV: &str = "QUARRY_TEST_POSTGRES_URL";

fn user() -> Caller {
    Caller::Cli {
        client: "test".into(),
    }
}

fn agent() -> Caller {
    Caller::AgentCli {
        harness: "codex".into(),
    }
}

/// The workspace, approved for agents.
fn known(workspace: &quarry_core::Workspace) -> Arc<quarry_core::KnownWorkspaces> {
    let known = Arc::new(quarry_core::KnownWorkspaces::memory());
    known.add(workspace).unwrap();
    known
}

struct Pg {
    dir: tempfile::TempDir,
    registry: Arc<Registry>,
    store: Arc<MemorySecretStore>,
    schema: String,
}

impl Pg {
    fn workspace(&self) -> Workspace {
        Workspace::open(self.dir.path()).unwrap()
    }

    fn password(&self) -> Option<Secret> {
        self.store
            .get(&self.workspace().password_key("pg"))
            .unwrap()
    }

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

    async fn drop_schema(&self) {
        let _ = self
            .run(
                user(),
                "query.run",
                json!({ "connection": "pg", "sql": format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema) }),
            )
            .await;
    }
}

/// The connection from the env var, or `None` to skip.
async fn setup(name: &str) -> Option<Pg> {
    let Ok(raw) = std::env::var(URL_ENV) else {
        eprintln!("skipping: {URL_ENV} is not set");
        return None;
    };
    let url = url::Url::parse(&raw).expect("QUARRY_TEST_POSTGRES_URL is a URL");
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::init(dir.path(), None).unwrap();
    workspace
        .write_connection(
            "pg",
            &ConnectionFile {
                engine: Engine::Postgres,
                host: url.host_str().map(str::to_owned),
                port: url.port(),
                database: Some(url.path().trim_start_matches('/').to_owned())
                    .filter(|d| !d.is_empty()),
                user: Some(url.username().to_owned()).filter(|u| !u.is_empty()),
                path: None,
                sslmode: Some("prefer".into()),
                tags: vec![],
            },
        )
        .unwrap();
    let store = Arc::new(MemorySecretStore::new());
    if let Some(password) = url.password() {
        let password = percent_decode(password);
        store
            .set(&workspace.password_key("pg"), &password.as_str().into())
            .unwrap();
    }
    let registry = quarry_core::build(Options {
        workspace: WorkspaceHandle::new(dir.path()),
        secrets: store.clone(),
        known: known(&workspace),
        policy_file: None,
        audit: None,
        approvals: None,
    })
    .unwrap();
    let schema = format!("quarry_test_{name}_{}", std::process::id());
    let pg = Pg {
        dir,
        registry,
        store,
        schema,
    };
    pg.drop_schema().await;
    pg.run(
        user(),
        "query.run",
        json!({
            "connection": "pg",
            "sql": format!(
                "CREATE SCHEMA {s};
                 CREATE TABLE {s}.teams (id serial PRIMARY KEY, name text NOT NULL UNIQUE);
                 CREATE TABLE {s}.users (
                     id serial PRIMARY KEY,
                     email text NOT NULL,
                     team_id int REFERENCES {s}.teams(id),
                     score numeric(5, 2),
                     active boolean DEFAULT true,
                     meta jsonb
                 );
                 CREATE INDEX users_email ON {s}.users (email);
                 INSERT INTO {s}.teams (name) VALUES ('core'), ('web');
                 INSERT INTO {s}.users (email, team_id, score, meta) VALUES
                     ('ada@example.com', 1, 9.5, '{{\"a\": 1}}'),
                     ('bob@example.com', 2, 7, NULL);",
                s = pg.schema
            )
        }),
    )
    .await
    .unwrap();
    Some(pg)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_reads_writes_and_approvals() {
    let Some(pg) = setup("rw").await else {
        return;
    };
    let s = pg.schema.clone();
    let test = pg
        .run(agent(), "connection.test", json!({ "connection": "pg" }))
        .await
        .unwrap();
    assert!(
        test["server_version"]
            .as_str()
            .unwrap()
            .contains("PostgreSQL")
    );

    let out = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": format!("SELECT id, email, score, active, meta FROM {s}.users ORDER BY id") }),
        )
        .await
        .unwrap();
    assert_eq!(out["read_only"], true);
    let rows = &out["result_sets"][0]["rows"];
    assert_eq!(
        rows[0],
        json!([1, "ada@example.com", "9.50", true, { "a": 1 }])
    );
    assert_eq!(rows[1][4], Value::Null);
    assert_eq!(out["result_sets"][0]["columns"][0]["data_type"], "INT4");

    let err = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": format!("DELETE FROM {s}.users") }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);

    // A function with side effects makes the statement unknown: agents
    // are asked, the user runs it read-write.
    let nextval =
        json!({ "connection": "pg", "sql": format!("SELECT nextval('{s}.users_id_seq')") });
    let err = pg
        .run(agent(), "query.run", nextval.clone())
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired, "{err}");
    assert!(err.message.contains("nextval"), "{err}");
    let out = pg.run(user(), "query.run", nextval).await.unwrap();
    assert_eq!(out["kind"], "unknown");
    assert_eq!(out["read_only"], false);
    for sql in [
        "SELECT pg_terminate_backend(pg_backend_pid())",
        "SELECT set_config('search_path', 'x', false)",
        "SELECT pg_advisory_lock(1)",
    ] {
        let err = pg
            .run(
                agent(),
                "query.run",
                json!({ "connection": "pg", "sql": sql }),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::ApprovalRequired, "{sql}: {err}");
    }

    // Were it misclassified as a read, the read-only transaction still
    // refuses it.
    let connection = pg.workspace().connection("pg").unwrap();
    let limits = Limits {
        row_limit: 10,
        timeout: Duration::from_secs(10),
    };
    let password = pg.password();
    let mut db = engine::connect(
        &pg.workspace(),
        &connection,
        password.as_ref(),
        true,
        limits,
    )
    .await
    .unwrap();
    let err = db
        .run(&format!("SELECT nextval('{s}.users_id_seq')"), true, limits)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    db.close().await;

    let out = pg
        .run(
            user(),
            "query.run",
            json!({ "connection": "pg", "sql": format!("UPDATE {s}.users SET score = 1") }),
        )
        .await
        .unwrap();
    assert_eq!(out["rows_affected"], 2);

    let empty = pg
        .run(user(), "query.run", json!({ "connection": "pg", "sql": format!("SELECT email FROM {s}.users WHERE false") }))
        .await
        .unwrap();
    assert_eq!(empty["result_sets"][0]["columns"][0]["name"], "email");

    let limited = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": "SELECT generate_series(1, 100)", "limit": 5 }),
        )
        .await
        .unwrap();
    assert_eq!(limited["row_count"], 5);
    assert_eq!(limited["truncated"], true);
    let exact = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": "SELECT generate_series(1, 5) AS n;", "limit": 5 }),
        )
        .await
        .unwrap();
    assert_eq!(exact["row_count"], 5);
    assert_eq!(
        exact["truncated"], false,
        "exactly the limit is not truncated"
    );

    let slow = pg
        .run(
            user(),
            "query.run",
            json!({ "connection": "pg", "sql": "SELECT pg_sleep(5)", "timeout_ms": 300 }),
        )
        .await
        .unwrap_err();
    assert_eq!(slow.code, ErrorCode::Failed, "{slow}");
    pg.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_row_limits_stop_the_server() {
    let Some(pg) = setup("limits").await else {
        return;
    };
    // A billion rows: only a server-side limit returns in time.
    let started = Instant::now();
    let out = pg
        .run(
            agent(),
            "query.run",
            json!({
                "connection": "pg",
                "sql": "SELECT generate_series(1, 1000000000) AS n",
                "limit": 3,
                "timeout_ms": 60000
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

    // Several statements share the limit; each query gets its own cursor,
    // and `SHOW` runs as is.
    let out = pg
        .run(
            agent(),
            "query.run",
            json!({
                "connection": "pg",
                "sql": "SHOW search_path; SELECT 'a;b' AS s; -- note;\n SELECT generate_series(1, 1000000000) AS n",
                "limit": 4
            }),
        )
        .await
        .unwrap();
    assert_eq!(out["kind"], "read");
    let sets = out["result_sets"].as_array().unwrap();
    assert_eq!(sets.len(), 3, "{out}");
    assert_eq!(sets[1]["rows"], json!([["a;b"]]));
    assert_eq!(sets[2]["columns"][0]["name"], "n");
    assert_eq!(sets[2]["rows"], json!([[1], [2]]));
    assert_eq!(out["row_count"], 4);
    assert_eq!(out["truncated"], true);

    // Under the limit, every statement runs and nothing is truncated.
    let out = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": "SELECT 1 AS a; VALUES (2), (3); WITH x AS (SELECT 4 AS d) SELECT * FROM x", "limit": 100 }),
        )
        .await
        .unwrap();
    assert_eq!(out["result_sets"].as_array().unwrap().len(), 3, "{out}");
    assert_eq!(out["row_count"], 4);
    assert_eq!(out["truncated"], false);

    // A statement that fails inside the cursor reports the database's error.
    let err = pg
        .run(
            agent(),
            "query.run",
            json!({ "connection": "pg", "sql": "SELECT 1 / 0" }),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Failed);
    assert!(err.message.contains("division by zero"), "{err}");
    pg.drop_schema().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_schema_and_explain() {
    let Some(pg) = setup("schema").await else {
        return;
    };
    let s = pg.schema.clone();
    let out = pg
        .run(
            agent(),
            "schema.describe",
            json!({ "connection": "pg", "schema": s, "table": "users" }),
        )
        .await
        .unwrap();
    let users = &out["tables"][0];
    assert_eq!(users["schema"], json!(s));
    assert_eq!(users["columns"][0]["name"], "id");
    assert_eq!(users["columns"][0]["primary_key"], true);
    assert_eq!(users["columns"][3]["data_type"], "numeric(5,2)");
    assert!(
        users["indexes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["name"] == "users_email")
    );
    assert_eq!(users["foreign_keys"][0]["references_table"], "teams");
    assert_eq!(
        users["foreign_keys"][0]["references_columns"],
        json!(["id"])
    );

    let plan = pg
        .run(
            agent(),
            "query.explain",
            json!({ "connection": "pg", "sql": format!("DELETE FROM {s}.users WHERE id = 1") }),
        )
        .await
        .unwrap();
    assert!(plan["plan"][0]["Plan"].is_object(), "{plan}");
    assert!(plan["text"].as_str().unwrap().contains("Delete"));
    let count = pg
        .run(
            user(),
            "query.run",
            json!({ "connection": "pg", "sql": format!("SELECT count(*) FROM {s}.users") }),
        )
        .await
        .unwrap();
    assert_eq!(
        count["result_sets"][0]["rows"][0][0], 2,
        "explain didn't run the delete"
    );
    pg.drop_schema().await;
}
