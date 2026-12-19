//! `quarry` end to end against SQLite temp files. Never the real keychain
//! (`QUARRY_SECRETS=memory`), never the user's audit log, and every
//! agent-detection variable removed unless a test sets one.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

/// `agent_caller::DETECTION_VARS`, plus Claude Code's other variables.
const DETECTION_VARS: &[&str] = &[
    "QUARRY_CALLER",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "CURSOR_EXTENSION_HOST_ROLE",
    "GEMINI_CLI",
    "AI_AGENT",
    "AGENT",
];

fn quarry(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("quarry").unwrap();
    for var in DETECTION_VARS {
        cmd.env_remove(var);
    }
    // Never a daemon the user runs: a socket nothing listens on, so every
    // command runs in-process (tests/daemon.rs covers the daemon).
    cmd.env_remove("QUARRY_WORKSPACE")
        .env_remove("CI")
        .env("QUARRY_SOCKET", dir.join("no-daemon.sock"))
        .env("QUARRY_WORKSPACES_FILE", known_file(dir))
        .env("QUARRY_SECRETS", "memory")
        .env("QUARRY_AUDIT_LOG", dir.join("audit.jsonl"))
        .env("QUARRY_POLICY_FILE", policy_file(dir))
        .current_dir(dir);
    cmd
}

/// The test's known-workspaces file, beside its workspace: tests run
/// `quarry` in the temp dir (`init ws`) and in `<temp dir>/ws`.
fn known_file(dir: &Path) -> std::path::PathBuf {
    let base = if dir.join("quarry.toml").is_file() {
        dir.parent().unwrap()
    } else {
        dir
    };
    base.join("workspaces.json")
}

/// The test's policy file, beside its known-workspaces file.
fn policy_file(dir: &Path) -> std::path::PathBuf {
    known_file(dir).with_file_name("policy.toml")
}

fn agent(dir: &Path) -> Command {
    let mut cmd = quarry(dir);
    cmd.env("QUARRY_CALLER", "agent:test-harness");
    cmd
}

/// A workspace in `<tmp>/ws` with a `local` SQLite connection and data.
fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    quarry(tmp.path())
        .args(["init", "ws", "--sqlite", "app.db"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Created workspace"));
    let ws = tmp.path().join("ws");
    quarry(&ws)
        .args([
            "query",
            "run",
            "local",
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL); \
             INSERT INTO users (email) VALUES ('ada@example.com'), ('bob@example.com');",
        ])
        .assert()
        .success();
    (tmp, ws)
}

