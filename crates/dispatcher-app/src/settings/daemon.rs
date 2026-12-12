//! The daemon's lifecycle from the Settings window, through the bundled
//! `dispatch` (ARCHITECTURE.md §7): `daemon status --json`, `daemon
//! start|stop|restart`, and `mcp config`.
//!
//! These aren't registry actions on purpose: the registry lives in the
//! daemon, so it can't start a daemon that isn't running, and stopping it
//! ends the very connection the call came in on. The app already starts
//! the daemon with `dispatch daemon start` at launch; Settings runs the same
//! commands a user would, so the behavior stays in the CLI. Each runs on a
//! thread of its own and returns a future any executor can await.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use futures::future::{BoxFuture, FutureExt as _};
use serde::Deserialize;

/// `dispatch daemon status --json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct DaemonInfo {
    pub running: bool,
    #[serde(default)]
    pub server: Option<Server>,
    #[serde(default)]
    pub uptime_ms: u64,
    #[serde(default)]
    pub clients: usize,
    #[serde(default)]
    pub open_workspaces: Option<usize>,
    #[serde(default)]
    pub jobs_running: usize,
    #[serde(default)]
    pub socket: Option<PathBuf>,
    #[serde(default)]
    pub log: Option<PathBuf>,
    #[serde(default)]
    pub cli: Option<Cli>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Server {
    pub version: String,
    pub pid: u32,
    #[serde(default)]
    pub build_id: Option<String>,
    #[serde(default)]
    pub exe: Option<PathBuf>,
}

/// The `dispatch` that answered, and how the daemon compares to it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Cli {
    pub version: String,
    pub build_id: String,
    /// `current`, `outdated`, `newer` or `unordered`; absent when no
    /// daemon runs.
    #[serde(default)]
    pub freshness: Option<String>,
}

impl DaemonInfo {
    /// The daemon runs an older build than the app's `dispatch`: restarting
    /// it finishes an update.
    pub fn outdated(&self) -> bool {
        self.cli
            .as_ref()
            .and_then(|c| c.freshness.as_deref())
            .is_some_and(|f| f == "outdated" || f == "unordered")
    }

    /// `0.1.0+abc123`.
    pub fn build_label(&self) -> Option<String> {
        self.server.as_ref().map(|s| match &s.build_id {
            Some(id) => format!("{}+{id}", s.version),
            None => format!("{} (unknown build)", s.version),
        })
    }
}

/// Parses `daemon status --json` (also printed, with exit 3, when no daemon
/// runs).
pub fn parse_status(stdout: &[u8]) -> Result<DaemonInfo, String> {
    serde_json::from_slice(stdout).map_err(|e| {
        format!(
            "unexpected `dispatch daemon status --json` output ({e}): {}",
            String::from_utf8_lossy(stdout).trim()
        )
    })
}

/// What a `dispatch` run printed.
#[derive(Clone, Debug)]
pub struct Output {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Output {
    /// stdout as text, or stderr as the error when the exit code isn't 0.
    pub fn text(self) -> Result<String, String> {
        if self.code == Some(0) {
            Ok(String::from_utf8_lossy(&self.stdout).into_owned())
        } else {
            let err = self.stderr.trim();
            Err(if err.is_empty() {
                format!("dispatch exited with {:?}", self.code)
            } else {
                err.lines().last().unwrap_or(err).to_owned()
            })
        }
    }
}

/// Runs `exe --socket <socket> args...` on its own thread.
pub fn run(
    exe: &Path,
    socket: Option<&Path>,
    args: &[&str],
) -> BoxFuture<'static, Result<Output, String>> {
    let mut command = Command::new(exe);
    if let Some(socket) = socket {
        command.arg("--socket").arg(socket);
    }
    command
        .args(args)
        .stdin(Stdio::null())
        // Plain text for messages.
        .env("NO_COLOR", "1");
    let (tx, rx) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("dispatcher-settings".into())
        .spawn(move || {
            let result = output_retrying_busy(&mut command)
                .map(|o| Output {
                    code: o.status.code(),
                    stdout: o.stdout,
                    stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
                })
                .map_err(|e| format!("cannot run dispatch: {e}"));
            let _ = tx.send(result);
        });
    async move {
        spawned.map_err(|e| format!("cannot start a thread: {e}"))?;
        rx.await.map_err(|_| "dispatch did not answer".to_owned())?
    }
    .boxed()
}

