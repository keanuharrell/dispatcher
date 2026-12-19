//! One-off requests (`dispatch get|post|...|send`), `ls`, the bare
//! `dispatch` status screen, help, completions, `open` and `setup`, end to
//! end and embedded (`--no-daemon`, a private socket, a temp HOME, an empty
//! PATH), against wiremock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_json, body_string, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic")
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

/// A temp dir with `ws/` (a copy of the fixture workspace), `plain/` (no
/// workspace) and `home/`, and a wiremock server on its own runtime.
struct Env {
    dir: TempDir,
    server: MockServer,
    runtime: tokio::runtime::Runtime,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), &dir.path().join("ws"));
        std::fs::create_dir_all(dir.path().join("plain")).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        Self {
            dir,
            server,
            runtime,
        }
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn plain(&self) -> PathBuf {
        self.dir.path().join("plain")
    }

    fn url(&self, route: &str) -> String {
        format!("{}{route}", self.server.uri())
    }

    fn mock(&self, mock: Mock) {
        self.runtime.block_on(mock.mount(&self.server));
    }

    /// `dispatch --no-daemon <args>` in `cwd`.
    fn dispatch_in(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.current_dir(cwd)
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("DISPATCHER_APP")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("GROK_HOME")
            .env_remove("REX_SESSION")
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home/.config"))
            .env("PATH", "")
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

    /// `dispatch` outside any workspace.
    fn dispatch(&self, args: &[&str]) -> Command {
        self.dispatch_in(&self.plain(), args)
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

fn json_out(out: &assert_cmd::assert::Assert) -> Value {
    serde_json::from_slice(&out.get_output().stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{}", stdout(out)))
}

// ---------------------------------------------------------------------------
// One-off requests

#[test]
fn get_prints_the_body_pretty_and_a_summary() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(query_param("page", "2"))
            .and(query_param("q", "a b"))
            .and(header("x-trace", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([{ "id": 1 }]))),
    );
    let out = env
        .dispatch(&[
            "get",
            &env.url("/users"),
            "page==2",
            "-q",
            "q=a b",
            "-H",
            "X-Trace: 1",
        ])
        .assert()
        .success();
    assert_eq!(stdout(&out), "[\n  {\n    \"id\": 1\n  }\n]\n");
    let err = stderr(&out);
    assert!(err.starts_with("200 OK · "), "{err}");
    assert!(err.contains("application/json"), "{err}");

    // --raw keeps the body as sent; -s drops the summary.
    let out = env
        .dispatch(&[
            "get",
            &env.url("/users?page=2&q=a%20b"),
            "-H",
            "X-Trace:1",
            "--raw",
            "-s",
        ])
        .assert()
        .success();
    assert_eq!(stdout(&out), r#"[{"id":1}]"#);
    assert_eq!(stderr(&out), "");
}

#[test]
fn fetch_is_a_hidden_alias_of_get() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([]))),
    );
    let out = env
        .dispatch(&["fetch", &env.url("/users"), "-s"])
        .assert()
        .success();
    assert_eq!(stdout(&out), "[]\n");
    let help = stdout(&env.dispatch(&["--help"]).assert().success());
    assert!(!help.contains("fetch"), "{help}");
}

#[test]
fn trace_prints_a_waterfall_and_json_has_the_phases() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/t"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok")),
    );
    let out = env
        .dispatch(&["get", &env.url("/t"), "--trace"])
        .assert()
        .success();
    let err = stderr(&out);
    let mut lines = err.lines();
    assert!(lines.next().unwrap().starts_with("200 OK · "), "{err}");
    let waterfall = lines.next().unwrap();
    assert!(waterfall.starts_with("dns "), "{err}");
    assert!(waterfall.contains(" · connect "), "{err}");
    assert!(waterfall.contains(" · download "), "{err}");
    assert!(waterfall.contains(" · total "), "{err}");

    let out = env
        .dispatch(&["get", &env.url("/t"), "--trace", "--json"])
        .assert()
        .success();
    let doc = json_out(&out);
    for phase in ["dns_ms", "connect_ms", "ttfb_ms", "download_ms", "total_ms"] {
        assert!(doc["timing"][phase].is_number(), "{phase}: {doc}");
    }
    assert!(doc["timing"]["tls_ms"].is_null(), "plain http");
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
}

