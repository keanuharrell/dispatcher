//! `dispatch run|actions|call|init` end to end, embedded (`--no-daemon`),
//! against wiremock and a temp copy of `tests/fixtures/basic`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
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

/// A temp copy of the fixture workspace and a wiremock server, kept alive
/// on its own runtime while the (blocking) commands run.
struct Env {
    dir: TempDir,
    server: MockServer,
    runtime: tokio::runtime::Runtime,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(&fixture(), &dir.path().join("ws"));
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

    fn mock(&self, mock: Mock) {
        self.runtime.block_on(mock.mount(&self.server));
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
            .env("DISPATCHER_SECRET_PASSWORD", "hunter2")
            .arg("--no-daemon")
            .arg("--socket")
            .arg(self.dir.path().join("unused.sock"))
            .args(args)
            .timeout(Duration::from_secs(60));
        cmd
    }

    /// `dispatch run <args> --var base_url=<mock>`.
    fn run(&self, args: &[&str]) -> Command {
        let mut cmd = self.dispatch(&["run"]);
        cmd.args(args)
            .arg("--var")
            .arg(format!("base_url={}", self.server.uri()));
        cmd
    }
}

fn ok_mocks(env: &Env) {
    env.mock(
        Mock::given(method("GET"))
            .and(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok")),
    );
    env.mock(
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(header("authorization", "Bearer t0ken"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]")),
    );
    env.mock(
        Mock::given(method("POST"))
            .and(path("/users"))
            .respond_with(ResponseTemplate::new(201).set_body_string("{\"id\":1}")),
    );
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn json(out: &assert_cmd::assert::Assert) -> Value {
    serde_json::from_slice(&out.get_output().stdout).unwrap()
}

#[test]
fn runs_a_request_by_id() {
    let env = Env::new();
    ok_mocks(&env);
    let out = env.run(&["health"]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("✓ 200 GET health"), "{text}");
    assert!(text.contains("1 request: 1 passed"), "{text}");
    assert!(!text.contains('\u{1b}'), "NO_COLOR: {text:?}");
}

#[test]
fn run_trace_prints_phases_and_puts_them_in_json() {
    let env = Env::new();
    ok_mocks(&env);
    let out = env.run(&["health", "--trace"]).assert().success();
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("dns "), "{err}");
    assert!(err.contains(" · connect "), "{err}");
    assert!(err.contains(" · ttfb "), "{err}");
    assert!(err.contains(" · total "), "{err}");
    assert!(!err.contains("tls "), "plain http: {err}");

    let doc = json(
        &env.run(&["health", "--trace", "-o", "json"])
            .assert()
            .success(),
    );
    let timing = &doc["results"][0]["timing"];
    for phase in ["dns_ms", "connect_ms", "ttfb_ms", "download_ms", "total_ms"] {
        assert!(timing[phase].is_number(), "{phase}: {timing}");
    }
    // Without --trace: no phases.
    let doc = json(&env.run(&["health", "-o", "json"]).assert().success());
    assert!(doc["results"][0]["timing"]["dns_ms"].is_null());
}

#[test]
fn runs_a_request_by_file_path() {
    let env = Env::new();
    ok_mocks(&env);
    let out = env
        .run(&["requests/users/list-users.toml"])
        .assert()
        .success();
    assert!(stdout(&out).contains("✓ 200 GET users/list-users"));

    // Relative to the current directory too.
    let mut cmd = env.run(&["list-users.toml"]);
    cmd.current_dir(env.ws().join("requests/users"));
    let out = cmd.assert().success();
    assert!(stdout(&out).contains("users/list-users"));
}

#[test]
fn runs_a_folder_in_path_order() {
    let env = Env::new();
    ok_mocks(&env);
    for target in ["users", "requests/users", "users/"] {
        let out = env.run(&[target]).assert().success();
        let text = stdout(&out);
        let create = text.find("users/create-user").expect(&text);
        let list = text.find("users/list-users").expect(&text);
        assert!(create < list, "{text}");
        assert!(text.contains("2 requests: 2 passed"), "{text}");
    }
}

#[test]
fn exit_1_on_server_error_unless_fail_on_status_allows_it() {
    let env = Env::new();
    env.mock(
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom")),
    );
    let out = env.run(&["health"]).assert().code(1);
    assert!(stdout(&out).contains("✗ 500 GET health"));
    env.run(&["health", "--fail-on-status", "600"])
        .assert()
        .success();
}

#[test]
fn exit_1_on_connection_refused() {
    let env = Env::new();
    let out = env
        .dispatch(&["run", "health", "--var", "base_url=http://127.0.0.1:9"])
        .assert()
        .code(1);
    let text = stdout(&out);
    assert!(text.contains("✗ ERR GET health"), "{text}");
    assert!(text.contains("transport: connect"), "{text}");
}

#[test]
fn exit_2_on_missing_variable_and_names_it() {
    let env = Env::new();
    let out = env
        .dispatch(&["run", "users/list-users", "--var", "base_url=http://x"])
        .env_remove("DISPATCHER_SECRET_TOKEN")
        .assert()
        .code(2);
    let text = stdout(&out);
    assert!(text.contains("missing variables: token"), "{text}");
    assert!(text.contains("DISPATCHER_SECRET_TOKEN"), "{text}");
}

#[test]
fn exit_2_when_secret_variable_is_empty() {
    let env = Env::new();
    let out = env
        .dispatch(&["run", "users/list-users", "--var", "base_url=http://x"])
        .env("DISPATCHER_SECRET_TOKEN", "")
        .assert()
        .code(2);
    let text = stdout(&out);
    assert!(text.contains("missing variables: token"), "{text}");
}

#[test]
fn watch_rejects_json_output_and_no_daemon() {
    let env = Env::new();
    let out = env
        .run(&["health", "--watch", "--output", "json"])
        .assert()
        .code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("--watch prints human output only"), "{err}");
    // `dispatch()` passes --no-daemon.
    let out = env.run(&["health", "--watch"]).assert().code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("--watch needs the daemon"), "{err}");
}