/// `command.output()`, retried a few times on `ETXTBSY`: on Linux, an
/// executable written moments ago (an update, a test's stand-in) can still
/// be open for writing in a child another thread is forking.
fn output_retrying_busy(command: &mut Command) -> std::io::Result<std::process::Output> {
    let mut attempt = 0;
    loop {
        match command.output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            other => return other,
        }
    }
}

/// `daemon status --json`.
pub fn status(exe: &Path, socket: Option<&Path>) -> BoxFuture<'static, Result<DaemonInfo, String>> {
    let run = run(exe, socket, &["daemon", "status", "--json"]);
    async move {
        let out = run.await?;
        // 0: running; 3: not running (still JSON).
        match out.code {
            Some(0) | Some(3) => parse_status(&out.stdout),
            _ => Err(out.text().err().unwrap_or_default()),
        }
    }
    .boxed()
}

/// What the Daemon section's buttons do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Start,
    Stop,
    Restart,
}

impl Control {
    pub fn verb(self) -> &'static str {
        match self {
            Control::Start => "start",
            Control::Stop => "stop",
            Control::Restart => "restart",
        }
    }

    /// Shown while it runs.
    pub fn progress(self) -> &'static str {
        match self {
            Control::Start => "Starting…",
            Control::Stop => "Stopping…",
            Control::Restart => "Restarting…",
        }
    }
}

/// `daemon start|stop|restart`; its stdout on success.
pub fn control(
    exe: &Path,
    socket: Option<&Path>,
    what: Control,
) -> BoxFuture<'static, Result<String, String>> {
    let run = run(exe, socket, &["daemon", what.verb()]);
    async move {
        let out = run.await?;
        // `stop` with nothing running exits 3: that's fine here.
        if what == Control::Stop && out.code == Some(3) {
            return Ok("not running".to_owned());
        }
        out.text().map(|s| s.trim().to_owned())
    }
    .boxed()
}

/// `mcp config --client <client> [--http]`: the snippet, plus the hint
/// `dispatch` prints on stderr (where to paste it).
pub fn mcp_config(
    exe: &Path,
    socket: Option<&Path>,
    client: &str,
    http: bool,
) -> BoxFuture<'static, Result<(Option<String>, String), String>> {
    let mut args = vec!["mcp", "config", "--client", client];
    if http {
        args.push("--http");
    }
    let run = run(exe, socket, &args);
    async move {
        let out = run.await?;
        let hint = out
            .stderr
            .lines()
            .map(|l| l.trim_start_matches('#').trim())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let hint = (!hint.is_empty()).then_some(hint);
        out.text().map(|text| (hint, text))
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_running_and_stopped() {
        let running = br#"{
            "server": {"name": "dispatcher", "version": "0.1.0", "pid": 42, "build_id": "abc", "exe": "/bin/dispatch"},
            "uptime_ms": 61000, "clients": 2, "open_workspaces": 1, "jobs_running": 0,
            "running": true, "socket": "/run/d.sock", "log": "/run/d.log",
            "cli": {"version": "0.1.0", "build_id": "def", "exe": "/bin/dispatch", "freshness": "outdated"}
        }"#;
        let info = parse_status(running).unwrap();
        assert!(info.running && info.outdated());
        assert_eq!(info.build_label().as_deref(), Some("0.1.0+abc"));
        assert_eq!(info.server.unwrap().pid, 42);
        assert_eq!(info.log.as_deref(), Some(Path::new("/run/d.log")));

        let stopped = br#"{"running": false, "socket": "/run/d.sock", "log": "/run/d.log", "cli": {"version": "0.1.0", "build_id": "def", "exe": null}}"#;
        let info = parse_status(stopped).unwrap();
        assert!(!info.running && !info.outdated() && info.server.is_none());

        assert!(parse_status(b"not running").is_err());
    }

    #[test]
    fn errors_use_the_last_stderr_line() {
        let out = Output {
            code: Some(1),
            stdout: Vec::new(),
            stderr: "warning: x\nerror: the daemon did not stop\n".into(),
        };
        assert_eq!(out.text().unwrap_err(), "error: the daemon did not stop");
    }
}
