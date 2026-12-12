//! `dispatch daemon start|status|stop` against a real background daemon on
//! a temp socket.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use tempfile::TempDir;

/// A temp socket path whose daemon is stopped (or killed) on drop, even if
/// the test fails.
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

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.env_remove("DISPATCHER_SOCKET")
            // Never the user's mcp.toml: a spawned daemon would start its servers.
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .env_remove("RUST_LOG")
            .args(args)
            .arg("--socket")
            .arg(&self.socket);
        cmd
    }

    /// The pid holding the daemon lock, only while it is held: a stale pid
    /// in `daemon.lock` may belong to an unrelated process by now.
    fn lock_pid(&self) -> Option<u32> {
        dispatcher_daemon::lock_holder(&self.socket).flatten()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = self.dispatch(&["daemon", "stop"]).output();
        if let Some(pid) = self.lock_pid() {
            // Harmless if it already exited (or the pid was reused by a
            // process we may not signal).
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .output();
        }
    }
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn start_status_stop_round_trip() {
    let sb = Sandbox::new();

    let out = sb.dispatch(&["daemon", "status"]).assert().code(3);
    assert_eq!(stdout(out.get_output()).trim(), "not running");
    let out = sb
        .dispatch(&["daemon", "status", "--json"])
        .assert()
        .code(3);
    let status: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(status["running"], false);
    assert_eq!(status["socket"], sb.socket.to_str().unwrap());
    assert!(status["log"].as_str().unwrap().ends_with("daemon.log"));

    let out = sb.dispatch(&["daemon", "start"]).assert().success();
    let started = stdout(out.get_output());
    assert!(started.starts_with("started daemon (pid "), "{started}");
    assert!(socket_exists(&sb.socket));

    let out = sb.dispatch(&["daemon", "start"]).assert().success();
    let again = stdout(out.get_output());
    assert!(again.contains("already running"), "{again}");

    let out = sb
        .dispatch(&["daemon", "status", "--json"])
        .assert()
        .success();
    let status: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let pid = status["server"]["pid"].as_u64().unwrap();
    assert!(started.contains(&format!("pid {pid}")), "{started}");
    assert_eq!(status["clients"], 1);
    assert_eq!(status["open_workspaces"], 0);
    assert_eq!(status["jobs_running"], 0);
    assert_eq!(status["running"], true);
    assert_eq!(status["cli"]["freshness"], "current");
    assert_eq!(sb.lock_pid(), Some(u32::try_from(pid).unwrap()));

    let out = sb.dispatch(&["daemon", "restart"]).assert().success();
    let restarted = stdout(out.get_output());
    assert!(restarted.contains("stopped daemon (pid "), "{restarted}");
    assert!(restarted.contains("started daemon (pid "), "{restarted}");
    let out = sb
        .dispatch(&["daemon", "status", "--json"])
        .assert()
        .success();
    let status: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let pid = status["server"]["pid"].as_u64().unwrap();

    let out = sb.dispatch(&["daemon", "status"]).assert().success();
    let human = stdout(out.get_output());
    assert!(human.starts_with("running\n"), "{human}");
    assert!(human.contains(&format!("pid         {pid}")), "{human}");

    let out = sb.dispatch(&["daemon", "stop"]).assert().success();
    assert!(stdout(out.get_output()).contains("stopped daemon"));
    assert!(!socket_exists(&sb.socket));

    sb.dispatch(&["daemon", "status"]).assert().code(3);
    sb.dispatch(&["daemon", "stop"]).assert().code(3);
}

