//! `dispatch prompt|eval|mcp inspect` end to end, embedded (`--no-daemon`),
//! against wiremock replaying Messages API streams. HOME is a temp dir
//! (agent.toml points at wiremock), secrets come from the environment only,
//! and PATH is empty (no real `ant`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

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

fn sse_text(model: &str, text: &str) -> ResponseTemplate {
    let events = [
        json!({"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 30, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ];
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

/// Answers with the model's name and the user's text, so tests can tell
/// runs apart.
struct Echo;

impl Respond for Echo {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let model = body["model"].as_str().unwrap();
        let user = body["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        sse_text(model, &format!("[{model}] {user}"))
    }
}

struct Sandbox {
    dir: TempDir,
    server: MockServer,
    runtime: tokio::runtime::Runtime,
}

const TRIAGE: &str = r#"name = "Triage"
model = "claude-haiku-5-5"
system = "Classify tickets."

[[messages]]
role = "user"
content = "Ticket: {{ticket}}"
"#;

const EVAL_PASSING: &str = r#"prompt = "triage"

[[cases]]
name = "refund"
vars = { ticket = "refund please" }

[[cases.assert]]
type = "contains"
value = "refund"
"#;

const EVAL_FAILING: &str = r#"prompt = "triage"

[[cases]]
name = "refund"
vars = { ticket = "refund please" }

[[cases.assert]]
type = "contains"
value = "refund"

[[cases]]
name = "bug"
vars = { ticket = "it crashes" }

[[cases.assert]]
type = "regex"
pattern = "^bug"
"#;

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/messages"))
                .respond_with(Echo)
                .mount(&server)
                .await;
            server
        });
        let sb = Self {
            dir,
            server,
            runtime,
        };
        let toml = format!("[anthropic]\nbase_url = \"{}\"\n", sb.server.uri());
        for config in [
            sb.home().join("Library/Application Support"),
            sb.home().join(".config"),
        ] {
            std::fs::create_dir_all(config.join("dispatcher")).unwrap();
            std::fs::write(config.join("dispatcher/agent.toml"), &toml).unwrap();
        }
        copy_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
            &sb.ws(),
        );
        sb.write("prompts/triage.toml", TRIAGE);
        sb.write("evals/passing.toml", EVAL_PASSING);
        sb.write("evals/failing.toml", EVAL_FAILING);
        sb
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.ws().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn requests(&self) -> usize {
        self.runtime
            .block_on(self.server.received_requests())
            .unwrap()
            .len()
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut std = std::process::Command::cargo_bin("dispatch").unwrap();
        std.current_dir(self.ws())
            .env("HOME", self.home())
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("DISPATCHER_SECRET_ANTHROPIC")
            .env_remove("RUST_LOG")
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("ANTHROPIC_API_KEY", "test-key-not-a-secret")
            .arg("--no-daemon")
            .arg("--socket")
            .arg(self.dir.path().join("unused.sock"))
            .args(args);
        let mut cmd = Command::from_std(std);
        cmd.timeout(Duration::from_secs(60)).write_stdin("");
        cmd
    }
}

