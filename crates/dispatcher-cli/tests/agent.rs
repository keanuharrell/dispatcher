//! `dispatch agent` and `dispatch approvals` end to end. The model is a
//! wiremock server replaying Anthropic SSE. Every command runs with `HOME`
//! in a temp dir (so agent.toml, sessions and the audit log stay there),
//! `DISPATCHER_SECRETS=env|memory` (never the keychain) and an empty `PATH`
//! (never a real `ant`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const KEY: &str = "test-key-not-a-secret";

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

fn sse(events: &[Value]) -> ResponseTemplate {
    let body: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect();
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn text_answer(text: &str) -> ResponseTemplate {
    sse(&[
        json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 5}}),
        json!({"type": "message_stop"}),
    ])
}

/// Calls `request_create`, then answers.
struct CreateThenAnswer(Mutex<usize>);

impl Respond for CreateThenAnswer {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let mut n = self.0.lock().unwrap();
        *n += 1;
        if *n > 1 {
            return text_answer("Created it.");
        }
        sse(&[
            json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "toolu_c", "name": "request_create", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"name\": \"Agent Made\"}"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ])
    }
}

/// A temp HOME with agent.toml pointing at a wiremock server, a temp copy
/// of the fixture workspace and a private daemon socket (stopped on drop).
struct Sandbox {
    dir: TempDir,
    server: MockServer,
    runtime: tokio::runtime::Runtime,
}

impl Sandbox {
    fn new(responder: impl Respond + 'static) -> Self {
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
                .respond_with(responder)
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
        // dirs::config_dir(): macOS and Linux spellings.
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
        std::fs::create_dir_all(sb.dir.path().join("cwd")).unwrap();
        sb
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("d.sock")
    }

    fn requests(&self) -> Vec<Value> {
        self.runtime
            .block_on(self.server.received_requests())
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    fn env(&self, cmd: &mut std::process::Command) {
        cmd.current_dir(self.dir.path().join("cwd"))
            .env("HOME", self.home())
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("DISPATCHER_SECRET_ANTHROPIC")
            .env_remove("DISPATCHER_SECRET_OPENAI")
            .env_remove("OPENAI_API_KEY")
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("ANTHROPIC_API_KEY", KEY)
            .arg("--socket")
            .arg(self.socket());
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut std = std::process::Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            std.env_remove(var);
        }
        self.env(&mut std);
        std.args(args);
        let mut cmd = Command::from_std(std);
        cmd.timeout(Duration::from_secs(60)).write_stdin("");
        cmd
    }