#[test]
fn post_sends_json_from_data_and_items() {
    let env = Env::new();
    env.mock(
        Mock::given(method("POST"))
            .and(path("/users"))
            .and(header("content-type", "application/json"))
            .and(header("authorization", "Bearer x"))
            .and(body_json(
                json!({ "name": "ada", "age": 36, "admin": true }),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({ "id": 7 }))),
    );
    env.dispatch(&[
        "post",
        &env.url("/users"),
        "-d",
        r#"{"name":"ada","age":36,"admin":true}"#,
        "-H",
        "Authorization: Bearer x",
    ])
    .assert()
    .success()
    .stderr(predicate::str::starts_with("201 Created"));
    env.dispatch(&[
        "post",
        &env.url("/users"),
        "name=ada",
        "age:=36",
        "admin:=true",
        "Authorization:Bearer x",
    ])
    .assert()
    .success();

    // A body from a file; any method with `send`.
    std::fs::write(
        env.plain().join("user.json"),
        r#"{"name":"ada","age":36,"admin":true}"#,
    )
    .unwrap();
    env.mock(
        Mock::given(method("PUT"))
            .and(path("/users/7"))
            .and(body_string("plain text"))
            .respond_with(ResponseTemplate::new(204)),
    );
    env.dispatch(&[
        "post",
        &env.url("/users"),
        "-d",
        "@user.json",
        "-H",
        "Authorization: Bearer x",
    ])
    .assert()
    .success();
    env.dispatch(&["send", "put", &env.url("/users/7"), "-d", "plain text"])
        .assert()
        .success()
        .stderr(predicate::str::starts_with("204 No Content"));

    // -d and field items together are a usage error.
    env.dispatch(&["post", &env.url("/users"), "-d", "{}", "name=ada"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not both"));
}

#[test]
fn error_statuses_exit_1_and_still_print_the_body() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({ "error": "nope" }))),
    );
    let out = env
        .dispatch(&["get", &env.url("/missing")])
        .assert()
        .code(1);
    assert!(stdout(&out).contains("\"error\": \"nope\""));
    assert!(stderr(&out).starts_with("404 Not Found"));
    // --fail-on-status moves the line.
    env.dispatch(&["get", &env.url("/missing"), "--fail-on-status", "500"])
        .assert()
        .success();
}

#[test]
fn json_output_is_one_object() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET")).and(path("/users")).respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-request-id", "abc")
                .set_body_json(json!({ "users": [] })),
        ),
    );
    env.mock(
        Mock::given(method("DELETE"))
            .and(path("/users/1"))
            .respond_with(ResponseTemplate::new(409).set_body_string("conflict")),
    );
    let out = env
        .dispatch(&["get", &env.url("/users"), "--json"])
        .assert()
        .success();
    let doc = json_out(&out);
    assert_eq!(doc["ok"], true);
    assert_eq!(doc["status"], 200);
    assert_eq!(doc["reason"], "OK");
    assert_eq!(doc["method"], "GET");
    assert_eq!(doc["url"], env.url("/users"));
    assert_eq!(doc["body"], r#"{"users":[]}"#);
    assert_eq!(doc["json"], json!({ "users": [] }));
    assert_eq!(doc["exit_code"], 0);
    assert!(doc["timing"]["total_ms"].is_number());
    assert!(doc["response_id"].is_string());
    assert!(
        doc["headers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "x-request-id" && h["value"] == "abc")
    );
    // The summary line still goes to stderr, stdout stays pure JSON.
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));

    let doc = json_out(
        &env.dispatch(&["delete", &env.url("/users/1"), "--json"])
            .assert()
            .code(1),
    );
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["status"], 409);
    assert_eq!(doc["exit_code"], 1);
    assert!(doc.get("json").is_none());

    // Errors are JSON too.
    let doc = json_out(
        &env.dispatch(&["get", "http://127.0.0.1:1/x", "--json"])
            .assert()
            .code(1),
    );
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["code"], "transport");
    assert!(
        doc["hint"]
            .as_str()
            .unwrap()
            .contains("is the server running")
    );
}