#[test]
fn exit_2_on_unknown_target_with_suggestions() {
    let env = Env::new();
    env.run(&["users/creat-user"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains(
            "unknown target \"users/creat-user\"",
        ))
        .stderr(predicate::str::contains("did you mean"))
        .stderr(predicate::str::contains("users/create-user"));
    env.run(&["health", "--env", "staging"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("available: dev, prod"));
}

#[test]
fn json_output_shape() {
    let env = Env::new();
    ok_mocks(&env);
    env.mock(Mock::given(path("/login")).respond_with(ResponseTemplate::new(404)));
    let out = env
        .run(&["health", "forms/login", "--output", "json", "--show-body"])
        .assert()
        .code(1);
    let doc = json(&out);
    let results = doc["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["id"], "health");
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[0]["status"], 200);
    assert_eq!(results[0]["body"], "ok");
    assert!(results[0]["response_id"].is_string());
    assert!(results[0]["timing"]["total_ms"].is_number());
    assert_eq!(results[1]["id"], "forms/login");
    assert_eq!(results[1]["ok"], false);
    assert_eq!(results[1]["status"], 404);
    let summary = &doc["summary"];
    assert_eq!(summary["total"], 2);
    assert_eq!(summary["passed"], 1);
    assert_eq!(summary["failed"], 1);
    assert_eq!(summary["exit_code"], 1);
    assert_eq!(summary["backend"], "embedded");
    assert_eq!(summary["env"], "dev");
}

#[test]
fn parallel_keeps_input_order() {
    let env = Env::new();
    // The first request is the slowest; output must still start with it.
    env.mock(
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(400))),
    );
    env.mock(Mock::given(path("/users")).respond_with(ResponseTemplate::new(200)));
    env.mock(Mock::given(path("/login")).respond_with(ResponseTemplate::new(200)));
    let out = env
        .run(&[
            "health",
            "users",
            "forms",
            "--parallel",
            "4",
            "--output",
            "json",
        ])
        .assert()
        .success();
    let doc = json(&out);
    let ids: Vec<&str> = doc["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "health",
            "users/create-user",
            "users/list-users",
            "forms/login"
        ]
    );
    // Concurrent: well under the sequential 4 x 400 ms if they all waited.
    assert!(doc["summary"]["duration_ms"].as_u64().unwrap() < 1500);
}

#[test]
fn actions_list_contains_request_send() {
    let env = Env::new();
    env.dispatch(&["actions", "list"])
        .assert()
        .success()
        .stdout(predicate::str::is_match(r"(?m)^request\.send\s+external\s+").unwrap());
    let out = env
        .dispatch(&["actions", "list", "--json"])
        .assert()
        .success();
    let specs = json(&out);
    let send = specs
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "request.send")
        .unwrap();
    assert!(send["input_schema"]["properties"]["id"].is_object());
}

#[test]
fn call_workspace_list() {
    let env = Env::new();
    let out = env.dispatch(&["call", "workspace.list"]).assert().success();
    assert_eq!(json(&out), serde_json::json!({ "workspaces": [] }));
}

