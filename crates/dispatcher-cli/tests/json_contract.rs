//! The JSON shapes and exit codes coding agents rely on (ARCHITECTURE.md
//! §8, "Agent-first surface"). Each test pins the exact key set of a
//! command's `--json` output, so adding, renaming or dropping a field is a
//! deliberate change here, and checks that errors keep stdout parseable and
//! put the hint on stderr.
//!
//! Embedded (`--no-daemon`), temp HOME, empty PATH, against wiremock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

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
    server: MockServer,
    _runtime: tokio::runtime::Runtime,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic");
        copy_dir(&fixture, &dir.path().join("ws"));
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(path("/health"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_raw(r#"{"ok":true}"#, "application/json"),
                )
                .mount(&server)
                .await;
            Mock::given(path("/missing"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
            server
        });
        Self {
            dir,
            server,
            _runtime: runtime,
        }
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn url(&self, route: &str) -> String {
        format!("{}{route}", self.server.uri())
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        cmd.current_dir(self.ws())
            .env_clear()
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
}

fn json(out: &assert_cmd::assert::Assert) -> Value {
    let stdout = &out.get_output().stdout;
    serde_json::from_slice(stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}):\n{}",
            String::from_utf8_lossy(stdout)
        )
    })
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

/// Asserts that `value` is an object with exactly `keys`.
#[track_caller]
fn assert_keys(value: &Value, keys: &[&str]) {
    let object = value
        .as_object()
        .unwrap_or_else(|| panic!("not an object: {value}"));
    let mut have: Vec<&str> = object.keys().map(String::as_str).collect();
    have.sort_unstable();
    let mut want = keys.to_vec();
    want.sort_unstable();
    assert_eq!(have, want, "keys of {value:#}");
}

#[test]
fn one_off_json() {
    let env = Env::new();
    let out = env
        .dispatch(&["get", &env.url("/health"), "--json"])
        .assert()
        .code(0);
    let doc = json(&out);
    assert_keys(
        &doc,
        &[
            "ok",
            "status",
            "reason",
            "method",
            "url",
            "http_version",
            "headers",
            "body",
            "json",
            "body_encoding",
            "body_size",
            "body_truncated",
            "duration_ms",
            "timing",
            "redirects",
            "response_id",
            "exit_code",
        ],
    );
    assert_keys(&doc["headers"][0], &["name", "value"]);
    assert_eq!(doc["exit_code"], 0);

    // >= 400: same shape, exit 1.
    let out = env
        .dispatch(&["get", &env.url("/missing"), "--json"])
        .assert()
        .code(1);
    let doc = json(&out);
    assert_eq!(
        (doc["ok"].clone(), doc["exit_code"].clone()),
        (false.into(), 1.into())
    );
    assert!(doc.get("status").is_some());

    // Connection refused: { ok, error, hint, exit_code }, exit 1.
    let out = env
        .dispatch(&["get", "http://127.0.0.1:9/x", "--json"])
        .assert()
        .code(1);
    let doc = json(&out);
    assert_keys(&doc, &["ok", "error", "hint", "exit_code"]);
    assert_keys(&doc["error"], &["code", "message", "details"]);
    // The hint is on stderr too, for agents that read only that.
    assert!(stderr(&out).contains("hint: "), "{}", stderr(&out));

    // Usage errors (missing variable): exit 2, still one JSON object.
    let out = env
        .dispatch(&["get", "{{nope}}/x", "--json"])
        .assert()
        .code(2);
    let doc = json(&out);
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["exit_code"], 2);
}

#[test]
fn run_json() {
    let env = Env::new();
    let base = format!("base_url={}", env.server.uri());
    for flag in [&["--output", "json"][..], &["--json"][..]] {
        let mut args = vec!["run", "health", "--var", &base];
        args.extend_from_slice(flag);
        let out = env.dispatch(&args).assert().code(0);
        let doc = json(&out);
        assert_keys(&doc, &["results", "summary"]);
        assert_keys(
            &doc["results"][0],
            &[
                "id",
                "method",
                "ok",
                "status",
                "url",
                "http_version",
                "duration_ms",
                "timing",
                "body_size",
                "redirects",
                "response_id",
            ],
        );
        assert_keys(
            &doc["summary"],
            &[
                "total",
                "passed",
                "failed",
                "errors",
                "duration_ms",
                "exit_code",
                "assertions",
                "fail_on_status",
                "backend",
                "env",
                "workspace",
            ],
        );
    }
    // An unknown id is a usage error, with a suggestion on stderr.
    let out = env.dispatch(&["run", "helth", "--json"]).assert().code(2);
    assert!(stderr(&out).contains("health"), "{}", stderr(&out));
}

#[test]
fn ls_actions_export_and_import_json() {
    let env = Env::new();
    let doc = json(&env.dispatch(&["ls", "--json"]).assert().code(0));
    assert_keys(&doc, &["workspace", "requests"]);
    assert_keys(&doc["requests"][0], &["id", "method", "name"]);

    let doc = json(
        &env.dispatch(&["actions", "list", "--json"])
            .assert()
            .code(0),
    );
    let first = doc.as_array().map_or(&doc, |a| &a[0]);
    assert!(first.get("id").is_some(), "{first}");

    let doc = json(
        &env.dispatch(&["export", "curl", "health", "--json"])
            .assert()
            .code(0),
    );
    assert!(doc.get("command").is_some(), "{doc}");

    let doc = json(
        &env.dispatch(&[
            "import",
            "curl",
            "--dry-run",
            "--json",
            "curl https://api.example.com/users",
        ])
        .assert()
        .code(0),
    );
    assert!(doc.is_object(), "{doc}");
    // Options after the quoted command would be swallowed by it: a usage
    // error that shows the right order.
    let out = env
        .dispatch(&[
            "import",
            "curl",
            "curl https://api.example.com/users",
            "--dry-run",
            "--json",
        ])
        .assert()
        .code(2);
    assert!(
        stderr(&out).contains("put options first"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn approvals_without_a_daemon_exit_3() {
    let env = Env::new();
    env.dispatch(&["approvals", "list", "--json"])
        .assert()
        .code(3);
}
