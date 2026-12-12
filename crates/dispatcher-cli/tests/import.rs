//! `dispatch import curl|har|http` and `dispatch export curl|http` end to end,
//! embedded (`--no-daemon`), against a temp copy of `tests/fixtures/basic`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixtures().join("basic"), &dir.path().join("ws"));
        Self { dir }
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    /// `dispatch --no-daemon <args>` in the workspace, secrets from env only.
    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.current_dir(self.ws())
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("DISPATCHER_SECRET_TOKEN", "t0ken")
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .arg("--no-daemon")
            .arg("--socket")
            .arg(self.dir.path().join("unused.sock"))
            .args(args)
            .timeout(Duration::from_secs(60));
        cmd
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.ws().join(rel)).unwrap()
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

#[test]
fn import_curl_saves_a_request_without_credentials() {
    let env = Env::new();
    let out = env
        .dispatch(&[
            "import",
            "curl",
            "--folder",
            "imported",
            "curl https://api.example.com/v1/items -H 'Authorization: Bearer s3cret' -d '{\"a\":1}'",
        ])
        .assert()
        .success();
    assert_eq!(
        stdout(&out).trim(),
        "Created imported/post-v1-items (POST https://api.example.com/v1/items)"
    );
    let err = stderr(&out);
    assert!(
        err.contains("credential: header Authorization -> {{token}}"),
        "{err}"
    );
    let file = env.read("requests/imported/post-v1-items.toml");
    assert!(file.contains("Bearer {{token}}"), "{file}");
    assert!(!file.contains("s3cret"), "{file}");
}

#[test]
fn import_curl_reads_stdin_and_previews() {
    let env = Env::new();
    let out = env
        .dispatch(&["import", "curl", "--dry-run", "--json"])
        .write_stdin(std::fs::read_to_string(fixtures().join("curl/firefox-form.sh")).unwrap())
        .assert()
        .success();
    let output: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(output["request"]["name"], "POST /login");
    assert_eq!(output["request"]["body"]["type"], "form");
    assert!(!env.ws().join("requests/post-login.toml").exists());
}

#[test]
fn import_curl_accepts_the_words_after_a_double_dash() {
    let env = Env::new();
    env.dispatch(&[
        "import",
        "curl",
        "--name",
        "Make thing",
        "--",
        "curl",
        "-X",
        "PUT",
        "https://x.io/things/1",
        "-H",
        "X-Note: it's fine",
    ])
    .assert()
    .success()
    .stdout(predicate::str::contains(
        "Created make-thing (PUT https://x.io/things/1)",
    ));
    assert!(env.read("requests/make-thing.toml").contains("it's fine"));
}