fn json_out(cmd: &mut Command) -> Value {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn query_run_and_schema_describe() {
    let (_tmp, ws) = workspace();
    quarry(&ws)
        .args([
            "query",
            "run",
            "local",
            "SELECT email FROM users ORDER BY id",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("ada@example.com"))
        .stdout(predicate::str::contains("2 rows"));
    let out = json_out(quarry(&ws).args([
        "query",
        "run",
        "local",
        "SELECT * FROM users",
        "--limit",
        "1",
        "--json",
    ]));
    assert_eq!(out["truncated"], true);
    assert_eq!(out["kind"], "read");

    let schema = json_out(quarry(&ws).args(["schema", "describe", "local", "--json"]));
    assert_eq!(schema["tables"][0]["name"], "users");
    assert_eq!(schema["tables"][0]["columns"][1]["name"], "email");
    quarry(&ws)
        .args(["schema", "describe", "local"])
        .assert()
        .success()
        .stdout(predicate::str::contains("table users"));
    quarry(&ws)
        .args([
            "query",
            "explain",
            "local",
            "SELECT * FROM users WHERE id = 1",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("QUERY PLAN"));
    let list = json_out(quarry(&ws).args(["connection", "list", "--json"]));
    assert_eq!(list["connections"][0]["name"], "local");
    quarry(&ws)
        .args(["connection", "test", "local"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("ok: local (sqlite)"));
}

#[test]
fn agents_read_but_writes_exit_3() {
    let (tmp, ws) = workspace();
    agent(&ws)
        .args(["query", "run", "local", "SELECT count(*) FROM users"])
        .assert()
        .success();
    agent(&ws)
        .args(["query", "run", "local", "DELETE FROM users"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("approval_required"))
        .stderr(predicate::str::contains("Ask the user"));
    agent(&ws)
        .args([
            "call",
            "query.run",
            "--input",
            r#"{"connection": "local", "sql": "DROP TABLE users"}"#,
        ])
        .assert()
        .code(3);
    // Nothing was deleted or dropped.
    let out = json_out(quarry(&ws).args([
        "query",
        "run",
        "local",
        "SELECT count(*) AS n FROM users",
        "--json",
    ]));
    assert_eq!(out["result_sets"][0]["rows"][0][0], 2);

    // The audit log names the agent.
    let audit = std::fs::read_to_string(tmp.path().join("ws/audit.jsonl")).unwrap();
    assert!(audit.contains(r#""harness":"test-harness""#), "{audit}");
    assert!(audit.contains("approval_required"));
}

#[test]
fn prod_connections_ask_agents_even_for_reads() {
    let (_tmp, ws) = workspace();
    std::fs::write(
        ws.join("connections/live.toml"),
        "engine = \"sqlite\"\npath = \"app.db\"\ntags = [\"prod\"]\n",
    )
    .unwrap();
    agent(&ws)
        .args(["query", "run", "live", "SELECT 1"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("prod"));
    quarry(&ws)
        .args(["query", "run", "live", "SELECT 1"])
        .assert()
        .success();
}

#[test]
fn saved_queries_run_by_file() {
    let (tmp, ws) = workspace();
    std::fs::write(ws.join("queries/emails.sql"), "SELECT email FROM users").unwrap();
    quarry(&ws)
        .args(["query", "run", "local", "--file", "queries/emails.sql"])
        .assert()
        .success()
        .stdout(predicate::str::contains("bob@example.com"));
    let audit = std::fs::read_to_string(tmp.path().join("ws/audit.jsonl")).unwrap();
    assert!(audit.contains(r#""query":"emails""#), "{audit}");
}

#[test]
fn passwords_are_user_only_and_masked() {
    let (tmp, ws) = workspace();
    std::fs::write(
        ws.join("connections/pg.toml"),
        "engine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\nuser = \"app\"\n",
    )
    .unwrap();
    agent(&ws)
        .args(["connection", "password", "pg"])
        .write_stdin("s3cret-value\n")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("for the user only"));
    agent(&ws)
        .args([
            "call",
            "secret.set",
            "--input",
            r#"{"connection": "pg", "value": "s3cret-value"}"#,
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("denied"));
    quarry(&ws)
        .args(["connection", "password", "pg"])
        .write_stdin("s3cret-value\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Stored the password"))
        .stdout(predicate::str::contains("s3cret").not());
    let audit = std::fs::read_to_string(tmp.path().join("ws/audit.jsonl")).unwrap();
    assert!(audit.contains("secret.set"));
    assert!(!audit.contains("s3cret"), "{audit}");
}

#[test]
fn usage_errors_exit_2() {
    let (_tmp, ws) = workspace();
    quarry(&ws)
        .args(["query", "run", "nope", "SELECT 1"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not_found"));
    quarry(&ws)
        .args(["call", "query.run", "--input", r#"{"connection": 1}"#])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid_input"));
    quarry(&ws).args(["call", "nothing.here"]).assert().code(2);
    let tmp = tempfile::tempdir().unwrap();
    quarry(tmp.path())
        .args(["connection", "list"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("quarry.toml"));
}

#[test]
fn actions_list_and_call() {
    let (_tmp, ws) = workspace();
    quarry(&ws)
        .args(["actions", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("query.run"))
        .stdout(predicate::str::contains("schema.describe"));
    let specs = json_out(quarry(&ws).args(["actions", "list", "--json"]));
    assert!(
        specs
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["input_schema"]["type"] == "object")
    );
    let out = json_out(quarry(&ws).args(["call", "connection.list"]));
    assert_eq!(out["connections"][0]["engine"], "sqlite");
}

#[test]
fn query_save_and_list() {
    let (_tmp, ws) = workspace();
    agent(&ws)
        .args(["query", "save", "top", "SELECT email FROM users"])
        .assert()
        .code(3);
    quarry(&ws)
        .args(["query", "save", "reports/top", "-"])
        .write_stdin("-- Users by id\nSELECT email FROM users ORDER BY id\n")
        .assert()
        .success()
        .stdout(predicate::str::contains("Saved reports/top"));
    quarry(&ws)
        .args(["query", "save", "reports/top", "SELECT 1"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("already exists"));
    quarry(&ws)
        .args(["query", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("reports/top"))
        .stdout(predicate::str::contains("Users by id"));
    let list = json_out(agent(&ws).args(["query", "list", "reports", "--json"]));
    assert_eq!(list["queries"][0]["path"], "queries/reports/top.sql");
    agent(&ws)
        .args(["query", "run", "local", "--file", "queries/reports/top.sql"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ada@example.com"));
}

#[test]
fn connection_add() {
    let (_tmp, ws) = workspace();
    agent(&ws)
        .args([
            "connection",
            "add",
            "app",
            "--engine",
            "postgres",
            "--host",
            "db",
        ])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("host db"));
    quarry(&ws)
        .args([
            "connection",
            "add",
            "app",
            "--engine",
            "postgres",
            "--host",
            "db",
            "--database",
            "app",
            "--user",
            "agent_ro",
            "--tag",
            "prod",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("quarry connection password app"));
    let text = std::fs::read_to_string(ws.join("connections/app.toml")).unwrap();
    assert!(text.contains("user = \"agent_ro\""), "{text}");
    assert!(text.contains("tags = [\"prod\"]"), "{text}");
    let list = json_out(quarry(&ws).args(["connection", "list", "--json"]));
    assert_eq!(list["connections"][0]["name"], "app");
    assert_eq!(list["connections"][0]["prod"], true);
    quarry(&ws)
        .args([
            "connection",
            "add",
            "app",
            "--engine",
            "sqlite",
            "--path",
            "x.db",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("already exists"));
    quarry(&ws)
        .args(["connection", "add", "bad", "--engine", "sqlite"])
        .assert()
        .code(2);
}

/// The user's policy.toml applies to agents before the built-in rules, and
/// `quarry policy` lists and explains the rules (to the user only).
#[test]
fn user_rules_apply_and_policy_explains_them() {
    let (_tmp, ws) = workspace();
    std::fs::write(
        policy_file(&ws),
        r#"
        [[rule]]
        id = "local-writes"
        connection = "local"
        kind = "write"
        decision = "allow"
        note = "a scratch database"

        [[rule]]
        id = "no-schema"
        action = "schema.describe"
        decision = "deny"
        "#,
    )
    .unwrap();
    // Allowed by the user's rule: runs without asking.
    agent(&ws)
        .args(["query", "run", "local", "DELETE FROM users WHERE id = 2"])
        .assert()
        .success();
    // DDL still asks (exit 3: nobody can answer in-process).
    agent(&ws)
        .args(["query", "run", "local", "DROP TABLE users"])
        .assert()
        .code(3);
    agent(&ws)
        .args(["schema", "describe", "local"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("user:no-schema").not())
        .stderr(predicate::str::contains("cannot run schema.describe"));

    let rules = json_out(quarry(&ws).args(["policy", "rules", "--json"]));
    let ids: Vec<&str> = rules["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["rule"].as_str().unwrap())
        .collect();
    let at = |id: &str| ids.iter().position(|r| *r == id).unwrap();
    assert!(at("fixed:secrets") < at("user:local-writes"));
    assert!(at("user:no-schema") < at("builtin:prod"));

    let test = json_out(quarry(&ws).args([
        "policy",
        "test",
        "--caller",
        "mcp:cursor",
        "query.run",
        r#"{"connection": "local", "sql": "UPDATE users SET email = 'x'"}"#,
        "--json",
    ]));
    assert_eq!(test["decision"], "allow");
    assert_eq!(test["rule"], "user:local-writes");
    assert_eq!(test["target"]["kind"], "write");
    let test = json_out(quarry(&ws).args([
        "policy",
        "test",
        "query.run",
        r#"{"connection": "local", "sql": "VACUUM"}"#,
        "--json",
    ]));
    assert_eq!(test["decision"], "ask");
    assert_eq!(test["rule"], "builtin:unknown");
    assert_eq!(test["grant"], "never");
    quarry(&ws)
        .args(["policy", "test", "query.run", "{"])
        .assert()
        .code(2);

    // Agents don't get to probe the rules.
    agent(&ws)
        .args(["policy", "rules"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("explained to the user only"));
    // The policy.test input's SQL is masked in the audit log too.
    let audit = std::fs::read_to_string(ws.join("audit.jsonl")).unwrap();
    assert!(!audit.contains("'x'"), "{audit}");
}
