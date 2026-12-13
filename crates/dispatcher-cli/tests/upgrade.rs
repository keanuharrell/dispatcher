//! Replacing a daemon of another build (ARCHITECTURE.md §2b, "Upgrades"):
//! two fake builds of the same binary, told apart with the debug-only
//! `DISPATCHER_TEST_BUILD_ID` / `DISPATCHER_TEST_VERSION`, on a private
//! socket with a temp HOME, an empty PATH and `DISPATCHER_SECRETS=env`.
//! Every daemon is stopped (or killed) on drop.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Sandbox {
    dir: TempDir,
    socket: PathBuf,
    server: MockServer,
    /// Runs the mock server.
    _runtime: tokio::runtime::Runtime,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/fast"))
                .respond_with(ResponseTemplate::new(200).set_body_string("fast"))
                .mount(&server),
        );
        runtime.block_on(
            Mock::given(method("GET"))
                .and(path("/slow"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
                .mount(&server),
        );
        Self {
            socket: dir.path().join("daemon.sock"),
            dir,
            server,
            _runtime: runtime,
        }
    }

    fn url(&self, route: &str) -> String {
        format!("{}{route}", self.server.uri())
    }

    /// `dispatch --socket <private>` as build `build` (and version
    /// `version`, if given).
    fn command(&self, build: &str, version: Option<&str>) -> std::process::Command {
        use assert_cmd::cargo::CommandCargoExt;
        let mut cmd = std::process::Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.current_dir(self.dir.path())
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env_remove("DISPATCHER_TEST_VERSION")
            .env("DISPATCHER_TEST_BUILD_ID", build)
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home/.config"))
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .arg("--socket")
            .arg(&self.socket);
        if let Some(version) = version {
            cmd.env("DISPATCHER_TEST_VERSION", version);
        }
        cmd
    }

    /// [`command`](Self::command) with `args`, under assert_cmd.
    fn dispatch(&self, build: &str, version: Option<&str>, args: &[&str]) -> Command {
        let mut cmd = Command::from_std(self.command(build, version));
        cmd.args(args).timeout(Duration::from_secs(60));
        cmd
    }

    /// `daemon status --json`, as build `build`.
    fn status(&self, build: &str) -> Value {
        let out = self
            .dispatch(build, None, &["daemon", "status", "--json"])
            .assert()
            .success();
        serde_json::from_slice(&out.get_output().stdout).unwrap()
    }

    /// The pid holding the daemon lock, only while it is held: a stale pid
    /// in `daemon.lock` may belong to an unrelated process by now.
    fn lock_pid(&self) -> Option<u32> {
        dispatcher_daemon::lock_holder(&self.socket).flatten()
    }

    /// The file a daemon started with `DISPATCHER_TEST_EXIT_GATE` keeps its
    /// lock for, once it has stopped serving.
    fn exit_gate(&self) -> PathBuf {
        self.dir.path().join("exit-gate")
    }

    /// The daemons' shared log.
    fn log(&self) -> String {
        std::fs::read_to_string(dispatcher_daemon::log_path(&self.socket)).unwrap_or_default()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.exit_gate());
        let _ = self.dispatch("cleanup", None, &["daemon", "stop"]).output();
        if let Some(pid) = self.lock_pid() {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[test]
fn outdated_idle_daemon_is_restarted() {
    let sb = Sandbox::new();
    sb.dispatch("old", None, &["daemon", "start"])
        .assert()
        .success();
    let before = sb.status("old");
    assert_eq!(before["server"]["build_id"], "old");

    let out = sb
        .dispatch("new", None, &["get", &sb.url("/fast")])
        .assert()
        .success();
    let err = stderr(&out);
    let v = version();
    assert!(
        err.contains(&format!("restarted the daemon (was {v}+old, now {v}+new)")),
        "{err}"
    );
    assert!(stdout(&out).contains("fast"), "{}", stdout(&out));

    let after = sb.status("new");
    assert_eq!(after["server"]["build_id"], "new");
    assert_ne!(after["server"]["pid"], before["server"]["pid"]);
    assert_eq!(after["cli"]["freshness"], "current");

    // The next command finds the current daemon: no restart, no notice.
    let out = sb
        .dispatch("new", None, &["get", &sb.url("/fast")])
        .assert()
        .success();
    assert!(!stderr(&out).contains("daemon"), "{}", stderr(&out));
    assert_eq!(sb.status("new")["server"]["pid"], after["server"]["pid"]);
}

#[test]
fn busy_daemon_is_kept_and_the_command_runs_in_process() {
    let sb = Sandbox::new();
    sb.dispatch("old", None, &["daemon", "start"])
        .assert()
        .success();
    // A long send, as a job in the daemon.
    let input = json!({ "request": { "url": sb.url("/slow") } }).to_string();
    sb.dispatch(
        "old",
        None,
        &[
            "call",
            "request.send",
            "--detach",
            "--daemon",
            "--input",
            &input,
        ],
    )
    .assert()
    .success();
    let before = sb.status("old");
    assert_eq!(before["jobs_running"], 1);

    let out = sb
        .dispatch("new", None, &["get", &sb.url("/fast"), "-v"])
        .assert()
        .success();
    let err = stderr(&out);
    assert!(err.contains("notice: the daemon (pid "), "{err}");
    assert!(err.contains("but busy (1 running job)"), "{err}");
    assert!(err.contains("running this command in-process"), "{err}");
    assert!(
        err.contains("backend: embedded (the daemon is outdated and busy)"),
        "{err}"
    );
    assert!(stdout(&out).contains("fast"));

    // Untouched: same daemon, job still running.
    let after = sb.status("new");
    assert_eq!(after["server"]["pid"], before["server"]["pid"]);
    assert_eq!(after["server"]["build_id"], "old");
    assert_eq!(after["jobs_running"], 1);
    assert_eq!(after["cli"]["freshness"], "outdated");

    // Commands whose state lives in the daemon keep using it.
    let out = sb
        .dispatch("new", None, &["jobs", "list", "--json"])
        .assert()
        .success();
    assert!(stderr(&out).contains("using it anyway"), "{}", stderr(&out));
    let jobs: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(jobs.as_array().unwrap().len(), 1);
}

#[test]
fn newer_daemon_is_never_restarted() {
    let sb = Sandbox::new();
    sb.dispatch("future", Some("99.0.0"), &["daemon", "start"])
        .assert()
        .success();
    let before = sb.status("future");

    let out = sb
        .dispatch("new", None, &["get", &sb.url("/fast"), "-v"])
        .assert()
        .success();
    let err = stderr(&out);
    assert!(err.contains("warning: the daemon (99.0.0+future"), "{err}");
    assert!(err.contains("is newer than this dispatch"), "{err}");
    assert!(err.contains("First dispatch on PATH: none"), "{err}");
    assert!(err.contains("backend: daemon (pid "), "{err}");

    let after = sb.status("new");
    assert_eq!(after["server"]["pid"], before["server"]["pid"]);
    assert_eq!(after["cli"]["freshness"], "newer");
}

#[test]
fn daemon_status_shows_the_build_and_a_mismatch() {
    let sb = Sandbox::new();
    sb.dispatch("old", None, &["daemon", "start"])
        .assert()
        .success();

    let out = sb
        .dispatch("old", None, &["daemon", "status"])
        .assert()
        .success();
    let human = stdout(&out);
    assert!(human.contains("build       old\n"), "{human}");
    assert!(human.contains("  exe         /"), "{human}");
    assert!(!human.contains("mismatch"), "{human}");

    // Status never restarts; it says what the next command will do.
    let out = sb
        .dispatch("new", None, &["daemon", "status"])
        .assert()
        .success();
    let human = stdout(&out);
    assert!(
        human.contains(&format!("mismatch    this dispatch is {}+new", version())),
        "{human}"
    );
    assert!(human.contains("the daemon is outdated"), "{human}");

    let status = sb.status("new");
    assert_eq!(status["server"]["build_id"], "old");
    assert!(
        status["server"]["exe"]
            .as_str()
            .unwrap()
            .ends_with("dispatch")
    );
    assert_eq!(status["cli"]["build_id"], "new");
    assert_eq!(status["cli"]["freshness"], "outdated");
}

/// Polls `done` every 20 ms until it holds, failing after `timeout` with
/// `what`. Only an upper bound: the tests wait on state, not on time.
fn wait_until(what: &str, timeout: Duration, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The old daemon takes a while to wind down after it agreed to exit (its
/// socket is gone, its lock still held): the restart waits it out. The old
/// daemon holds its lock until the test removes its exit gate, which it
/// does only once the replacement is waiting for that lock.
#[test]
fn slow_shutdown_still_restarts() {
    let sb = Sandbox::new();
    let gate = sb.exit_gate();
    std::fs::write(&gate, b"").unwrap();
    sb.dispatch("old", None, &["daemon", "start"])
        .env("DISPATCHER_TEST_EXIT_GATE", &gate)
        .assert()
        .success();
    let before = sb.status("old");
    let old_pid = before["server"]["pid"].as_u64().unwrap();

    let mut get = sb.command("new", None);
    let mut get = get
        .args(["get", &sb.url("/fast")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // The old daemon stopped serving but holds its lock, and the new one,
    // started by `get`, waits for it.
    wait_until(
        "the replacement waits for the old daemon's lock",
        Duration::from_secs(30),
        || {
            if let Some(status) = get.try_wait().unwrap() {
                let mut err = String::new();
                std::io::Read::read_to_string(get.stderr.as_mut().unwrap(), &mut err).unwrap();
                panic!("`get` ended ({status}) before the restart: {err}");
            }
            sb.log().contains("waiting for the previous daemon to exit")
        },
    );
    // It removes its socket before reaching the gate (a moment after it
    // stops listening, which may be after the replacement started).
    wait_until(
        "the old daemon removes its socket",
        Duration::from_secs(30),
        || !sb.socket.exists(),
    );
    assert_eq!(
        sb.lock_pid().map(u64::from),
        Some(old_pid),
        "the old daemon holds the lock"
    );
    assert!(get.try_wait().unwrap().is_none(), "`get` waits too");

    std::fs::remove_file(&gate).unwrap();
    wait_until("`get` finishes", Duration::from_secs(60), || {
        get.try_wait().unwrap().is_some()
    });
    let out = get.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("restarted the daemon (was "), "{err}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("fast"));
    let after = sb.status("new");
    assert_eq!(after["server"]["build_id"], "new");
    assert_ne!(after["server"]["pid"], before["server"]["pid"]);
}

/// `dispatch build-id` (hidden) is how the app learns its bundled binary's
/// identity.
#[test]
fn build_id_prints_this_build() {
    let sb = Sandbox::new();
    let out = sb.dispatch("abc", None, &["build-id"]).assert().success();
    let build: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(build["build_id"], "abc");
    assert_eq!(build["version"], version());
    assert!(build["exe"].as_str().unwrap().ends_with("dispatch"));
}

/// `dispatch mcp`, driven over stdio one request at a time; killed on drop.
struct McpProxy {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl McpProxy {
    fn spawn(mut cmd: std::process::Command) -> Self {
        use std::process::Stdio;
        let mut child = cmd
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, message: &Value) {
        use std::io::Write;
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn call(&mut self, id: u64, method: &str, params: Value) -> Value {
        use std::io::BufRead;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            assert_ne!(
                self.stdout.read_line(&mut line).unwrap(),
                0,
                "stdout closed"
            );
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["id"] == id {
                return value;
            }
        }
    }

    fn has_tools(list: &Value) -> bool {
        list["result"]["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|t| t["name"] == "request.send"))
    }
}

impl Drop for McpProxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An idle `dispatch mcp` proxy (as Claude Code keeps open) doesn't keep an
/// outdated daemon alive: the CLI restarts it, and the proxy's next request
/// reconnects to the new daemon (which, being newer, it leaves alone).
#[test]
fn idle_mcp_proxy_does_not_block_a_restart() {
    let sb = Sandbox::new();
    // The old install: daemon and proxy of version 0.0.1.
    sb.dispatch("old", Some("0.0.1"), &["daemon", "start"])
        .assert()
        .success();
    let mut proxy = McpProxy::spawn(sb.command("old", Some("0.0.1")));
    let init = proxy.call(
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "claude", "version": "1.0" }
        }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "dispatcher");
    proxy.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
    assert!(McpProxy::has_tools(&proxy.call(2, "tools/list", json!({}))));
    let before = sb.status("old");
    assert_eq!(before["clients"], 2, "the proxy and this status call");

    // The upgraded CLI: the proxy is connected but idle, so it restarts.
    let out = sb
        .dispatch("new", None, &["get", &sb.url("/fast")])
        .assert()
        .success();
    let err = stderr(&out);
    assert!(
        err.contains(&format!(
            "restarted the daemon (was 0.0.1+old, now {}+new)",
            version()
        )),
        "{err}"
    );

    // The proxy's next request reconnects transparently.
    assert!(McpProxy::has_tools(&proxy.call(3, "tools/list", json!({}))));
    let after = sb.status("new");
    assert_eq!(
        after["server"]["build_id"], "new",
        "the proxy didn't replace it"
    );
    assert_ne!(after["server"]["pid"], before["server"]["pid"]);
    assert_eq!(after["clients"], 2, "the proxy reconnected");
}
