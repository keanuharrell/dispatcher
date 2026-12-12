//! `dispatch mcp` (stdio, embedded and through the daemon), the daemon's
//! MCP streamable HTTP endpoint, and `dispatch mcp config`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::Command;
use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};
use tempfile::TempDir;

fn initialize(id: u64, client: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": client, "version": "1.0" }
        }
    })
}

fn initialized() -> Value {
    json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn tool_names(list: &Value) -> Vec<String> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect()
}

/// A temp socket directory whose daemon is stopped on drop.
struct Sandbox {
    socket: PathBuf,
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        Self {
            socket: dir.path().join("daemon.sock"),
            dir,
        }
    }

    fn command(&self) -> std::process::Command {
        let mut cmd = std::process::Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.env_remove("DISPATCHER_SOCKET")
            // Never the user's mcp.toml: a spawned daemon would start its servers.
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env("DISPATCHER_SECRETS", "env")
            .arg("--socket")
            .arg(&self.socket);
        cmd
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::from_std(self.command());
        cmd.args(args);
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
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
}

/// `dispatch mcp` driven one request at a time.
struct McpProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl McpProcess {
    fn spawn(mut cmd: std::process::Command) -> Self {
        let mut child = cmd
            .arg("mcp")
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

    /// Sends a request and reads lines until its response.
    fn call(&mut self, message: &Value) -> Value {
        self.send(message);
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "stdout closed"
            );
            let value: Value = serde_json::from_str(&line).expect("stdout carries only JSON-RPC");
            if value["id"] == message["id"] {
                return value;
            }
        }
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn stdio_embedded_writes_only_json_rpc_to_stdout() {
    let input = [
        initialize(1, "script"),
        initialized(),
        request(2, "tools/list", json!({})),
    ]
    .iter()
    .map(|m| format!("{m}\n"))
    .collect::<String>();
    let out = Command::cargo_bin("dispatch")
        .unwrap()
        .env("DISPATCHER_SECRETS", "env")
        .env("RUST_LOG", "debug")
        .args(["mcp", "--no-daemon", "-vv"])
        .write_stdin(input)
        .timeout(Duration::from_secs(30))
        .assert()
        .success();
    let output = out.get_output();
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let messages: Vec<Value> = stdout
        .lines()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|e| panic!("not JSON-RPC: {line:?}: {e}"))
        })
        .collect();
    assert!(messages.iter().all(|m| m["jsonrpc"] == "2.0"), "{stdout}");
    assert_eq!(messages.len(), 2, "{stdout}");
    assert_eq!(messages[0]["id"], 1);
    assert_eq!(messages[0]["result"]["serverInfo"]["name"], "dispatcher");
    assert_eq!(messages[1]["id"], 2);
    let names = tool_names(&messages[1]);
    assert!(names.contains(&"workspace.open".to_owned()), "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with("approval.")));
    assert!(
        !names.contains(&"browser.status".to_owned()),
        "core only: {names:?}"
    );
    // The logs went somewhere: stderr.
    assert!(!output.stderr.is_empty());
}

#[test]
fn stdio_tools_flag_picks_the_groups() {
    let list = |tools: &str| {
        let input = [
            initialize(1, "script"),
            initialized(),
            request(2, "tools/list", json!({})),
        ]
        .iter()
        .map(|m| format!("{m}\n"))
        .collect::<String>();
        let out = Command::cargo_bin("dispatch")
            .unwrap()
            .env("DISPATCHER_SECRETS", "env")
            .args(["mcp", "--no-daemon", "--tools", tools])
            .write_stdin(input)
            .timeout(Duration::from_secs(30))
            .assert()
            .success();
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
        tool_names(&last)
    };
    let browser = list("core,browser");
    assert!(
        browser.contains(&"browser.status".to_owned()),
        "{browser:?}"
    );
    assert!(
        !browser.contains(&"request.delete".to_owned()),
        "{browser:?}"
    );
    let all = list("all");
    assert!(all.contains(&"request.delete".to_owned()), "{all:?}");
    assert!(!all.iter().any(|n| n.ends_with(".allow")), "{all:?}");

    Command::cargo_bin("dispatch")
        .unwrap()
        .args(["mcp", "--no-daemon", "--tools", "nope"])
        .assert()
        .code(2)
        .stderr(predicates::str::contains("unknown tool group"));
}

