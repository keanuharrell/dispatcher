//! `notes` end to end: the daemon, an agent waiting for an approval, and
//! MCP. Each test has a temp `HOME` (known roots, audit log; `XDG_*`
//! cleared so it applies on Linux), its own
//! socket, an empty `PATH`, and no agent variable unless it sets one. The
//! daemon is stopped (or killed) when the test ends.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;
use windlass_cli::AgentDetector;

struct Sandbox {
    dir: TempDir,
    socket: PathBuf,
    ws: PathBuf,
}

impl Sandbox {
    /// A workspace the user created, with a plain and a private note.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("n.sock");
        let ws = dir.path().join("ws");
        let s = Self { dir, socket, ws };
        s.ok(s.notes(s.dir.path()).args(["--no-daemon", "init", "ws"]));
        s.ok(s
            .notes(&s.ws)
            .args(["--no-daemon", "new", "Groceries", "--body", "eggs"]));
        s.ok(s.notes(&s.ws).args([
            "--no-daemon",
            "new",
            "Diary",
            "--tag",
            "private",
            "--body",
            "eggs, secretly",
        ]));
        s
    }

    /// `notes --socket <socket>` as the user, in `cwd`.
    fn notes(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_notes"));
        for var in AgentDetector::for_identity(&notes::NOTES).detection_vars() {
            cmd.env_remove(var);
        }
        // Linux CI sets XDG_* dirs, which win over HOME: without this the
        // tests would share (and write) the runner's real config.
        for var in [
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
            "XDG_DATA_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            cmd.env_remove(var);
        }
        cmd.env_remove("CI")
            .env_remove("NOTES_SOCKET")
            .env_remove("NOTES_KNOWN_ROOTS")
            .env_remove("RUST_LOG")
            .env("HOME", self.dir.path().join("home"))
            .env("NOTES_AUDIT_LOG", self.dir.path().join("audit.jsonl"))
            .env("NOTES_POLICY_FILE", self.dir.path().join("policy.toml"))
            .env("NOTES_TEST_NO_RESPONDER_MS", "300")
            .env("PATH", "")
            .stdin(Stdio::null())
            .current_dir(cwd)
            .arg("--socket")
            .arg(&self.socket);
        cmd
    }

    /// The same, as a coding agent.
    fn agent(&self) -> Command {
        let mut cmd = self.notes(&self.ws);
        cmd.env("NOTES_CALLER", "agent:claude-code");
        cmd
    }

    fn ok(&self, cmd: &mut Command) -> Output {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.ok(self.notes(&self.ws).args(args).arg("--json"));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// The first pending approval, once there is one.
    fn pending(&self) -> Value {
        wait_for("an approval", || {
            self.json(&["approvals", "list"])["approvals"]
                .as_array()
                .unwrap()
                .first()
                .cloned()
        })
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.notes(&self.ws).args(["daemon", "stop"]).output();
        if let Some(Some(pid)) = windlass_daemon::lock_holder(&self.socket) {
            let _ = Command::new("/bin/kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// An agent's `notes new` waits for the user's approval in the daemon; the
/// user allows it for the session, so the next create runs at once. A
/// delete asks every time, and a denial fails the agent's command.
#[test]
fn an_agent_waits_for_the_users_approval() {
    let s = Sandbox::new();
    // Without a daemon nobody can answer: exit 3, saying how to fix it.
    let out = s.agent().args(["new", "Plan"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("notes daemon start"));

    s.ok(s.notes(&s.ws).args(["daemon", "start"]));
    // A watcher makes the daemon wait for an answer; the answers come from
    // `approvals allow|deny`.
    let mut watcher = s
        .notes(&s.ws)
        .args(["approvals", "watch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the watcher", || {
        let status = s.json(&["daemon", "status"]);
        (status["clients"].as_u64().unwrap() >= 2).then_some(())
    });

    let agent = s
        .agent()
        .args(["new", "Plan", "--body", "ship it"])
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pending = s.pending();
    assert_eq!(pending["action"], "note.create");
    assert_eq!(pending["caller"]["kind"], "agent_cli");
    assert_eq!(pending["context"]["rule"], "builtin:writes");
    assert_eq!(pending["context"]["note"]["note"], "Plan");
    let id = pending["approval_id"].as_str().unwrap();
    s.ok(s.notes(&s.ws).args(["approvals", "allow", id, "--session"]));
    let out = agent.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("waiting for the user's approval"),
        "{stderr}"
    );
    assert!(s.ws.join("notes/plan.md").is_file());

    // The session grant covers the next create.
    s.ok(s.agent().args(["new", "Plan B"]));

    // A delete asks again; denied, it fails.
    let agent = s
        .agent()
        .args(["rm", "plan"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pending = s.pending();
    assert_eq!(pending["context"]["rule"], "builtin:delete");
    let id = pending["approval_id"].as_str().unwrap();
    s.ok(s
        .notes(&s.ws)
        .args(["approvals", "deny", id, "--reason", "keep it"]));
    let out = agent.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("keep it"));
    assert!(s.ws.join("notes/plan.md").is_file());

    // Agents can't answer approvals themselves.
    let out = s.agent().args(["approvals", "list"]).output().unwrap();
    assert!(!out.status.success());

    let _ = watcher.kill();
    let _ = watcher.wait();
}

/// `notes mcp`, driven one request at a time.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Mcp {
    fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "stdout closed"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
        }
    }

    /// A tool call: whether it failed, and its text (parsed if JSON).
    fn tool(&mut self, id: u64, name: &str, arguments: Value) -> (bool, Value) {
        let out = self.call(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        let result = &out["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        let is_error = result["isError"].as_bool().unwrap_or(false);
        (
            is_error,
            serde_json::from_str(text).unwrap_or_else(|_| json!(text)),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An MCP client, through the daemon `notes mcp` starts: it reads, never
/// sees the private note, and its create waits for an approval nobody
/// gives here.
#[test]
fn mcp_through_the_daemon_hides_private_notes() {
    let s = Sandbox::new();
    let mut cmd = s.notes(&s.ws);
    cmd.arg("mcp");
    let mut mcp = Mcp::spawn(cmd);
    let init = mcp.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "notes");
    mcp.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    let list = mcp.call(2, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "note.create",
            "note.get",
            "note.list",
            "note.search",
            "note.update"
        ]
    );
    assert!(
        tools
            .iter()
            .all(|t| t["inputSchema"]["properties"].get("workspace").is_none()),
        "the proxy fills the workspace in"
    );

    let (err, out) = mcp.tool(3, "note.list", json!({}));
    assert!(!err, "{out}");
    assert_eq!(out["notes"].as_array().unwrap().len(), 1, "{out}");
    let (err, out) = mcp.tool(4, "note.search", json!({ "query": "eggs" }));
    assert!(!err, "{out}");
    assert_eq!(out["matches"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["matches"][0]["id"], "groceries");
    let (err, out) = mcp.tool(5, "note.get", json!({ "id": "diary" }));
    assert!(err);
    assert!(out.to_string().contains("private"), "{out}");

    let (err, out) = mcp.tool(6, "note.create", json!({ "title": "From MCP" }));
    assert!(err);
    assert!(out.to_string().contains("notes approvals watch"), "{out}");
    assert!(!s.ws.join("notes/from-mcp.md").exists());

    // The calls ran in the daemon, as the MCP client.
    assert_eq!(s.json(&["daemon", "status"])["running"], true);
    let audit = wait_for("the audit log", || {
        std::fs::read_to_string(s.dir.path().join("audit.jsonl"))
            .ok()
            .filter(|a| a.contains("test-client"))
    });
    assert!(audit.contains("note.get"), "{audit}");
}
