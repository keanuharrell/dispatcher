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
        cmd.env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .args(args)
            .arg("--socket")
            .arg(&self.socket);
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
    assert_eq!(sb.lock_pid(), Some(u32::try_from(pid).unwrap()));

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

fn socket_exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}