#[test]
fn curl_and_shouting_habits_work() {
    let env = Env::new();
    env.mock(
        Mock::given(method("PATCH"))
            .and(path("/users/1"))
            .and(body_json(json!({ "name": "ada" })))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"b\":1,\"a\":2}")),
    );
    env.mock(
        Mock::given(method("POST"))
            .and(path("/users"))
            .respond_with(ResponseTemplate::new(201)),
    );
    let url = env.url("/users/1");
    // Upper-case verbs, curl's -X (also with `send`), -o FILE and -o json.
    env.dispatch(&["POST", &env.url("/users"), "-d", "{}"])
        .assert()
        .success();
    env.dispatch(&["post", &url, "-X", "PATCH", "name=ada"])
        .assert()
        .success();
    env.dispatch(&["send", "-X", "PATCH", &url, "name=ada"])
        .assert()
        .success();
    env.dispatch(&["patch", &url, "name=ada", "-o", "out.json"])
        .assert()
        .success()
        .stdout("")
        .stderr(predicate::str::contains("wrote 13 B to out.json"));
    assert_eq!(
        std::fs::read_to_string(env.plain().join("out.json")).unwrap(),
        r#"{"b":1,"a":2}"#
    );
    // Key order survives pretty-printing and --json.
    env.dispatch(&["patch", &url, "name=ada"])
        .assert()
        .success()
        .stdout("{\n  \"b\": 1,\n  \"a\": 2\n}\n");
    let out = env
        .dispatch(&["patch", &url, "name=ada", "-o", "json"])
        .assert()
        .success();
    assert!(
        stdout(&out).contains("\"json\": {\n    \"b\": 1,\n    \"a\": 2\n  }"),
        "{}",
        stdout(&out)
    );
    assert_eq!(json_out(&out)["json"], json!({ "a": 2, "b": 1 }));
    // A URL where the method goes, or an item where the URL goes.
    env.dispatch(&["send", &url])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("<URL>"));
    env.dispatch(&["send", &url, "name=ada"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("takes the method first"));
    env.dispatch(&["post", "name=ada", &url])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("the URL comes first"));
}

#[test]
fn include_prints_the_status_line_and_headers() {
    let env = Env::new();
    env.mock(
        Mock::given(method("HEAD"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).insert_header("x-a", "b")),
    );
    let out = env
        .dispatch(&["head", &env.url("/"), "-i"])
        .assert()
        .success();
    let text = stdout(&out);
    assert!(text.starts_with("HTTP/1.1 200 OK\n"), "{text}");
    assert!(text.contains("\nx-a: b\n"), "{text}");
}

