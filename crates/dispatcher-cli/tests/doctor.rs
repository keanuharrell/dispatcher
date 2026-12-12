//! `dispatch doctor`: its text and JSON output, against wiremock and a
//! closed port, embedded (`--no-daemon`), with no proxy variables.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::MockServer;

struct Env {
    dir: TempDir,
    server: MockServer,
    _runtime: tokio::runtime::Runtime,
}

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["plain", "home", "ws/environments"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        std::fs::write(
            dir.path().join("ws/dispatcher.toml"),
            "format = 1\nname = \"W\"\nid = \"5d3c1b2a-0f9e-4d8c-b7a6-9e8d7c6b5a4f\"\n\
             default_environment = \"work\"\n",
        )
        .unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        Self {
            dir,
            server,
            _runtime: runtime,
        }
    }

    fn environment(&self, network: &str) {
        std::fs::write(
            self.dir.path().join("ws/environments/work.toml"),
            format!("[network]\n{network}"),
        )
        .unwrap();
    }

    fn dispatch_in(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        cmd.current_dir(cwd);
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        for var in dispatcher_core::network::PROXY_ENV_VARS {
            cmd.env_remove(var);
        }
        // Run as the user whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.env_remove("DISPATCHER_SOCKET")
            .env_remove("RUST_LOG")
            .env_remove("CI")
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home/.config"))
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .arg("--no-daemon")
            .arg("--socket")
            .arg(self.dir.path().join("unused.sock"))
            .args(args)
            .timeout(Duration::from_secs(60));
        cmd
    }

    fn plain(&self) -> PathBuf {
        self.dir.path().join("plain")
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

#[test]
fn a_reachable_url_passes_every_step() {
    let env = Env::new();
    env.environment("proxy = \"none\"\n");
    let url = format!("{}/health", env.server.uri());
    let out = env
        .dispatch_in(&env.ws(), &["doctor", &url])
        .assert()
        .success();
    let text = stdout(&out);
    assert!(
        text.starts_with(&format!("Checking {url} (environment work)")),
        "{text}"
    );
    assert!(
        text.contains("direct: no proxy applies to 127.0.0.1"),
        "{text}"
    );
    assert!(text.contains("ok    dns"), "{text}");
    assert!(text.contains("ok    tcp"), "{text}");
    assert!(text.contains("HEAD answered 404"), "{text}");
    assert!(text.contains("No problems found."), "{text}");
}

#[test]
fn a_closed_port_fails_with_a_hint() {
    let env = Env::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let out = env
        .dispatch_in(
            &env.plain(),
            &["doctor", &format!("127.0.0.1:{port}/x"), "--timeout", "5"],
        )
        .env("NO_PROXY", "127.0.0.1")
        .assert()
        .code(1);
    let text = stdout(&out);
    assert!(
        text.contains(&format!("Checking http://127.0.0.1:{port}/x")),
        "{text}"
    );
    assert!(text.contains("FAIL  tcp"), "{text}");
    assert!(text.contains("refused"), "{text}");
    assert!(text.contains("→ Nothing listens on port"), "{text}");
    assert!(text.contains("skip  http"), "{text}");
    assert!(text.contains("NO_PROXY=127.0.0.1"), "{text}");
}

#[test]
fn json_reports_the_environment_files() {
    let env = Env::new();
    env.environment("ca_file = \"certs/missing.pem\"\n");
    let out = env
        .dispatch_in(&env.ws(), &["doctor", "--json"])
        .assert()
        .code(1);
    let report: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(report["ok"], false, "{report}");
    assert_eq!(report["environment"], "work", "{report}");
    let ca = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "ca_file")
        .unwrap();
    assert_eq!(ca["status"], "fail", "{report}");
    assert!(
        ca["summary"]
            .as_str()
            .unwrap()
            .contains("certs/missing.pem"),
        "{report}"
    );
}

#[test]
fn a_plain_proxy_password_is_a_usage_error() {
    let env = Env::new();
    env.environment("proxy = \"http://me:hunter2@proxy.corp.test:8080\"\n");
    let out = env.dispatch_in(&env.ws(), &["doctor"]).assert().code(2);
    let err = String::from_utf8_lossy(&out.get_output().stderr).into_owned();
    assert!(err.contains("{{proxy_password}}"), "{err}");
    assert!(!err.contains("hunter2"), "{err}");
}
