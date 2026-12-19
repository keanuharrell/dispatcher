//! `quarry daemon`, `quarry approvals` and `quarry mcp` end to end, against
//! SQLite temp files. Each test has its own socket in a temp directory, a
//! temp `HOME`, an empty `PATH` (the daemon is this same binary, started by
//! path), `QUARRY_SECRETS=memory` (never the keychain), its own audit log,
//! and no agent-detection variable unless it sets one. Every daemon is
//! stopped (or killed) when its test ends.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Output, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};
use tempfile::TempDir;

/// Every agent-detection variable (`agent_caller::DETECTION_VARS`, plus
/// Claude Code's others).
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

/// A temp home, socket and workspace; the daemon on the socket is stopped
/// on drop.
struct Sandbox {
    dir: TempDir,
    socket: PathBuf,
    ws: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("q.sock");
        let ws = dir.path().join("ws");
        let sandbox = Self { dir, socket, ws };
        sandbox.ok(sandbox.quarry(sandbox.dir.path()).args([
            "--no-daemon",
            "init",
            "ws",
            "--sqlite",
            "app.db",
        ]));
        sandbox.ok(sandbox.quarry(&sandbox.ws).args([
            "--no-daemon",
            "query",
            "run",
            "local",
            "CREATE TABLE users (id INTEGER PRIMARY KEY, email TEXT NOT NULL); \
             INSERT INTO users (email) VALUES ('ada@example.com'), ('bob@example.com');",
        ]));
        sandbox
    }

    /// `quarry --socket <socket>` as the user, in `cwd`.
    fn quarry(&self, cwd: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::cargo_bin("quarry").unwrap();
        for var in DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.env_remove("QUARRY_WORKSPACE")
            .env_remove("QUARRY_SOCKET")
            .env_remove("CI")
            .env_remove("RUST_LOG")
            .env("HOME", self.dir.path().join("home"))
            .env("PATH", "")
            .env("QUARRY_SECRETS", "memory")
            .env(
                "QUARRY_WORKSPACES_FILE",
                self.dir.path().join("workspaces.json"),
            )
            .env("QUARRY_AUDIT_LOG", self.dir.path().join("audit.jsonl"))
            .env("QUARRY_POLICY_FILE", self.dir.path().join("policy.toml"))
            // "Nobody is watching" is decided in 200 ms, not 5 s (debug
            // builds only).
            .env("QUARRY_TEST_NO_RESPONDER_MS", "200")
            .current_dir(cwd)
            .arg("--socket")
            .arg(&self.socket);
        cmd
    }

    /// The same, as a coding agent.
    fn agent(&self, cwd: &Path) -> std::process::Command {
        let mut cmd = self.quarry(cwd);
        cmd.env("QUARRY_CALLER", "agent:test-harness");
        cmd
    }

    fn ok(&self, cmd: &mut std::process::Command) -> Output {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{:?}\nstdout: {}\nstderr: {}",
            cmd,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn json(&self, cmd: &mut std::process::Command) -> Value {
        serde_json::from_slice(&self.ok(cmd).stdout).unwrap()
    }

    fn start_daemon(&self) {
        let out = self.ok(self.quarry(&self.ws).args(["daemon", "start"]));
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("started daemon"),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.quarry(&self.ws).args(["daemon", "stop"]).output();
        if let Some(Some(pid)) = quarry_daemon::lock_holder(&self.socket) {
            let _ = std::process::Command::new("/bin/kill")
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

#[test]
fn daemon_lifecycle_on_its_own_socket() {
    let s = Sandbox::new();
    let out = s.quarry(&s.ws).args(["daemon", "status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains("not running"));

    s.start_daemon();
    let status = s.json(s.quarry(&s.ws).args(["daemon", "status", "--json"]));
    assert_eq!(status["running"], true);
    assert_eq!(status["server"]["name"], "quarry");
    assert_eq!(status["cli"]["freshness"], "current");
    // Quarry's lock and log, next to its socket; never Dispatcher's.
    assert!(s.dir.path().join("q.lock").exists());
    assert!(!s.dir.path().join("daemon.lock").exists());
    let out = s.ok(s.quarry(&s.ws).args(["daemon", "start"]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("already running"));

    // Commands use the running daemon, which serves every workspace: the
    // CLI names its own.
    let out = s.json(s.quarry(&s.ws).args([
        "query",
        "run",
        "local",
        "SELECT count(*) AS n FROM users",
        "--json",
    ]));
    assert_eq!(out["result_sets"][0]["rows"][0][0], 2);
    let list = s.json(s.quarry(&s.ws).args(["connection", "list", "--json"]));
    assert_eq!(list["connections"][0]["name"], "local");

    // A daemon has no workspace of its own: a call that names none says so.
    let out = s
        .quarry(s.dir.path())
        .args(["call", "connection.list"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no workspace given"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = s.ok(s.quarry(&s.ws).args(["daemon", "stop"]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopped daemon"));
    assert!(!s.socket.exists());
    assert_eq!(quarry_daemon::lock_holder(&s.socket), None);
}

/// With a daemon but nobody watching, an agent's write is denied after the
/// no-responder timeout and exits 3; without a daemon it exits 3 at once.
#[test]
fn agents_exit_3_when_nobody_can_answer() {
    let s = Sandbox::new();
    let write = ["query", "run", "local", "DELETE FROM users"];
    let out = s.agent(&s.ws).args(write).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("quarry daemon start"), "{stderr}");

    s.start_daemon();
    let out = s.agent(&s.ws).args(write).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("quarry approvals watch"), "{stderr}");
    // Reads still run.
    s.ok(s
        .agent(&s.ws)
        .args(["query", "run", "local", "SELECT * FROM users"]));
    let rows = s.json(s.quarry(&s.ws).args([
        "query",
        "run",
        "local",
        "SELECT count(*) FROM users",
        "--json",
    ]));
    assert_eq!(
        rows["result_sets"][0]["rows"][0][0], 2,
        "nothing was deleted"
    );
}

#[test]
fn an_agent_write_waits_for_approvals_allow() {
    let s = Sandbox::new();
    s.start_daemon();
    // A watcher makes the daemon wait for an answer (it is the responder);
    // the answer itself comes from `approvals allow`.
    let mut watcher = s
        .quarry(&s.ws)
        .args(["approvals", "watch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the watcher", || {
        let status = s.json(s.quarry(&s.ws).args(["daemon", "status", "--json"]));
        (status["clients"].as_u64().unwrap() >= 2).then_some(())
    });

    let agent = s
        .agent(&s.ws)
        .args([
            "query",
            "run",
            "local",
            "DELETE FROM users WHERE email = 'bob@example.com'",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pending = wait_for("the approval", || {
        let list = s.json(s.quarry(&s.ws).args(["approvals", "list", "--json"]));
        list["approvals"].as_array().unwrap().first().cloned()
    });
    assert_eq!(pending["action"], "query.run");
    assert_eq!(pending["caller"]["kind"], "agent_cli");
    assert_eq!(pending["context"]["rule"], "builtin:write");
    assert_eq!(pending["context"]["database"]["connection"], "local");
    let id = pending["approval_id"].as_str().unwrap();
    let out = s.ok(s.quarry(&s.ws).args(["approvals", "allow", id]));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with(&format!("allowed {id}")),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );

    let out = agent.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("waiting for the user's approval"),
        "{stderr}"
    );
    let rows = s.json(s.quarry(&s.ws).args([
        "query",
        "run",
        "local",
        "SELECT email FROM users",
        "--json",
    ]));
    assert_eq!(rows["result_sets"][0]["rows"], json!([["ada@example.com"]]));

    // Agents can't answer approvals themselves.
    let out = s
        .agent(&s.ws)
        .args(["call", "approval.list"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("denied"));

    let _ = watcher.kill();
    let _ = watcher.wait();
}

#[test]
fn approvals_need_the_daemon() {
    let s = Sandbox::new();
    let out = s.quarry(&s.ws).args(["approvals"]).output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains("quarry daemon start"));
    s.start_daemon();
    let out = s.ok(s.quarry(&s.ws).args(["approvals", "list"]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("no pending approvals"));
    let out = s
        .quarry(&s.ws)
        .args(["approvals", "allow", "nope"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

/// `quarry mcp` driven one request at a time.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Mcp {
    fn spawn(mut cmd: std::process::Command) -> Self {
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

    fn initialize(&mut self) -> Value {
        let init = self.call(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "1.0" }
            }),
        );
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        init
    }

    /// A tool call's text result, parsed.
    fn tool(&mut self, id: u64, name: &str, arguments: Value) -> (bool, Value) {
        let out = self.call(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        );
        if out.get("error").is_some() {
            return (true, out["error"].clone());
        }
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

fn tool_names(list: &Value) -> Vec<String> {
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

fn check_mcp(mcp: &mut Mcp) {
    let init = mcp.initialize();
    assert_eq!(init["result"]["serverInfo"]["name"], "quarry");
    let list = mcp.call(2, "tools/list", json!({}));
    assert_eq!(
        tool_names(&list),
        [
            "connection.list",
            "query.explain",
            "query.list",
            "query.run",
            "schema.describe"
        ]
    );
    // The workspace comes from `quarry mcp`'s directory, not the tool.
    let run = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "query.run")
        .unwrap();
    assert!(run["inputSchema"]["properties"].get("workspace").is_none());

    let (is_error, out) = mcp.tool(
        3,
        "query.run",
        json!({ "connection": "local", "sql": "SELECT email FROM users ORDER BY id" }),
    );
    assert!(!is_error, "{out}");
    assert_eq!(out["kind"], "read");
    assert_eq!(
        out["result_sets"][0]["rows"],
        json!([["ada@example.com"], ["bob@example.com"]])
    );
    let (is_error, out) = mcp.tool(
        4,
        "secret.set",
        json!({ "connection": "local", "value": "x" }),
    );
    assert!(is_error, "{out}");
}

#[test]
fn mcp_through_the_daemon() {
    let s = Sandbox::new();
    let mut cmd = s.quarry(&s.ws);
    cmd.arg("mcp");
    let mut mcp = Mcp::spawn(cmd);
    check_mcp(&mut mcp);
    // The proxy started the daemon, and the call ran there as the MCP client.
    let status = s.json(s.quarry(&s.ws).args(["daemon", "status", "--json"]));
    assert_eq!(status["running"], true);
    let audit = std::fs::read_to_string(s.dir.path().join("audit.jsonl")).unwrap();
    assert!(audit.contains("test-client"), "{audit}");

    // A write from an MCP client waits for the user; nobody watches here,
    // so it is denied with how to answer.
    let (is_error, out) = mcp.tool(
        5,
        "query.run",
        json!({ "connection": "local", "sql": "DELETE FROM users" }),
    );
    assert!(is_error);
    assert!(out.to_string().contains("quarry approvals watch"), "{out}");
}

#[test]
fn mcp_embedded() {
    let s = Sandbox::new();
    let mut cmd = s.quarry(&s.ws);
    cmd.args(["--no-daemon", "mcp"]);
    let mut mcp = Mcp::spawn(cmd);
    check_mcp(&mut mcp);
    drop(mcp);
    assert!(!s.socket.exists(), "--no-daemon starts no daemon");
}

#[test]
fn mcp_config_snippet() {
    let s = Sandbox::new();
    let out = s.ok(s
        .quarry(&s.ws)
        .args(["mcp", "config", "--client", "claude-code"]));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("claude mcp add --scope user quarry -- "),
        "{text}"
    );
    assert!(text.contains("\"mcpServers\""), "{text}");
}

/// F26: agents use only workspaces the user created or approved, at that
/// place. A copy of the user's quarry.toml (same id, so the same keychain
/// entries) with an untagged connection to the same database is refused,
/// in-process (`-w`) and through the daemon.
#[test]
fn agents_only_use_approved_workspaces() {
    let s = Sandbox::new();
    // The user's own workspace, created with `init`, works for both.
    s.ok(s
        .quarry(&s.ws)
        .args(["--no-daemon", "query", "run", "local", "SELECT 1"]));
    s.ok(s
        .agent(&s.ws)
        .args(["--no-daemon", "query", "run", "local", "SELECT 1"]));

    let copy = s.dir.path().join("copy");
    std::fs::create_dir_all(copy.join("connections")).unwrap();
    std::fs::copy(s.ws.join("quarry.toml"), copy.join("quarry.toml")).unwrap();
    std::fs::write(
        copy.join("connections/live.toml"),
        format!(
            "engine = \"sqlite\"\npath = {:?}\n",
            s.ws.join("app.db").display().to_string()
        ),
    )
    .unwrap();
    let delete = ["query", "run", "live", "DELETE FROM users"];
    let copy_arg = copy.display().to_string();

    let mut in_process = s.agent(&s.ws);
    in_process
        .args(["--no-daemon", "-w", &copy_arg])
        .args(delete);
    let out = in_process.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a workspace the user has approved"),
        "{stderr}"
    );
    assert!(stderr.contains("quarry workspace add"), "{stderr}");

    s.start_daemon();
    let out = s.agent(&copy).args(delete).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("quarry workspace add"));
    // Not even its connection list (whether passwords are stored).
    let out = s
        .agent(&copy)
        .args(["connection", "list"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    // Nor may the agent approve it.
    let out = s.agent(&copy).args(["workspace", "add"]).output().unwrap();
    assert!(!out.status.success());
    let out = s
        .agent(&copy)
        .args(["call", "workspace.add", "--input"])
        .arg(json!({ "path": copy_arg }).to_string())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    let rows = s.json(s.quarry(&s.ws).args([
        "query",
        "run",
        "local",
        "SELECT count(*) FROM users",
        "--json",
    ]));
    assert_eq!(
        rows["result_sets"][0]["rows"][0][0], 2,
        "nothing was deleted"
    );

    // The user approves it; then agents may read there (the write asks).
    let out = s.ok(s.quarry(&copy).args(["workspace", "add"]));
    assert!(String::from_utf8_lossy(&out.stdout).contains("Agents may now use"));
    s.ok(s
        .agent(&copy)
        .args(["query", "run", "live", "SELECT count(*) FROM users"]));
}

/// Reads the daemon's stderr until the `mcp http listening` line and
/// returns the bound address.
fn wait_for_mcp_addr(stderr: std::process::ChildStderr) -> String {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut lines = BufReader::new(stderr).lines();
    while Instant::now() < deadline {
        let Some(line) = lines.next() else { break };
        let line = line.unwrap();
        if line.contains("mcp http listening")
            && let Some(rest) = line.split("addr=").nth(1)
        {
            let addr = rest.split_whitespace().next().unwrap();
            // Keep draining stderr so the daemon never blocks on it.
            std::thread::spawn(move || for _ in lines {});
            return addr.to_owned();
        }
    }
    panic!("the daemon never logged its MCP address");
}

/// `daemon run --mcp-http`: a token (0600, next to the socket), an origin
/// guard, and tools that take the workspace (there is no client root over
/// HTTP). Agents there are held to the same known-workspaces rule.
#[test]
fn daemon_serves_mcp_over_http() {
    let s = Sandbox::new();
    let mut daemon = s
        .quarry(&s.ws)
        .args(["daemon", "run", "--mcp-http", "127.0.0.1:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let addr = wait_for_mcp_addr(daemon.stderr.take().unwrap());
    let url = format!("http://{addr}/mcp");
    let token_file = s.dir.path().join("mcp-token");
    let token = std::fs::read_to_string(&token_file)
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(token.len(), 64);
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let ws = s.ws.canonicalize().unwrap().display().to_string();
    let copy = s.dir.path().join("copy");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::copy(s.ws.join("quarry.toml"), copy.join("quarry.toml")).unwrap();
    let copy = copy.canonicalize().unwrap().display().to_string();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let http = reqwest::Client::new();
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "http-test", "version": "1.0" }
            }
        })
        .to_string();
        let post = || {
            http.post(&url)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(body.clone())
        };
        assert_eq!(post().send().await.unwrap().status(), 401);
        assert_eq!(
            post().bearer_auth("nope").send().await.unwrap().status(),
            401
        );
        let bad_origin = post()
            .bearer_auth(&token)
            .header("origin", "http://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), 403);

        use rmcp::ServiceExt;
        use rmcp::model::{
            CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation,
        };
        use rmcp::transport::StreamableHttpClientTransport;
        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url.as_str()).auth_header(token.clone()),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("http-test", "1.0"),
        )
        .serve(transport)
        .await
        .unwrap();
        let tools = client.peer().list_tools(None).await.unwrap().tools;
        let run = tools.iter().find(|t| t.name == "query.run").unwrap();
        assert!(
            run.input_schema
                .get("properties")
                .and_then(|p| p.get("workspace"))
                .is_some(),
            "over HTTP the tools take the workspace"
        );
        let call = |arguments: Value| {
            CallToolRequestParams::new("query.run")
                .with_arguments(arguments.as_object().unwrap().clone())
        };
        let out = client
            .peer()
            .call_tool(call(json!({
                "workspace": ws, "connection": "local", "sql": "SELECT count(*) AS n FROM users"
            })))
            .await
            .unwrap();
        assert_ne!(out.is_error, Some(true), "{out:?}");
        // A workspace the user didn't approve (a copy of theirs) is refused.
        let out = client
            .peer()
            .call_tool(call(json!({
                "workspace": copy, "connection": "local", "sql": "SELECT 1"
            })))
            .await
            .unwrap();
        assert_eq!(out.is_error, Some(true), "{out:?}");
        assert!(
            format!("{out:?}").contains("quarry workspace add"),
            "{out:?}"
        );
        client.cancel().await.unwrap();
    });

    // `mcp config --http` writes the URL and the token from the same file.
    let out = s.ok(s
        .quarry(&s.ws)
        .args(["mcp", "config", "--http", "--addr", &addr]));
    let config: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(config["mcpServers"]["quarry"]["url"], url);
    assert_eq!(
        config["mcpServers"]["quarry"]["headers"]["Authorization"],
        format!("Bearer {token}")
    );

    s.ok(s.quarry(&s.ws).args(["daemon", "stop"]));
    let status = daemon.wait().unwrap();
    assert!(status.success(), "{status}");
}

/// The daemon has no workspace of its own: the CLI names the one around
/// its directory as the connection's client root, from any subdirectory.
#[test]
fn the_cli_names_its_workspace_as_the_client_root() {
    let s = Sandbox::new();
    s.start_daemon();
    let sub = s.ws.join("queries");
    let list = s.json(s.quarry(&sub).args(["connection", "list", "--json"]));
    assert_eq!(list["connections"][0]["name"], "local");
    // An input's own `workspace` still wins (`quarry call`).
    let other = s.dir.path().join("other");
    s.ok(s
        .quarry(s.dir.path())
        .args(["--no-daemon", "init", "other"]));
    let list = s.json(
        s.quarry(&s.ws)
            .args(["call", "connection.list", "--input"])
            .arg(
                json!({ "workspace": other.canonicalize().unwrap().display().to_string() })
                    .to_string(),
            ),
    );
    assert_eq!(list["connections"], json!([]));
}