#[test]
fn call_fills_in_the_workspace() {
    let env = Env::new();
    let out = env
        .dispatch(&["call", "request.get", "--input", r#"{"id":"health"}"#])
        .assert()
        .success();
    assert_eq!(json(&out)["request"]["name"], "Health");

    let mut cmd = env.dispatch(&["call", "request.get", "--input", "-"]);
    cmd.write_stdin(r#"{"id":"users/list-users"}"#);
    let out = cmd.assert().success();
    assert_eq!(json(&out)["request"]["method"], "GET");
}

#[test]
fn call_with_invalid_input_is_a_json_error() {
    let env = Env::new();
    let out = env
        .dispatch(&["call", "request.get", "--input", r#"{"nope":1}"#])
        .assert()
        .code(2);
    let error: Value = serde_json::from_slice(&out.get_output().stderr).unwrap();
    assert_eq!(error["code"], "invalid_input");

    let out = env
        .dispatch(&["call", "workspace.list", "--input", "{not json"])
        .assert()
        .code(2);
    let error: Value = serde_json::from_slice(&out.get_output().stderr).unwrap();
    assert_eq!(error["code"], "invalid_input");

    env.dispatch(&["call", "no.such"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("not_found"));
}

#[test]
fn call_detach_needs_the_daemon() {
    let env = Env::new();
    env.dispatch(&["call", "workspace.list", "--detach"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--detach needs the daemon"));
}

#[test]
fn init_then_run_fails_cleanly() {
    let env = Env::new();
    let mut cmd = env.dispatch(&["init", "fresh", "--name", "Fresh API"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("Created workspace \"Fresh API\""))
        .stdout(predicate::str::contains("Next steps"));
    let root = env.dir.path().join("fresh");
    assert!(root.join("dispatcher.toml").is_file());
    assert!(root.join("environments/dev.toml").is_file());

    let mut cmd = env.dispatch(&["run", "."]);
    cmd.current_dir(&root);
    cmd.assert()
        .code(2)
        .stderr(predicate::str::contains("no requests"));
    let mut cmd = env.dispatch(&["run", "hello"]);
    cmd.current_dir(&root);
    cmd.assert()
        .code(2)
        .stderr(predicate::str::contains("has no requests yet"));

    // A second init is a usage error.
    let mut cmd = env.dispatch(&["init", "fresh"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .code(2)
        .stderr(predicate::str::contains("already a Dispatcher workspace"));
}

#[test]
fn init_example_creates_the_demo_workspace() {
    let env = Env::new();
    let mut cmd = env.dispatch(&["init", "--example"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .success()
        .stdout(predicate::str::contains(
            "Created the demo workspace \"Dispatcher demo API\"",
        ))
        .stdout(predicate::str::contains("cd dispatcher-demo"));
    let root = env.dir.path().join("dispatcher-demo");
    let manifest = std::fs::read_to_string(root.join("dispatcher.toml")).unwrap();
    assert!(
        manifest.contains("default_environment = \"demo\""),
        "{manifest}"
    );
    assert!(root.join("environments/local.toml").is_file());

    let mut cmd = env.dispatch(&["ls"]);
    cmd.current_dir(&root);
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("users/list-users"))
        .stdout(predicate::str::contains("auth/log-in"));

    // No token in the manifest: auth/log-in captures it, auth/me uses it.
    assert!(!manifest.contains("token ="), "{manifest}");
    env.mock(
        Mock::given(method("POST"))
            .and(path("/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"token":"demo-T0ken-value-123","token_type":"Bearer","user":{"email":"demo@dispatche.rs"}}"#,
                "application/json",
            )),
    );
    env.mock(
        Mock::given(method("GET"))
            .and(path("/me"))
            .and(header("authorization", "Bearer demo-T0ken-value-123"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(r#"{"email":"demo@dispatche.rs"}"#, "application/json"),
            ),
    );
    let mut cmd = env.dispatch(&["run", "auth", "--var"]);
    cmd.arg(format!("base_url={}", env.server.uri()))
        .current_dir(&root);
    let out = cmd.assert().success();
    let text = stdout(&out);
    assert!(text.contains("captured token"), "{text}");
    assert!(!text.contains("demo-T0ken-value-123"), "{text}");

    // Into a named directory, with another name; a second time is exit 2.
    let mut cmd = env.dispatch(&["init", "--example", "other", "--name", "Mine"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .success()
        .stdout(predicate::str::contains("\"Mine\""));
    let mut cmd = env.dispatch(&["init", "--example", "other"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .code(2)
        .stderr(predicate::str::contains("already a Dispatcher workspace"));
}

#[test]
fn no_workspace_is_a_usage_error() {
    let env = Env::new();
    let mut cmd = env.dispatch(&["run", "health"]);
    cmd.current_dir(env.dir.path());
    cmd.assert()
        .code(2)
        .stderr(predicate::str::contains("dispatch init"));
}

#[test]
fn verbose_logs_have_no_colors_when_stderr_is_not_a_terminal() {
    let env = Env::new();
    let mut cmd = env.dispatch(&["-v", "call", "workspace.list"]);
    cmd.env_remove("NO_COLOR");
    let out = cmd.assert().success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(stderr.contains("backend: embedded"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
}

#[cfg(not(feature = "impersonate"))]
#[test]
fn impersonated_sends_name_the_missing_build_feature() {
    let env = Env::new();
    ok_mocks(&env);
    let out = env
        .run(&["health", "--mode", "impersonated"])
        .env(
            "DISPATCHER_BROWSER_CONFIG",
            env.dir.path().join("browser.toml"),
        )
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    let text = format!("{}{stderr}", stdout(&out));
    assert!(
        text.contains("compiled without impersonation; rebuild with --features impersonate"),
        "{text}"
    );
    let received = env.runtime.block_on(env.server.received_requests());
    assert!(received.unwrap().is_empty());
}

#[cfg(feature = "impersonate")]
#[test]
fn run_mode_and_profile_need_per_domain_enablement() {
    let env = Env::new();
    ok_mocks(&env);
    let config = env.dir.path().join("browser.toml");

    // Not enabled: refused before anything is sent, naming the fix.
    let out = env
        .run(&["health", "--profile", "firefox"])
        .env("DISPATCHER_BROWSER_CONFIG", &config)
        .assert()
        .code(1);
    let text = stdout(&out);
    assert!(
        text.contains("dispatch browser impersonate allow 127.0.0.1"),
        "{text}"
    );
    let received = env.runtime.block_on(env.server.received_requests());
    assert!(received.unwrap().is_empty());

    env.dispatch(&["browser", "impersonate", "allow", "127.0.0.1"])
        .env("DISPATCHER_BROWSER_CONFIG", &config)
        .assert()
        .success()
        .stdout(predicate::str::contains("impersonated requests"));
    env.run(&["health", "--profile", "firefox"])
        .env("DISPATCHER_BROWSER_CONFIG", &config)
        .assert()
        .success();
    env.run(&["health", "--mode", "impersonated"])
        .env("DISPATCHER_BROWSER_CONFIG", &config)
        .assert()
        .success();
    let received = env
        .runtime
        .block_on(env.server.received_requests())
        .unwrap();
    let ua = |i: usize| {
        received[i]
            .headers
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
    };
    assert!(ua(0).contains("Firefox/"), "{}", ua(0));
    assert!(ua(1).contains("Chrome/"), "{}", ua(1));
}

#[test]
fn run_browser_cookies_need_cookie_consent() {
    let env = Env::new();
    ok_mocks(&env);
    let out = env
        .run(&["health", "--browser-cookies"])
        .env(
            "DISPATCHER_BROWSER_CONFIG",
            env.dir.path().join("browser.toml"),
        )
        .assert()
        .code(1);
    let text = stdout(&out);
    assert!(
        text.contains("dispatch browser cookies allow 127.0.0.1"),
        "{text}"
    );
}

// ---------------------------------------------------------------------------
// [expect] and [capture]

const JWT: &str = "jwt-S3cret-value-123";

/// `flow/`: a login that captures a token (and a plain id), then a request
/// that uses both, ordered by folder.toml (`b-login` before `a-me`).
fn flow(env: &Env, me_expect: &str) {
    let dir = env.ws().join("requests/flow");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("folder.toml"), "order = [\"b-login\", \"a-me\"]\n").unwrap();
    std::fs::write(
        dir.join("b-login.toml"),
        r#"name = "Log in"
method = "POST"
url = "{{base_url}}/login"

[expect]
status = 201
json = { "$.token" = { type = "string" } }

[capture]
token = "$.token"
user_id = "$.id"
"#,
    )
    .unwrap();
    std::fs::write(
        dir.join("a-me.toml"),
        format!(
            r#"name = "Me"
method = "GET"
url = "{{{{base_url}}}}/users/{{{{user_id}}}}"

[[headers]]
name = "Authorization"
value = "Bearer {{{{token}}}}"

[expect]
{me_expect}
"#
        ),
    )
    .unwrap();
    env.mock(
        Mock::given(method("POST"))
            .and(path("/login"))
            .respond_with(ResponseTemplate::new(201).set_body_raw(
                format!("{{\"token\":\"{JWT}\",\"id\":5}}"),
                "application/json",
            )),
    );
    env.mock(
        Mock::given(method("GET"))
            .and(path("/users/5"))
            .and(header("authorization", format!("Bearer {JWT}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("{{\"name\":\"ada\",\"echo\":\"{JWT}\"}}"),
                "application/json",
            )),
    );
}

#[test]
fn run_checks_and_carries_captures_in_folder_order() {
    let env = Env::new();
    flow(&env, "status = 200\njson = { \"$.name\" = \"ada\" }");
    let out = env.run(&["flow"]).assert().success();
    let text = stdout(&out);
    let login = text.find("✓ 201 POST flow/b-login").expect(&text);
    let me = text.find("✓ 200 GET  flow/a-me").expect(&text);
    assert!(login < me, "{text}");
    assert!(
        text.contains("2 assertions · captured token, user_id"),
        "{text}"
    );
    assert!(
        text.contains("2 requests: 2 passed, 6 checks passed"),
        "{text}"
    );
    assert!(!text.contains(JWT), "{text}");

    let out = env.run(&["flow", "--output", "json"]).assert().success();
    let doc = json(&out);
    assert!(!doc.to_string().contains(JWT), "{doc:#}");
    assert_eq!(doc["results"][0]["assertions"]["passed"], 4);
    assert_eq!(
        doc["results"][0]["captures"],
        serde_json::json!([{ "name": "token", "secret": true }, { "name": "user_id", "value": "5" }])
    );
    assert_eq!(
        doc["results"][1]["assertions"]["results"][1],
        serde_json::json!({ "check": "json", "target": "$.name", "expected": "\"ada\"", "ok": true })
    );
    assert_eq!(
        doc["summary"]["assertions"],
        serde_json::json!({ "passed": 6, "failed": 0 })
    );

    // Run alone, the second request has no user_id: a missing variable
    // (`token` comes from the environment's secret, which the captured
    // value overrode above).
    let out = env.run(&["flow/a-me"]).assert().code(2);
    assert!(stdout(&out).contains("missing variables: user_id"));
}

#[test]
fn a_failed_check_fails_the_run_and_lands_in_the_junit_report() {
    let env = Env::new();
    flow(&env, "json = { \"$.name\" = \"bob\", \"$.echo\" = \"x\" }");
    let report = env.dir.path().join("report.xml");
    let out = env
        .run(&["flow", "--report", &format!("junit={}", report.display())])
        .assert()
        .code(1);
    let text = stdout(&out);
    assert!(text.contains("✗ 200 GET  flow/a-me"), "{text}");
    assert!(
        text.contains("✗ $.name: expected \"bob\", got \"ada\""),
        "{text}"
    );
    assert!(
        text.contains("✗ $.echo: expected \"x\", got \"••••\""),
        "{text}"
    );
    assert!(
        text.contains("1 passed, 1 failed, 2 of 6 checks failed"),
        "{text}"
    );
    assert!(!text.contains(JWT));

    let xml = std::fs::read_to_string(&report).unwrap();
    assert!(
        xml.contains("<testsuite name=\"Basic API\" tests=\"2\" failures=\"1\" errors=\"0\""),
        "{xml}"
    );
    assert!(
        xml.contains("<testcase classname=\"flow\" name=\"POST flow/b-login\""),
        "{xml}"
    );
    assert!(
        xml.contains("<failure message=\"$.name: expected &quot;bob&quot;, got &quot;ada&quot;\" type=\"assertion\">"),
        "{xml}"
    );
    assert!(!xml.contains(JWT), "{xml}");

    env.dispatch(&["run", "health", "--report", "xml=x"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("expected junit=PATH"));
}

#[test]
fn an_expected_status_replaces_fail_on_status() {
    let env = Env::new();
    env.mock(
        Mock::given(path("/health")).respond_with(ResponseTemplate::new(404).set_body_string("no")),
    );
    let file = env.ws().join("requests/health.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        format!("{text}\n[expect]\nstatus = \"4xx\"\nbody_contains = \"no\"\n"),
    )
    .unwrap();
    let out = env.run(&["health"]).assert().success();
    assert!(
        stdout(&out).contains("✓ 404 GET health"),
        "{}",
        stdout(&out)
    );
    std::fs::write(&file, format!("{text}\n[expect]\nbody_contains = \"no\"\n")).unwrap();
    let out = env.run(&["health"]).assert().code(1);
    assert!(
        stdout(&out).contains("✗ status 404 is at or above --fail-on-status 400"),
        "{}",
        stdout(&out)
    );
}
