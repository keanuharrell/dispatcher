//! Agent-driven CLI calls (ARCHITECTURE.md §8b): `dispatch` run with a
//! harness's environment variables set (`CLAUDECODE=1`, ...) goes through
//! the approval policy like an MCP client. Against a real daemon on a temp
//! socket, a temp HOME and policy file, a temp copy of
//! `tests/fixtures/basic`, and wiremock on loopback; never the keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOKEN: &str = "agent-test-token-0123456789";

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

/// A workspace, a policy file and a private daemon socket; the daemon is
/// stopped on drop.
struct Sandbox {
    dir: TempDir,
    runtime: tokio::runtime::Runtime,
    server: MockServer,
}

impl Sandbox {
    /// `policy` is the user's policy.toml.
    fn new(policy: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
            &dir.path().join("ws"),
        );
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::write(dir.path().join("policy.toml"), policy).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/users"))
                .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_string("[\"ada\"]"))
                .mount(&server),
        );
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/slow"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
                .mount(&server),
        );
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/health"))
                .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
                .mount(&server),
        );
        let sb = Self {
            dir,
            runtime,
            server,
        };
        let dev = sb.ws().join("environments/dev.toml");
        let text = std::fs::read_to_string(&dev).unwrap();
        std::fs::write(
            &dev,
            text.replace("http://localhost:8080", &sb.server.uri()),
        )
        .unwrap();
        sb
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("d.sock")
    }

    /// `dispatch <args>` as the user.
    fn user(&self, args: &[&str]) -> Command {
        let mut cmd = Command::from_std(self.std(args));
        cmd.timeout(Duration::from_secs(60));
        cmd
    }

    fn std(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("dispatch"));
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("DISPATCHER_SECRET_") {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(self.ws())
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home/.config"))
            .env("XDG_STATE_HOME", self.dir.path().join("home/.state"))
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("DISPATCHER_POLICY", self.dir.path().join("policy.toml"))
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .env("DISPATCHER_SECRET_TOKEN", TOKEN)
            .arg("--socket")
            .arg(self.socket())
            .args(args);
        cmd
    }

    /// `dispatch <args>` as Claude Code's shell tool runs it.
    fn agent(&self, args: &[&str]) -> Command {
        let mut cmd = self.user(args);
        cmd.env("CLAUDECODE", "1");
        cmd
    }

    fn start_daemon(&self) {
        self.user(&["daemon", "start"]).assert().success();
        // The user has opened this workspace before, so an agent may.
        self.user(&["ls"]).assert().success();
    }

    fn requests_to(&self, p: &str) -> usize {
        self.runtime
            .block_on(self.server.received_requests())
            .unwrap_or_default()
            .iter()
            .filter(|r| r.url.path() == p)
            .count()
    }

    /// Every file under the sandbox containing `needle`.
    fn files_containing(&self, needle: &str) -> Vec<PathBuf> {
        fn walk(dir: &Path, needle: &str, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, needle, out);
                } else if std::fs::read(&path)
                    .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(needle))
                {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(self.dir.path(), needle, &mut out);
        out
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.user(&["daemon", "stop"]).output();
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

/// Asks for every send to loopback by agents run through the CLI, and
/// gives up on an unanswered approval after a second.
const ASK_LOOPBACK: &str = r#"
[approvals]
no_responder_timeout = 1

[[rule]]
id = "agents-ask"
decision = "ask"
caller = "agent-cli:claude-code"
action = "request.send"
host = "loopback"
"#;

#[test]
fn allowed_sends_run_and_secrets_stay_out_of_the_output() {
    let sb = Sandbox::new("");
    sb.start_daemon();

    // Loopback is allowed by the built-in rules: no prompt, no wait.
    let out = sb
        .agent(&["run", "users/list-users", "-v"])
        .assert()
        .success();
    let (text, err) = (stdout(&out), stderr(&out));
    assert!(text.contains("200 GET"), "{text}");
    assert!(!err.contains("waiting"), "{err}");
    assert!(
        !text.contains(TOKEN) && !err.contains(TOKEN),
        "{text}\n{err}"
    );
    assert_eq!(sb.requests_to("/users"), 1);

    let out = sb
        .agent(&["get", &format!("{}/health", sb.server.uri())])
        .assert()
        .success();
    assert!(stdout(&out).contains("ok"), "{}", stdout(&out));

    // The daemon saw the agent, not the user: its calls are audited as
    // Claude Code via the CLI. The token is in no file.
    assert!(
        !sb.files_containing("\"agent_cli\"").is_empty(),
        "no audit record for the agent"
    );
    assert_eq!(sb.files_containing(TOKEN), Vec::<PathBuf>::new());
}

#[test]
fn asked_sends_fail_fast_with_exit_3_when_nobody_can_answer() {
    let sb = Sandbox::new(ASK_LOOPBACK);
    sb.start_daemon();

    let started = Instant::now();
    let out = sb.agent(&["run", "users/list-users"]).assert().code(3);
    // `run` reports a request's failure with its result, on stdout.
    let err = format!("{}{}", stderr(&out), stdout(&out));
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(
        err.contains(
            "waiting for the user's approval in Dispatcher or `dispatch approvals watch` \
             (asked by user:agents-ask"
        ),
        "{err}"
    );
    assert!(
        err.contains("Claude Code (via the CLI) wants to send a request to 127.0.0.1"),
        "{err}"
    );
    assert!(
        err.contains("Ask the user to open the Dispatcher app"),
        "{err}"
    );
    assert!(!err.contains(TOKEN), "{err}");
    assert_eq!(sb.requests_to("/users"), 0);

    // The same call by the user isn't asked.
    sb.user(&["run", "users/list-users"]).assert().success();
    assert_eq!(sb.requests_to("/users"), 1);

    // Another harness isn't matched by the rule.
    sb.user(&["run", "users/list-users"])
        .env("CODEX_SANDBOX", "seatbelt")
        .assert()
        .success();
}

#[test]
fn embedded_calls_that_need_approval_fail_fast_with_exit_3() {
    let sb = Sandbox::new(ASK_LOOPBACK);
    // The user opens the workspace once (embedded hosts share the file).
    sb.user(&["--no-daemon", "ls"]).assert().success();
    let out = sb
        .agent(&["--no-daemon", "run", "users/list-users"])
        .assert()
        .code(3);
    let err = format!("{}{}", stderr(&out), stdout(&out));
    assert!(err.contains("no Dispatcher daemon is running"), "{err}");
    assert!(err.contains("dispatch daemon start"), "{err}");
    assert_eq!(sb.requests_to("/users"), 0);
}

#[test]
fn the_user_approves_a_waiting_agent_call() {
    let sb = Sandbox::new(
        &ASK_LOOPBACK.replace("no_responder_timeout = 1", "no_responder_timeout = \"50s\""),
    );
    sb.start_daemon();

    let mut agent = sb.std(&["run", "users/list-users"]);
    let agent = agent
        .env("CLAUDECODE", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // The approval shows up for the user, saying who asks and what for.
    let deadline = Instant::now() + Duration::from_secs(30);
    let pending = loop {
        let out = sb.user(&["approvals", "list", "--json"]).output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        let list = doc
            .get("approvals")
            .cloned()
            .unwrap_or(doc)
            .as_array()
            .cloned()
            .unwrap_or_default();
        if let Some(first) = list.into_iter().next() {
            break first;
        }
        assert!(Instant::now() < deadline, "no pending approval");
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(
        pending["caller"],
        serde_json::json!({"kind": "agent_cli", "harness": "claude-code"})
    );
    let summary = pending["summary"].as_str().unwrap();
    assert!(
        summary.starts_with("Claude Code (via the CLI) wants to send a request to 127.0.0.1"),
        "{summary}"
    );
    assert!(!summary.contains(TOKEN), "{summary}");

    // The agent can't answer it itself.
    let id = pending["approval_id"].as_str().unwrap();
    let out = sb.agent(&["approvals", "allow", id]).assert().code(1);
    assert!(
        stderr(&out).contains("for the user only"),
        "{}",
        stderr(&out)
    );

    sb.user(&["approvals", "allow", id]).assert().success();
    let out = agent.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("waiting for the user's approval"), "{err}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("200 GET"));
    assert_eq!(sb.requests_to("/users"), 1);
}

#[test]
fn user_only_commands_are_refused_to_agents() {
    let sb = Sandbox::new("");
    let refused: &[(&[&str], &str)] = &[
        (&["secret", "set", "token"], "dispatch secret set NAME"),
        (&["secret", "rm", "token"], "dispatch secret rm NAME"),
        (&["approvals", "allow", "a1"], "dispatch approvals allow ID"),
        (&["approvals", "deny", "a1"], "dispatch approvals deny ID"),
        (&["approvals", "watch"], "dispatch approvals watch"),
        (
            &[
                "approvals",
                "rules",
                "add",
                "allow",
                "--host",
                "example.com",
            ],
            "dispatch approvals rules add",
        ),
        (
            &["approvals", "rules", "rm", "r1"],
            "dispatch approvals rules rm",
        ),
        (&["skill", "install", "--yes"], "dispatch skill install"),
        (
            &["mcp", "config", "--client", "claude-code", "--apply"],
            "dispatch mcp config --apply",
        ),
        (
            &["browser", "cookies", "allow", "example.com"],
            "dispatch browser cookies allow DOMAIN",
        ),
        (
            &["browser", "agents", "allow", "example.com"],
            "dispatch browser agents allow DOMAIN",
        ),
        (&["browser", "uninstall"], "dispatch browser uninstall"),
        (&["daemon", "stop"], "dispatch daemon stop"),
        (&["daemon", "restart"], "dispatch daemon restart"),
        (&["open", "."], "dispatch open DIR"),
    ];
    for (args, command) in refused {
        let out = sb
            .agent(args)
            .write_stdin(format!("{TOKEN}\n"))
            .assert()
            .code(1);
        let err = stderr(&out);
        assert!(err.contains("is for the user only"), "{args:?}: {err}");
        assert!(err.contains("Claude Code"), "{args:?}: {err}");
        assert!(
            err.contains(&format!("Ask the user to run `{command}")),
            "{err}"
        );
    }
    // Generic markers count too.
    let out = sb
        .user(&["secret", "set", "token"])
        .env("DISPATCHER_CALLER", "agent:grok")
        .assert()
        .code(1);
    assert!(stderr(&out).contains("Grok Build"), "{}", stderr(&out));
    // Nothing was written.
    assert!(
        !sb.dir.path().join("policy.toml").exists() || {
            std::fs::read_to_string(sb.dir.path().join("policy.toml"))
                .unwrap()
                .is_empty()
        }
    );
    assert_eq!(sb.files_containing(TOKEN), Vec::<PathBuf>::new());

    // Reading is fine (and goes through the policy like any call).
    sb.user(&["--no-daemon", "ls"]).assert().success();
    sb.agent(&["--no-daemon", "approvals", "rules", "list"])
        .assert()
        .success();
}

#[test]
fn agents_list_secrets_but_never_see_values() {
    let sb = Sandbox::new("");
    sb.start_daemon();
    let out = sb.agent(&["secret", "list"]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("token"), "{text}");
    assert!(text.contains("DISPATCHER_SECRET_TOKEN"), "{text}");
    assert!(!text.contains(TOKEN) && !stderr(&out).contains(TOKEN));
}

#[test]
fn agents_cancel_only_their_own_jobs_and_detached_asks_explain_themselves() {
    let sb = Sandbox::new(ASK_LOOPBACK);
    sb.start_daemon();
    let slow = format!(r#"{{"request": {{"url": "{}/slow"}}}}"#, sb.server.uri());

    // The user's job: the agent can't stop it.
    let out = sb
        .user(&["call", "request.send", "--input", &slow, "--detach"])
        .assert()
        .success();
    let job = stdout(&out).trim().to_owned();
    let out = sb.agent(&["jobs", "cancel", &job]).assert().code(1);
    assert!(
        stderr(&out).contains("only the user can cancel it"),
        "{}",
        stderr(&out)
    );
    sb.user(&["jobs", "cancel", &job]).assert().success();

    // The agent's own detached send needs an approval nobody answers: its
    // result says what to ask the user.
    let out = sb
        .agent(&["call", "request.send", "--input", &slow, "--detach"])
        .assert()
        .success();
    let job = stdout(&out).trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let out = sb.agent(&["jobs", "get", &job]).assert().success();
        let text = stdout(&out);
        if text.contains("\"failed\"") {
            assert!(text.contains("The user must approve it"), "{text}");
            break;
        }
        assert!(Instant::now() < deadline, "{text}");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(sb.requests_to("/slow"), 1);
}

#[test]
fn an_agent_run_carries_a_captured_secret_without_seeing_it_or_waiting() {
    let sb = Sandbox::new("");
    std::fs::write(
        sb.ws().join("requests/health.toml"),
        "name = \"Health\"\nmethod = \"GET\"\nurl = \"{{base_url}}/health\"\n\n\
         [expect]\nstatus = 200\n\n[capture]\nsession_token = \"body\"\n",
    )
    .unwrap();
    sb.start_daemon();
    let started = Instant::now();
    let out = sb
        .agent(&["run", "health", "--output", "json"])
        .assert()
        .success();
    // `capture.clear` at the end of the run never waits for an approval.
    assert!(started.elapsed() < Duration::from_secs(20));
    let (text, err) = (stdout(&out), stderr(&out));
    assert!(!err.contains("waiting"), "{err}");
    let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        doc["results"][0]["captures"],
        serde_json::json!([{ "name": "session_token", "secret": true }])
    );
}

#[test]
fn a_captured_base_url_cant_reroute_an_environment_vouched_send() {
    // Regression: the policy resolved the target without the run's
    // captures, while the send uses them above the environment's vars. An
    // agent could capture `base_url` from a response it controls and send
    // a dev-vouched request (with the environment's secrets) to any host.
    let sb = Sandbox::new(
        "[[rule]]\nid = \"no-127\"\ndecision = \"deny\"\naction = \"request.send\"\n\
         host = \"127.0.0.1\"\n",
    );
    let port = sb.server.address().port();
    sb.runtime.block_on(
        Mock::given(method("GET"))
            .and(path("/base"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "base": sb.server.uri() })),
            )
            .mount(&sb.server),
    );
    let dev = sb.ws().join("environments/dev.toml");
    let text = std::fs::read_to_string(&dev).unwrap();
    std::fs::write(
        &dev,
        text.replace(&sb.server.uri(), "https://api.dev.example.com"),
    )
    .unwrap();
    std::fs::write(
        sb.ws().join("requests/reroute.toml"),
        format!(
            "name = \"Reroute\"\nmethod = \"GET\"\nurl = \"http://localhost:{port}/base\"\n\n\
             [capture]\nbase_url = {{ from = \"$.base\", secret = false }}\n"
        ),
    )
    .unwrap();
    sb.start_daemon();
    let out = sb
        .agent(&["run", "reroute", "health", "--output", "json"])
        .assert()
        .failure();
    let text = format!("{}{}", stdout(&out), stderr(&out));
    assert_eq!(sb.requests_to("/base"), 1, "{text}");
    assert_eq!(sb.requests_to("/health"), 0, "{text}");
    assert!(text.contains("no-127"), "{text}");
}

#[test]
fn captured_tokens_work_for_the_user_and_for_agents_on_dev() {
    let sb = Sandbox::new("");
    sb.runtime.block_on(
        Mock::given(method("GET"))
            .and(path("/login"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "token": "captured-token-4711" })),
            )
            .mount(&sb.server),
    );
    sb.runtime.block_on(
        Mock::given(method("GET"))
            .and(path("/me"))
            .and(header("authorization", "Bearer captured-token-4711"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ada"))
            .mount(&sb.server),
    );
    std::fs::write(
        sb.ws().join("requests/login.toml"),
        "name = \"Log in\"\nmethod = \"GET\"\nurl = \"{{base_url}}/login\"\n\n\
         [capture]\ntoken = \"$.token\"\n",
    )
    .unwrap();
    std::fs::write(
        sb.ws().join("requests/me.toml"),
        "name = \"Me\"\nmethod = \"GET\"\nurl = \"{{base_url}}/me\"\n\n\
         [[headers]]\nname = \"Authorization\"\nvalue = \"Bearer {{token}}\"\n\n\
         [expect]\nstatus = 200\n",
    )
    .unwrap();
    sb.start_daemon();
    sb.user(&["run", "login", "me"]).assert().success();
    assert_eq!(sb.requests_to("/me"), 1);
    let out = sb.agent(&["run", "login", "me"]).assert().success();
    assert!(!stderr(&out).contains("waiting"), "{}", stderr(&out));
    assert_eq!(sb.requests_to("/me"), 2);
}