#[test]
fn usage_errors_say_what_to_type() {
    let env = Env::new();
    // Nothing listens on port 1.
    env.dispatch(&["get", "127.0.0.1:1/health"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("transport: connect"))
        .stderr(predicate::str::contains("is the server running"));
    // Outside a workspace only --var values interpolate.
    env.dispatch(&["get", "{{base_url}}/health"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("missing variables: base_url"))
        .stderr(predicate::str::contains("--var base_url=VALUE"));
    env.dispatch(&["get", ":1/x", "--env", "dev"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("needs a workspace"));
    env.dispatch(&["get", ":1/x", "--save"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("dispatch init"));
    env.dispatch(&["post", ":1/x", "nonsense"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("field=value"));
    env.dispatch(&["get", ":1/x", "-H", "NoColon"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("'Name: value'"));
    // clap suggests close commands and flags.
    env.dispatch(&["gett", ":1/x"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("'get'"));
    env.dispatch(&["get", ":1/x", "--heder", "a:b"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--header"));
}

#[test]
fn inside_a_workspace_variables_and_secrets_apply() {
    let env = Env::new();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(header("authorization", "Bearer t0ken"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]")),
    );
    env.dispatch_in(
        &env.ws().join("requests"),
        &[
            "get",
            "{{base_url}}/users",
            "-H",
            "Authorization: Bearer {{token}}",
            "--var",
            &format!("base_url={}", env.server.uri()),
        ],
    )
    .assert()
    .success();
    env.dispatch_in(&env.ws(), &["get", ":1/x", "--env", "staging"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("available: dev, prod"));
}

#[test]
fn save_creates_a_request_that_run_sends_again() {
    let env = Env::new();
    env.mock(
        Mock::given(method("POST"))
            .and(path("/users"))
            .and(header("x-api", "1"))
            .and(body_json(json!({ "name": "ada" })))
            .respond_with(ResponseTemplate::new(201).set_body_string("{}")),
    );
    let url = env.url("/users");
    env.dispatch_in(
        &env.ws(),
        &[
            "post",
            &url,
            "name=ada",
            "X-Api:1",
            "--save",
            "users/new-user",
        ],
    )
    .assert()
    .success()
    .stderr(predicate::str::contains("saved as users/new-user"));
    let file = std::fs::read_to_string(env.ws().join("requests/users/new-user.toml")).unwrap();
    assert!(file.contains("method = \"POST\""), "{file}");
    assert!(file.contains(&url), "{file}");
    assert!(file.contains("X-Api"), "{file}");
    assert!(file.contains("type = \"json\""), "{file}");

    env.dispatch_in(&env.ws(), &["run", "users/new-user"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✓ 201 POST users/new-user"));
    env.dispatch_in(&env.ws(), &["ls", "users"])
        .assert()
        .success()
        .stdout(predicate::str::contains("users/new-user"));

    // --json reports the id; without an id, one is derived.
    let doc = json_out(
        &env.dispatch_in(
            &env.ws(),
            &["post", &url, "name=ada", "X-Api:1", "--save", "--json"],
        )
        .assert()
        .success(),
    );
    assert_eq!(doc["saved"], "post-users");
    assert!(env.ws().join("requests/post-users.toml").exists());
}

#[test]
fn save_keeps_credentials_and_the_host_out_of_the_file() {
    let env = Env::new();
    // dev's base_url points at the mock server.
    let dev = env.ws().join("environments/dev.toml");
    let text = std::fs::read_to_string(&dev).unwrap();
    std::fs::write(
        &dev,
        text.replace("http://localhost:8080", &env.server.uri()),
    )
    .unwrap();
    env.mock(
        Mock::given(method("GET"))
            .and(path("/me"))
            .and(header("authorization", "Bearer t0ken"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}")),
    );
    env.mock(
        Mock::given(method("GET"))
            .and(path("/admin"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}")),
    );
    let url = env.url("/me");
    // The same value as the stored `token` (DISPATCHER_SECRET_TOKEN): reused.
    let out = env
        .dispatch_in(
            &env.ws(),
            &[
                "get",
                &url,
                "-H",
                "Authorization: Bearer t0ken",
                "--save",
                "users/me",
            ],
        )
        .assert()
        .success();
    let err = stderr(&out);
    assert!(err.contains("saved the URL as {{base_url}}/me"), "{err}");
    assert!(
        err.contains("saved header Authorization as {{token}} (already stored)"),
        "{err}"
    );
    let file = std::fs::read_to_string(env.ws().join("requests/users/me.toml")).unwrap();
    assert!(file.contains("url = \"{{base_url}}/me\""), "{file}");
    assert!(file.contains("Bearer {{token}}"), "{file}");
    assert!(!file.contains("t0ken"), "{file}");
    assert!(!file.contains(&env.server.uri()), "{file}");
    env.dispatch_in(&env.ws(), &["run", "users/me"])
        .assert()
        .success();

    // A new value: a variable of its own, not stored without a terminal,
    // and the command that stores it.
    let url = env.url("/admin");
    let out = env
        .dispatch_in(
            &env.ws(),
            &["get", &url, "-H", "X-Api-Key: k-123", "--save", "admin"],
        )
        .assert()
        .success();
    let err = stderr(&out);
    assert!(
        err.contains("saved header X-Api-Key as {{x_api_key}} (not stored)"),
        "{err}"
    );
    assert!(err.contains("`dispatch secret set x_api_key`"), "{err}");
    let file = std::fs::read_to_string(env.ws().join("requests/admin.toml")).unwrap();
    assert!(file.contains("{{x_api_key}}"), "{file}");
    assert!(!file.contains("k-123"), "{file}");
}

#[test]
fn missing_variables_suggest_dispatch_secret_set() {
    let env = Env::new();
    let out = env
        .dispatch_in(
            &env.ws(),
            &[
                "get",
                &env.url("/x"),
                "-H",
                "Authorization: Bearer {{api_token}}",
            ],
        )
        .assert()
        .code(2);
    let err = stderr(&out);
    assert!(err.contains("dispatch secret set api_token"), "{err}");
}

// ---------------------------------------------------------------------------
// ls

#[test]
fn ls_follows_folder_toml_order() {
    let env = Env::new();
    std::fs::write(
        env.ws().join("requests/folder.toml"),
        "order = [\"users\"]\n",
    )
    .unwrap();
    std::fs::write(
        env.ws().join("requests/users/folder.toml"),
        "name = \"People\"\norder = [\"list-users\"]\n",
    )
    .unwrap();
    let doc = json_out(
        &env.dispatch_in(&env.ws(), &["ls", "--json"])
            .assert()
            .success(),
    );
    let ids: Vec<&str> = doc["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "users/list-users",
            "users/create-user",
            "forms/login",
            "health"
        ]
    );
}

#[test]
fn ls_lists_requests_in_tree_order() {
    let env = Env::new();
    let out = env.dispatch_in(&env.ws(), &["ls"]).assert().success();
    let lines: Vec<String> = stdout(&out)
        .lines()
        .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
        .collect();
    assert_eq!(
        lines,
        [
            "POST forms/login",
            "GET health",
            "POST users/create-user",
            "GET users/list-users",
        ]
    );
    assert!(stdout(&out).contains("List users"));

    let doc = json_out(
        &env.dispatch_in(&env.ws(), &["ls", "requests/users/", "--json"])
            .assert()
            .success(),
    );
    assert_eq!(
        doc["requests"],
        json!([
            { "id": "users/create-user", "method": "POST", "name": "Create user" },
            { "id": "users/list-users", "method": "GET", "name": "List users" },
        ])
    );
    env.dispatch_in(&env.ws(), &["ls", "nope"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("no requests under \"nope\""));
    env.dispatch(&["ls"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("dispatch init"))
        .stderr(predicate::str::contains("dispatch get"));
}

// ---------------------------------------------------------------------------
// Status screen

#[test]
fn bare_dispatch_prints_a_status_screen() {
    let env = Env::new();
    let out = env.dispatch(&[]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("workspace  none here"), "{text}");
    assert!(text.contains("daemon     not running"), "{text}");
    assert!(
        text.contains("dispatch get dispatche.rs/demo/api/users"),
        "{text}"
    );
    assert!(text.contains("dispatch init --example"), "{text}");
    // The parked built-in agent isn't mentioned without a credential.
    assert!(!text.contains("  agent "), "{text}");
    // It never starts a daemon.
    assert!(!env.dir.path().join("unused.sock").exists());

    let out = env.dispatch_in(&env.ws(), &[]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("Basic API"), "{text}");
    assert!(text.contains("4 requests · default env dev"), "{text}");
    assert!(text.contains("dispatch run forms/login"), "{text}");
    assert!(text.contains("dispatch ls"), "{text}");
    // dev declares token (DISPATCHER_SECRET_TOKEN is set) and password.
    assert!(
        text.contains("secrets    1 of 2 not set in dev: password"),
        "{text}"
    );
    assert!(text.contains("dispatch secret set password"), "{text}");
    assert!(!text.contains("t0ken"), "{text}");

    // DISPATCHER_SECRETS=env does without the keychain: no keychain line,
    // and nothing on stderr (a missing keychain is never a warning).
    assert!(!text.contains("keychain   "), "{text}");
    assert_eq!(stderr(&out), "");

    let doc = json_out(&env.dispatch_in(&env.ws(), &["--json"]).assert().success());
    assert_eq!(doc["keychain"]["available"], Value::Null);
    assert_eq!(doc["secrets"]["unset"], json!(["password"]));
    assert_eq!(doc["secrets"]["declared"], 2);
    assert_eq!(doc["workspace"]["name"], "Basic API");
    assert_eq!(doc["workspace"]["requests"], 4);
    assert_eq!(doc["workspace"]["environments"], json!(["dev", "prod"]));
    assert_eq!(doc["daemon"]["running"], false);
    assert_eq!(doc["agent"]["credential"], Value::Null);
    assert!(doc["next"].as_array().unwrap().len() >= 2);

    let doc = json_out(&env.dispatch(&["status", "--json"]).assert().success());
    assert_eq!(doc["workspace"], Value::Null);

    // An API key in the environment is reported by source, never by value.
    let out = env
        .dispatch(&[])
        .env("ANTHROPIC_API_KEY", "sk-test-secret")
        .assert()
        .success();
    let text = stdout(&out);
    assert!(text.contains("environment (ANTHROPIC_API_KEY)"), "{text}");
    assert!(!text.contains("sk-test-secret"));
}

// ---------------------------------------------------------------------------
// Help, completions, open, setup

#[test]
fn top_level_help_is_grouped_with_examples() {
    let env = Env::new();
    let text = stdout(&env.dispatch(&["--help"]).assert().success());
    for heading in [
        "Requests:",
        "Browser:",
        "Agents & MCP:",
        "Advanced:",
        "Global options",
        "Examples:",
    ] {
        assert!(text.contains(heading), "no {heading:?} in:\n{text}");
    }
    assert!(text.contains("get, post, put, patch, delete, head"));
    assert!(text.contains("dispatch help agents"));
    assert_eq!(text.matches("--no-daemon").count(), 1, "{text}");
}

#[test]
fn subcommand_help_has_examples_and_no_daemon_plumbing() {
    let env = Env::new();
    for cmd in [
        "get",
        "post",
        "send",
        "run",
        "ls",
        "init",
        "import",
        "export",
        "call",
        "agent",
        "mcp",
        "browser",
        "approvals",
        "daemon",
        "completions",
    ] {
        for flag in ["-h", "--help"] {
            let text = stdout(&env.dispatch(&[cmd, flag]).assert().success());
            assert!(
                text.contains("Examples:"),
                "{cmd} {flag} has no examples:\n{text}"
            );
            assert!(
                !text.contains("--socket <PATH>")
                    && !text.contains("Run actions in the daemon")
                    && !text.contains("Run actions in this process"),
                "{cmd} {flag} repeats the daemon flags:\n{text}"
            );
            assert!(!text.contains("--version"), "{cmd} {flag}:\n{text}");
        }
    }
    // The daemon's help explains them once.
    let text = stdout(&env.dispatch(&["daemon", "--help"]).assert().success());
    assert!(
        text.contains("--no-daemon  always run in this process"),
        "{text}"
    );
    // The flags still work anywhere, and so does -V.
    env.dispatch(&["init", "-V"])
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_agents_prints_the_guide() {
    let env = Env::new();
    let guide =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agents-guide.txt"))
            .unwrap();
    env.dispatch(&["help", "agents"])
        .assert()
        .success()
        .stdout(guide.clone());
    assert!(guide.lines().count() <= 50, "keep the guide compact");
    env.dispatch(&["help", "get"])
        .assert()
        .success()
        .stdout(predicate::str::contains("dispatch get [OPTIONS] <URL>"));
    env.dispatch(&["help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Requests:"));
    env.dispatch(&["help", "nope"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("topics: agents"));
}

#[test]
fn readme_embeds_the_agents_guide() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let guide =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/agents-guide.txt"))
            .unwrap();
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let start = "<!-- agents-guide:start -->\n```markdown\n";
    let end = "```\n<!-- agents-guide:end -->";
    let from = readme
        .find(start)
        .expect("README has the agents-guide markers")
        + start.len();
    let to = readme[from..].find(end).unwrap() + from;
    assert_eq!(
        &readme[from..to],
        guide,
        "README.md's agents guide differs from crates/dispatcher-cli/src/agents-guide.txt; copy it over"
    );
}

#[test]
fn completions_for_every_shell() {
    let env = Env::new();
    env.dispatch(&["completions", "zsh"])
        .assert()
        .success()
        .stdout(predicate::str::contains("#compdef dispatch"))
        .stdout(predicate::str::contains("post"));
    for shell in ["bash", "fish", "elvish", "powershell"] {
        let out = env.dispatch(&["completions", shell]).assert().success();
        assert!(stdout(&out).len() > 1000, "{shell}");
    }
    env.dispatch(&["completions", "tcsh"]).assert().code(2);
}

#[test]
fn open_without_the_app_says_so() {
    let env = Env::new();
    env.dispatch(&["open"])
        .env("DISPATCHER_APP", env.dir.path().join("no-such-app"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("cannot open the desktop app"));
}

#[test]
fn setup_without_a_terminal_prints_the_steps() {
    let env = Env::new();
    let out = env.dispatch(&["setup"]).assert().success();
    let text = stdout(&out);
    for step in [
        "dispatch init",
        "dispatch browser install",
        "dispatch mcp config",
    ] {
        assert!(text.contains(step), "{step} missing:\n{text}");
    }
    assert!(!text.contains("dispatch agent"), "{text}");
    // Nothing was done.
    assert!(!env.plain().join("dispatcher.toml").exists());
    let text = stdout(&env.dispatch_in(&env.ws(), &["setup"]).assert().success());
    assert!(text.contains("already in"), "{text}");
}

/// Issue #51: a workspace secret the API echoes back is masked in the
/// CLI's `--json` and human output (both read the stored response).
#[test]
fn secrets_echoed_by_the_server_are_masked() {
    const SECRET: &str = "t0ken-echoed-by-the-api";
    let env = Env::new();
    env.mock(Mock::given(method("GET")).and(path("/echo")).respond_with(
        |req: &wiremock::Request| {
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            ResponseTemplate::new(200)
                .insert_header("x-echo", auth.as_str())
                .set_body_json(json!({ "authorization": auth }))
        },
    ));
    let base = format!("base_url={}", env.server.uri());
    let args = [
        "get",
        "{{base_url}}/echo",
        "-H",
        "Authorization: Bearer {{token}}",
        "--var",
        &base,
    ];
    let mut json_args = args.to_vec();
    json_args.push("--json");
    let out = env
        .dispatch_in(&env.ws(), &json_args)
        .env("DISPATCHER_SECRET_TOKEN", SECRET)
        .assert()
        .success();
    let doc = json_out(&out);
    assert_eq!(doc["json"], json!({ "authorization": "Bearer ••••" }));
    assert!(
        doc["headers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["name"] == "x-echo" && h["value"] == "Bearer ••••"),
        "{doc}"
    );
    assert!(!stdout(&out).contains(SECRET), "{}", stdout(&out));

    let mut verbose = args.to_vec();
    verbose.push("-i");
    let out = env
        .dispatch_in(&env.ws(), &verbose)
        .env("DISPATCHER_SECRET_TOKEN", SECRET)
        .assert()
        .success();
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert!(text.contains("Bearer ••••"), "{text}");
    assert!(!text.contains(SECRET), "{text}");
}