    fn lock_pid(&self) -> Option<u32> {
        std::fs::read_to_string(self.dir.path().join("daemon.lock"))
            .ok()?
            .trim()
            .parse()
            .ok()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.dispatch(&["daemon", "stop"]).output();
        if let Some(pid) = self.lock_pid() {
            let _ = std::process::Command::new("/bin/kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn one_shot_streams_text_and_exits_0() {
    let sb = Sandbox::new(text_answer("Hello from the agent."));
    let out = sb
        .dispatch(&["--no-daemon", "agent", "list workspaces"])
        .output()
        .unwrap();
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout, "Hello from the agent.\n");
    assert!(
        stderr.contains("end_turn · 0 tool calls · 10 in / 5 out tokens"),
        "{stderr}"
    );
    assert!(
        stderr.contains("continue with `dispatch agent --session "),
        "{stderr}"
    );
    assert!(!stderr.contains(KEY));

    // The model got the prompt and the key.
    let requests = sb.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["messages"][0]["content"][0]["text"],
        "list workspaces"
    );

    // The session is listed and its transcript shows the turn.
    let out = sb
        .dispatch(&["--no-daemon", "agent", "sessions", "--json"])
        .assert()
        .success();
    let listed: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let id = listed["sessions"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(listed["sessions"][0]["title"], "list workspaces");
    let out = sb
        .dispatch(&["--no-daemon", "agent", "show", &id])
        .assert()
        .success();
    let shown = text(&out.get_output().stdout);
    assert!(shown.contains("> list workspaces"), "{shown}");
    assert!(shown.contains("Hello from the agent."), "{shown}");
}

#[test]
fn json_prints_only_the_run_output() {
    let sb = Sandbox::new(text_answer("Two workspaces."));
    let out = sb
        .dispatch(&["--no-daemon", "agent", "--json", "--session", "s-json", "-"])
        .write_stdin("how many workspaces?")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON document");
    assert_eq!(doc["session"], "s-json");
    assert_eq!(doc["final_text"], "Two workspaces.");
    assert_eq!(doc["stop_reason"], "end_turn");
    assert_eq!(doc["tool_calls"], 0);
    assert_eq!(doc["usage"]["input_tokens"], 10);
    assert_eq!(doc["usage"]["output_tokens"], 5);
    assert_eq!(
        sb.requests()[0]["messages"][0]["content"][0]["text"],
        "how many workspaces?"
    );
}

#[test]
fn no_credentials_exits_2_with_setup_steps() {
    let sb = Sandbox::new(text_answer("unused"));
    let out = sb
        .dispatch(&["--no-daemon", "agent", "hello"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(out.stdout.is_empty());
    let steps = stderr.find("Set up Anthropic credentials").expect(&stderr);
    let ant = stderr[steps..].find("ant auth login").unwrap();
    let env = stderr[steps..].find("ANTHROPIC_API_KEY").unwrap();
    let login = stderr[steps..].find("dispatch agent login").unwrap();
    assert!(ant < env && env < login, "{stderr}");
    assert!(sb.requests().is_empty());
}

#[test]
fn status_names_the_source_without_the_value() {
    let sb = Sandbox::new(text_answer("unused"));
    let out = sb
        .dispatch(&["--no-daemon", "agent", "status"])
        .assert()
        .success();
    let stdout = text(&out.get_output().stdout);
    assert!(
        stdout.contains(
            "anthropic  model claude-opus-5-5; credential: environment (ANTHROPIC_API_KEY)"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains(KEY));

    let out = sb
        .dispatch(&["--no-daemon", "agent", "status"])
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stdout).contains("credential: none"));
}

#[test]
fn login_reads_a_piped_key_and_never_echoes_it() {
    let sb = Sandbox::new(text_answer("unused"));
    for args in [
        &["--no-daemon", "agent", "login"][..],
        &[
            "--no-daemon",
            "agent",
            "login",
            "--stdin",
            "--provider",
            "openai",
        ][..],
        &["--no-daemon", "agent", "logout"][..],
    ] {
        let out = sb
            .dispatch(args)
            .env("DISPATCHER_SECRETS", "memory")
            .write_stdin("sk-piped-0123456789\n")
            .output()
            .unwrap();
        let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
        assert_eq!(out.status.code(), Some(0), "{args:?}: {stderr}");
        assert!(!stdout.contains("sk-piped") && !stderr.contains("sk-piped"));
        assert!(
            stderr.contains("service dispatcher:providers, account api-key/"),
            "{stderr}"
        );
    }

    // The env-only store can't be written: a clear error, still no echo.
    let out = sb
        .dispatch(&["--no-daemon", "agent", "login"])
        .write_stdin("sk-piped-0123456789\n")
        .output()
        .unwrap();
    let stderr = text(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("read-only"), "{stderr}");
    assert!(!stderr.contains("sk-piped"));

    // An empty key is a usage error.
    sb.dispatch(&["--no-daemon", "agent", "login"])
        .env("DISPATCHER_SECRETS", "memory")
        .write_stdin("\n")
        .assert()
        .code(2);
}

#[test]
fn approvals_without_a_daemon_exits_3() {
    let sb = Sandbox::new(text_answer("unused"));
    for args in [&["approvals"][..], &["approvals", "allow", "x"][..]] {
        let out = sb.dispatch(args).assert().code(3);
        assert!(text(&out.get_output().stdout).starts_with("not running"));
    }
    assert!(!sb.socket().exists(), "approvals must not start a daemon");
}

/// Polls `approvals list --json` until something is pending.
fn wait_for_approval(sb: &Sandbox, agent: &mut Child) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = agent.try_wait().unwrap() {
            let mut stderr = String::new();
            agent
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("the agent exited ({status}) before asking: {stderr}");
        }
        let out = sb
            .dispatch(&["approvals", "list", "--json"])
            .output()
            .unwrap();
        if out.status.success() {
            let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
            if let Some(first) = doc["approvals"].as_array().and_then(|a| a.first()) {
                return first.clone();
            }
        }
        assert!(Instant::now() < deadline, "no approval appeared");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn daemon_agent_waits_for_dispatch_approvals_allow() {
    let sb = Sandbox::new(CreateThenAnswer(Mutex::new(0)));
    let mut cmd = std::process::Command::cargo_bin("dispatch").unwrap();
    // Run as the user, whatever harness runs the tests.
    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        cmd.env_remove(var);
    }
    sb.env(&mut cmd);
    let ws = sb.ws();
    cmd.args(["agent", "--workspace"])
        .arg(&ws)
        .arg("Create a request called Agent Made")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut agent = cmd.spawn().unwrap();

    let approval = wait_for_approval(&sb, &mut agent);
    assert_eq!(approval["action"], "request.create");
    assert_eq!(approval["caller"]["kind"], "agent");
    assert_eq!(approval["input"]["name"], "Agent Made");
    let id = approval["approval_id"].as_str().unwrap();

    // The human list shows it too.
    let out = sb.dispatch(&["approvals"]).assert().success();
    let listed = text(&out.get_output().stdout);
    assert!(
        listed.contains(id) && listed.contains("request.create"),
        "{listed}"
    );

    let out = sb.dispatch(&["approvals", "allow", id]).assert().success();
    assert!(
        text(&out.get_output().stdout)
            .starts_with(&format!("allowed {id} (request.create by agent:"))
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = agent.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the agent never finished");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    agent
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    agent
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stdout, "Created it.\n");
    assert!(stderr.contains("started the daemon"), "{stderr}");
    assert!(
        stderr.contains("→ request.create {\"name\":\"Agent Made\"}"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("dispatch approvals allow {id}")),
        "{stderr}"
    );
    assert!(stderr.contains("✓ "), "{stderr}");
    assert!(stderr.contains("end_turn · 1 tool call"), "{stderr}");
    assert!(ws.join("requests/agent-made.toml").exists());

    // Nothing is pending any more.
    let out = sb.dispatch(&["approvals"]).assert().success();
    assert_eq!(
        text(&out.get_output().stdout).trim(),
        "no pending approvals"
    );
}

#[test]
fn ctrl_c_cancels_the_job_and_exits_130() {
    let sb = Sandbox::new(CreateThenAnswer(Mutex::new(0)));
    let mut cmd = std::process::Command::cargo_bin("dispatch").unwrap();
    // Run as the user, whatever harness runs the tests.
    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        cmd.env_remove(var);
    }
    sb.env(&mut cmd);
    cmd.args(["agent", "--session", "s-cancel", "--workspace"])
        .arg(sb.ws())
        .arg("Create a request called Agent Made")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut agent = cmd.spawn().unwrap();
    wait_for_approval(&sb, &mut agent);

    let killed = std::process::Command::new("/bin/kill")
        .args(["-INT", &agent.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = agent.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "Ctrl-C didn't stop the agent");
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    agent
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("\ncancelled\n"), "{stderr}");

    // The job was cancelled in the daemon, so its approval went away.
    let out = sb.dispatch(&["approvals"]).assert().success();
    assert_eq!(
        text(&out.get_output().stdout).trim(),
        "no pending approvals"
    );
    let out = sb.dispatch(&["jobs", "list", "--json"]).assert().success();
    let jobs: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let job = jobs
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["action"] == "agent.run")
        .unwrap();
    assert_eq!(job["state"], "cancelled", "{job}");
    assert!(!sb.ws().join("requests/agent-made.toml").exists());
}