#[test]
fn import_curl_errors() {
    let env = Env::new();
    env.dispatch(&["import", "curl", "wget https://x.io"])
        .assert()
        .code(2)
        .stderr(predicate::str::starts_with("error: "));
    env.dispatch(&["import", "curl", "--json", "wget https://x.io"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("invalid_input"));
    // The env-only secret store can't store values: fail before writing,
    // with a plain `error:` line and exit 2.
    let out = env
        .dispatch(&[
            "import",
            "curl",
            "--secret-env",
            "dev",
            "curl https://x.io/a -H 'Cookie: a=b'",
        ])
        .assert()
        .code(2);
    let err = stderr(&out);
    assert!(err.starts_with("error: "), "{err}");
    assert!(err.contains("writable secret store"), "{err}");
    assert!(!err.contains('{'), "{err}");
    assert!(!env.ws().join("requests/get-a.toml").exists());
}

#[test]
fn import_har_with_filters() {
    let env = Env::new();
    let har = fixtures().join("har/app.har");
    let out = env
        .dispatch(&[
            "import",
            "har",
            har.to_str().unwrap(),
            "--folder",
            "api",
            "--host",
            "api.example.com",
            "--method",
            "GET",
            "--method",
            "POST",
        ])
        .assert()
        .success();
    let listed = stdout(&out);
    assert!(
        listed.contains("api/get-v1-me  GET https://api.example.com/v1/me"),
        "{listed}"
    );
    assert!(listed.contains("api/post-v1-projects  POST"), "{listed}");
    let err = stderr(&out);
    assert!(err.contains("Imported 2 of 11 entries"), "{err}");
    assert!(
        err.contains("credential: header cookie -> {{cookie}}"),
        "{err}"
    );
    let file = env.read("requests/api/get-v1-me.toml");
    assert!(
        !file.contains("tok-abc") && !file.contains("sess-123"),
        "{file}"
    );

    env.dispatch(&["import", "har", "missing.har"])
        .assert()
        .code(2);
}

#[test]
fn export_curl_keeps_or_resolves_variables() {
    let env = Env::new();
    env.dispatch(&["export", "curl", "users/create-user"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("curl '{{base_url}}/users'"))
        .stdout(predicate::str::contains("Bearer {{token}}"));

    let out = env
        .dispatch(&["export", "curl", "users/create-user", "--resolve"])
        .assert()
        .success();
    let command = stdout(&out);
    assert!(
        command.starts_with("curl http://localhost:8080/users"),
        "{command}"
    );
    assert!(
        command.contains("Bearer ••••") && !command.contains("t0ken"),
        "{command}"
    );
    assert!(stderr(&out).contains("masked"));

    env.dispatch(&[
        "export",
        "curl",
        "users/create-user",
        "--resolve",
        "--reveal-secrets",
    ])
    .assert()
    .success()
    .stdout(predicate::str::contains("Bearer t0ken"));

    env.dispatch(&["export", "curl", "nope"]).assert().code(2);
}

#[test]
fn call_request_to_curl() {
    let env = Env::new();
    let out = env
        .dispatch(&[
            "call",
            "request.to_curl",
            "--input",
            r#"{"id":"users/create-user"}"#,
        ])
        .assert()
        .success();
    let output: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert!(output["command"].as_str().unwrap().contains("--data-raw"));
}

#[test]
fn import_http_reports_skipped_lines() {
    let env = Env::new();
    let file = fixtures().join("http/jetbrains.http");
    let out = env
        .dispatch(&["import", "http", file.to_str().unwrap(), "--folder", "jb"])
        .assert()
        .success();
    let listed = stdout(&out);
    assert!(
        listed.contains("jb/create-project  POST {{host}}/v1/projects"),
        "{listed}"
    );
    let err = stderr(&out);
    assert!(err.contains("Imported 6 requests"), "{err}");
    assert!(err.contains("line 22: response handler"), "{err}");
    assert!(err.contains("line 2: file variable @host"), "{err}");
    assert!(!err.contains("not-a-real-token"), "{err}");
    assert!(env.ws().join("requests/jb/search.toml").exists());

    // stdin, dry run, JSON.
    let out = env
        .dispatch(&["import", "http", "-", "--dry-run", "--json"])
        .write_stdin("### Ping\nGET https://x.io/ping\n")
        .assert()
        .success();
    let output: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(output["imported"][0]["name"], "Ping");
    assert!(!env.ws().join("requests/ping.toml").exists());

    env.dispatch(&["import", "http", "missing.http"])
        .assert()
        .code(2);
    env.dispatch(&["import", "http", "-"])
        .write_stdin("# nothing here\n")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("error: no requests found"));
}

#[test]
fn export_http_round_trips_through_import() {
    let env = Env::new();
    env.dispatch(&["export", "http", "users/create-user"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("### "))
        .stdout(predicate::str::contains("POST {{base_url}}/users\n"))
        .stdout(predicate::str::contains("Bearer {{token}}"));

    let out_file = env.dir.path().join("all.http");
    let out = env
        .dispatch(&["export", "http", "-o", out_file.to_str().unwrap()])
        .assert()
        .success();
    assert!(stderr(&out).contains("Wrote "), "{}", stderr(&out));
    let text = std::fs::read_to_string(&out_file).unwrap();
    assert!(text.contains("### "), "{text}");

    env.dispatch(&[
        "import",
        "http",
        out_file.to_str().unwrap(),
        "--folder",
        "copy",
    ])
    .assert()
    .success();
    let again = env
        .dispatch(&["export", "http", "--folder", "copy"])
        .assert()
        .success();
    // Same sections (ids, and so the order, differ).
    let sections = |text: &str| {
        let mut parts: Vec<String> = text.split("### ").map(|p| p.trim().to_owned()).collect();
        parts.sort();
        parts
    };
    assert_eq!(sections(&stdout(&again)), sections(&text));

    env.dispatch(&["export", "http", "--folder", "nope"])
        .assert()
        .code(2);
    env.dispatch(&["export", "http", "a", "--folder", "b"])
        .assert()
        .code(2);
}