#[test]
fn stdio_proxies_to_the_daemon_as_the_mcp_client() {
    let sb = Sandbox::new();
    let mut mcp = McpProcess::spawn(sb.command());
    let init = mcp.call(&initialize(1, "proxy-test"));
    assert_eq!(init["result"]["serverInfo"]["name"], "dispatcher");
    mcp.send(&initialized());

    // The first request starts the daemon.
    let list = mcp.call(&request(2, "tools/list", json!({})));
    assert!(tool_names(&list).contains(&"request.send".to_owned()));
    assert!(sb.lock_pid().is_some(), "the daemon was started");

    let called = mcp.call(&request(
        3,
        "tools/call",
        json!({ "name": "workspace.list", "arguments": {} }),
    ));
    let result = &called["result"];
    if result["isError"] == true {
        // A policy that refuses MCP reads must name the caller the daemon
        // saw: the MCP client, not the CLI.
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("proxy-test"), "{text}");
    } else {
        let text = result["content"][0]["text"].as_str().unwrap();
        let output: Value = serde_json::from_str(text).unwrap();
        assert_eq!(output["workspaces"], json!([]));
    }

    let unknown = mcp.call(&request(
        4,
        "tools/call",
        json!({ "name": "nope.nothing", "arguments": {} }),
    ));
    assert_eq!(unknown["error"]["code"], -32602, "{unknown}");

    let status = sb
        .dispatch(&["daemon", "status", "--json"])
        .assert()
        .success();
    let status: Value = serde_json::from_slice(&status.get_output().stdout).unwrap();
    assert_eq!(status["clients"], 2, "the MCP proxy and this status call");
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

#[test]
fn daemon_serves_mcp_over_http_with_a_token() {
    let sb = Sandbox::new();
    let mut daemon = sb
        .command()
        .args(["daemon", "run", "--mcp-http", "127.0.0.1:0"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let addr = wait_for_mcp_addr(daemon.stderr.take().unwrap());
    let url = format!("http://{addr}/mcp");

    let token_file = sb.dir.path().join("mcp-token");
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

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let http = reqwest::Client::new();
        let body = initialize(1, "http-test").to_string();
        let post = || {
            http.post(&url)
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(body.clone())
        };

        let no_token = post().send().await.unwrap();
        assert_eq!(no_token.status(), 401);
        let bad_token = post().bearer_auth("nope").send().await.unwrap();
        assert_eq!(bad_token.status(), 401);
        let bad_origin = post()
            .bearer_auth(&token)
            .header("origin", "http://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), 403);

        use rmcp::ServiceExt;
        use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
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
        assert!(tools.iter().any(|t| t.name == "workspace.open"));
        assert!(tools.iter().all(|t| !t.name.starts_with("agent.")));
        assert!(
            tools.iter().all(|t| !t.name.starts_with("browser.")),
            "core only"
        );
        client.cancel().await.unwrap();

        // `?tools=` on the URL picks the groups per client.
        let with_groups = format!("{url}?tools=core,browser");
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(with_groups.as_str())
                .auth_header(token.clone()),
        );
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("http-groups", "1.0"),
        )
        .serve(transport)
        .await
        .unwrap();
        let tools = client.peer().list_tools(None).await.unwrap().tools;
        assert!(tools.iter().any(|t| t.name == "browser.status"));
        client.cancel().await.unwrap();
    });

    // `mcp config --http` prints the token from the same file.
    let out = sb
        .dispatch(&["mcp", "config", "--http", "--addr", &addr])
        .assert()
        .success();
    let config: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let server = &config["mcpServers"]["dispatcher"];
    assert_eq!(server["url"], url);
    assert_eq!(
        server["headers"]["Authorization"],
        format!("Bearer {token}")
    );
    let out = sb
        .dispatch(&["mcp", "config", "--http", "--addr", &addr, "--tools", "all"])
        .assert()
        .success();
    let config: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(
        config["mcpServers"]["dispatcher"]["url"],
        format!("{url}?tools=all")
    );

    sb.dispatch(&["daemon", "stop"]).assert().success();
    let status = daemon.wait().unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn daemon_refuses_a_non_loopback_mcp_address() {
    let sb = Sandbox::new();
    let out = sb
        .dispatch(&["daemon", "run", "--mcp-http", "0.0.0.0:0"])
        .timeout(Duration::from_secs(20))
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr);
    assert!(stderr.contains("loopback"), "{stderr}");
    assert!(!sb.socket.exists());
}

#[test]
fn mcp_config_prints_snippets() {
    let sb = Sandbox::new();
    let out = sb.dispatch(&["mcp", "config"]).assert().success();
    let config: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let server = &config["mcpServers"]["dispatcher"];
    assert_eq!(server["args"], json!(["mcp"]));
    let command = PathBuf::from(server["command"].as_str().unwrap());
    assert!(command.is_absolute() && command.exists(), "{command:?}");

    let out = sb
        .dispatch(&["mcp", "config", "--client", "claude-code"])
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout);
    assert!(
        text.starts_with("claude mcp add --scope user dispatcher -- "),
        "{text}"
    );

    // --http needs the token the daemon creates.
    sb.dispatch(&["mcp", "config", "--http"]).assert().code(2);
}