fn stdout(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn prompt_list_and_run_stream_the_answer() {
    let sb = Sandbox::new();
    let out = sb.dispatch(&["prompt", "list"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("triage  Triage  (claude-haiku-5-5)"));

    let out = sb
        .dispatch(&["prompt", "run", "triage", "--var", "ticket=refund please"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stdout(&out), "[claude-haiku-5-5] Ticket: refund please\n");
    let err = stderr(&out);
    assert!(err.contains("end_turn · claude-haiku-5-5"), "{err}");
    assert!(err.contains("30 in / 7 out tokens"), "{err}");
    assert!(err.contains("· run cli-"), "{err}");

    // --model overrides; --json prints the record.
    let out = sb
        .dispatch(&[
            "prompt",
            "run",
            "triage",
            "--var",
            "ticket=x",
            "--model",
            "claude-sonnet-5-5",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let record: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(record["model"], "claude-sonnet-5-5");
    assert_eq!(record["text"], "[claude-sonnet-5-5] Ticket: x");
    assert_eq!(record["turns"][0]["request"]["model"], "claude-sonnet-5-5");
}

#[test]
fn prompt_run_usage_errors_exit_2() {
    let sb = Sandbox::new();
    let out = sb.dispatch(&["prompt", "run", "triage"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(err.contains("missing variables: ticket"), "{err}");
    assert!(err.contains("--var ticket="), "{err}");

    let out = sb.dispatch(&["prompt", "run", "nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(sb.requests(), 0);
}

#[test]
fn prompt_compare_runs_each_model() {
    let sb = Sandbox::new();
    let out = sb
        .dispatch(&[
            "prompt",
            "compare",
            "triage",
            "--var",
            "ticket=hi",
            "--model",
            "claude-haiku-5-5",
            "--model",
            "claude-opus-5-5",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    let runs = result["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0]["text"], "[claude-haiku-5-5] Ticket: hi");
    assert_eq!(runs[1]["text"], "[claude-opus-5-5] Ticket: hi");

    let out = sb
        .dispatch(&[
            "prompt",
            "compare",
            "triage",
            "--var",
            "ticket=hi",
            "--model",
            "claude-haiku-5-5",
            "--model",
            "claude-opus-5-5",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let text = stdout(&out);
    assert!(text.contains("── ✓ claude-haiku-5-5 ──"), "{text}");
    assert!(text.contains("model"), "{text}");
}

#[test]
fn eval_run_exit_codes_follow_the_result() {
    let sb = Sandbox::new();
    let out = sb.dispatch(&["eval", "list"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("failing"));

    let out = sb.dispatch(&["eval", "run", "passing"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("✓ refund"), "{text}");
    assert!(text.contains("1 passed, 0 failed, 0 errored"), "{text}");
    assert!(text.contains("PASS"), "{text}");

    let out = sb.dispatch(&["eval", "run", "failing"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("✗ bug"), "{text}");
    assert!(text.contains("regex: no match for /^bug/"), "{text}");
    assert!(text.contains("FAIL"), "{text}");

    let out = sb
        .dispatch(&["eval", "run", "failing", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["summary"]["passed"], 1);
    assert_eq!(result["summary"]["failed"], 1);
    assert_eq!(result["summary"]["ok"], false);

    let out = sb.dispatch(&["eval", "run", "missing"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// `dispatch mcp inspect` without a daemon connects in-process to a stdio
/// server: here `dispatch mcp --no-daemon` itself.
#[test]
fn mcp_inspect_lists_tools_and_calls_one() {
    let sb = Sandbox::new();
    let exe = std::process::Command::cargo_bin("dispatch")
        .unwrap()
        .get_program()
        .to_owned();
    std::fs::write(
        sb.dir.path().join("mcp.toml"),
        format!(
            "[servers.self]\ncommand = {:?}\nargs = [\"--no-daemon\", \"mcp\"]\n",
            exe.to_string_lossy()
        ),
    )
    .unwrap();
    let out = sb.dispatch(&["mcp", "inspect", "self"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.starts_with("self  ready  stdio  dispatcher"), "{text}");
    assert!(
        text.contains("workspace.list  → mcp.self.workspace_list (external)"),
        "{text}"
    );
    assert!(text.contains("Resources (0)"), "{text}");

    let out = sb
        .dispatch(&[
            "mcp",
            "inspect",
            "self",
            "--call",
            "workspace.list",
            "--args",
            "{}",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let exchange: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(exchange["request"]["method"], "tools/call");
    assert_eq!(exchange["request"]["params"]["name"], "workspace.list");
    assert_eq!(exchange["is_error"], false);
    assert!(exchange["response"]["structuredContent"]["workspaces"].is_array());

    let out = sb.dispatch(&["mcp", "inspect", "nope"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = sb
        .dispatch(&["mcp", "inspect", "self", "--call", "x", "--args", "[1]"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