#[test]
fn bad_idle_timeout_is_a_usage_error() {
    let sb = Sandbox::new();
    sb.dispatch(&["daemon", "run", "--idle-timeout", "soon"])
        .assert()
        .code(2);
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

/// `dispatch run` without `--daemon` uses a running daemon (so the app sees
/// the send), and the daemon keeps the workspace open afterwards.
#[test]
fn run_goes_through_a_running_daemon() {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let sb = Sandbox::new();
    let ws = sb.dir.path().join("ws");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        &ws,
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(MockServer::start());
    runtime.block_on(
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .mount(&server),
    );

    sb.dispatch(&["daemon", "start"]).assert().success();

    let base_url = format!("base_url={}", server.uri());
    let out = sb
        .dispatch(&[
            "run", "health", "-v", "--output", "json", "--var", &base_url,
        ])
        .arg("--workspace")
        .arg(&ws)
        .env_remove("CI")
        .env("NO_COLOR", "1")
        .assert()
        .success();
    let stderr = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(stderr.contains("backend: daemon (pid "), "{stderr}");
    let doc: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(doc["summary"]["backend"], "daemon");
    assert_eq!(doc["results"][0]["status"], 200);

    let out = sb
        .dispatch(&["daemon", "status", "--json"])
        .assert()
        .success();
    let status: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(status["open_workspaces"], 1);

    // The response lives in the daemon: a second client can read it.
    let response_id = doc["results"][0]["response_id"].as_str().unwrap();
    let input = format!(r#"{{"response_id":"{response_id}","body":"text"}}"#);
    let out = sb
        .dispatch(&["call", "response.get", "--daemon", "--input", &input])
        .assert()
        .success();
    let view: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(view["body"], "ok");

    // Detached calls become jobs in the daemon.
    let out = sb
        .dispatch(&["call", "workspace.list", "--detach", "--daemon"])
        .assert()
        .success();
    let job_id = String::from_utf8_lossy(&out.get_output().stdout)
        .trim()
        .to_owned();
    assert!(!job_id.is_empty());
    let mut job = serde_json::Value::Null;
    for _ in 0..50 {
        let out = sb
            .dispatch(&["jobs", "get", &job_id, "--daemon"])
            .assert()
            .success();
        job = serde_json::from_slice(&out.get_output().stdout).unwrap();
        if job["state"] == "succeeded" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["workspaces"].as_array().unwrap().len(), 1);
    sb.dispatch(&["jobs", "list", "--daemon"])
        .assert()
        .success()
        .stdout(predicates::str::contains(job_id.as_str()));

    sb.dispatch(&["daemon", "stop"]).assert().success();
    // Without a daemon (and without --daemon), jobs report "not running".
    sb.dispatch(&["jobs", "list"])
        .env_remove("CI")
        .assert()
        .code(3);
}

fn socket_exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// A daemon started with a test secret store must be the same host as the
/// real one apart from secrets: it once lost the MCP client actions because
/// the CLI kept its own copy of the daemon's host setup.
#[test]
fn test_secret_daemon_has_the_full_daemon_host() {
    let sandbox = Sandbox::new();
    let started = sandbox
        .dispatch(&["daemon", "start"])
        .env("DISPATCHER_SECRETS", "memory")
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");

    let servers = sandbox
        .dispatch(&["call", "mcp.servers", "--daemon"])
        .output()
        .unwrap();
    assert!(servers.status.success(), "{servers:?}");
    let out: serde_json::Value = serde_json::from_slice(&servers.stdout).unwrap();
    assert_eq!(out["servers"], serde_json::json!([]));

    let status = sandbox.dispatch(&["approvals", "list"]).output().unwrap();
    assert!(
        status.status.success(),
        "approvals need the interactive broker: {status:?}"
    );
}

/// Kills a spawned `dispatch` on drop, so a failing test leaves nothing
/// running.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `run --watch` starts the daemon, runs once, re-runs after a request file
/// changes on disk, and exits on Ctrl-C with the last run's code.
#[test]
fn run_watch_reruns_on_change_and_exits_with_the_last_code() {
    use std::io::Read;
    use std::process::Stdio;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use assert_cmd::cargo::CommandCargoExt;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let sb = Sandbox::new();
    let ws = sb.dir.path().join("ws");
    copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
        &ws,
    );
    let home = sb.dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(MockServer::start());
    runtime.block_on(async {
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        Mock::given(path("/broken"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
    });

    let mut cmd = std::process::Command::cargo_bin("dispatch").unwrap();

    // Run as the user, whatever harness runs the tests.

    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        cmd.env_remove(var);
    }
    cmd.env_remove("DISPATCHER_SOCKET")
        .env_remove("RUST_LOG")
        .env("DISPATCHER_MCP_CONFIG", sb.dir.path().join("mcp.toml"))
        .env("DISPATCHER_SECRETS", "env")
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .args(["run", "health", "--watch", "--var"])
        .arg(format!("base_url={}", server.uri()))
        .arg("--workspace")
        .arg(&ws)
        .arg("--socket")
        .arg(&sb.socket)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ChildGuard(cmd.spawn().unwrap());
    let output = Arc::new(Mutex::new(String::new()));
    let reader = {
        let output = Arc::clone(&output);
        let mut stdout = child.0.stdout.take().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stdout.read(&mut buf) {
                if n == 0 {
                    break;
                }
                output
                    .lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        })
    };
    let wait_for = |needle: &str, timeout: Duration| {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if output.lock().unwrap().contains(needle) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    };

    assert!(
        wait_for("✓ 200 GET", Duration::from_secs(30)),
        "first run: {}",
        output.lock().unwrap()
    );
    // Edit until the daemon's watcher (set up as the workspace opens) sees it.
    let file = ws.join("requests/health.toml");
    let mut rerun = false;
    for attempt in 0..10 {
        std::fs::write(
            &file,
            format!(
                "name = \"Health\"\nmethod = \"GET\"\nurl = \"{{{{base_url}}}}/broken?n={attempt}\"\n"
            ),
        )
        .unwrap();
        if wait_for("✗ 500 GET", Duration::from_secs(3)) {
            rerun = true;
            break;
        }
    }
    let text = output.lock().unwrap().clone();
    assert!(rerun, "no re-run after the edit: {text}");
    assert!(text.contains("── changed: health ──"), "{text}");

    let interrupted = std::process::Command::new("kill")
        .args(["-INT", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(interrupted.success());
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "Ctrl-C didn't stop the watch");
        std::thread::sleep(Duration::from_millis(50));
    };
    reader.join().unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    // The last run got a 500: exit 1.
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("watching for changes"), "{stderr}");
    assert!(sb.lock_pid().is_some(), "--watch should start the daemon");
}
