//! `dispatch secret set|list|rm`, and `DISPATCHER_SECRET_*` coming from the
//! caller's shell rather than the daemon's, against a real daemon on a temp
//! socket (secrets in memory or env only: never the keychain), a temp HOME
//! and a temp copy of `tests/fixtures/basic`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VALUE: &str = "s3cret-value-0123456789";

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

/// A workspace and a private daemon socket; the daemon is stopped on drop.
struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/basic"),
            &dir.path().join("ws"),
        );
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        Self { dir }
    }

    fn ws(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn socket(&self) -> PathBuf {
        self.dir.path().join("d.sock")
    }

    /// `dispatch <args>` in the workspace, talking to the sandbox's daemon
    /// if one runs. No DISPATCHER_SECRET_* from the test's own environment.
    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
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
            .env("PATH", "")
            .env("NO_COLOR", "1")
            .env("DISPATCHER_MCP_CONFIG", self.dir.path().join("mcp.toml"))
            .arg("--socket")
            .arg(self.socket())
            .args(args)
            .timeout(Duration::from_secs(60));
        cmd
    }

    /// Starts the daemon with `DISPATCHER_SECRETS=<store>` and `env` as its
    /// own environment.
    fn start_daemon(&self, store: &str, env: &[(&str, &str)]) {
        let mut cmd = self.dispatch(&["daemon", "start"]);
        cmd.env("DISPATCHER_SECRETS", store);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.assert().success();
    }

    fn file(&self, rel: &str) -> String {
        std::fs::read_to_string(self.ws().join(rel)).unwrap()
    }

    /// Every file under the sandbox (workspace, HOME, daemon log, audit
    /// log) that contains `needle`.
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
        let _ = self.dispatch(&["daemon", "stop"]).output();
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

#[test]
fn set_list_and_remove_by_name_from_inside_the_workspace() {
    let sb = Sandbox::new();
    sb.start_daemon("memory", &[]);

    // Never from argv.
    let out = sb
        .dispatch(&["secret", "set", "token", VALUE])
        .assert()
        .code(2);
    assert!(stderr(&out).contains("shell history"), "{}", stderr(&out));

    // From stdin; `token` is already declared in dev, the default.
    let out = sb
        .dispatch(&["secret", "set", "token"])
        .write_stdin(format!("{VALUE}\n"))
        .assert()
        .success();
    let err = stderr(&out);
    assert!(err.contains("stored secret token for dev"), "{err}");
    assert!(!err.contains("declared in"), "{err}");

    // A new name is declared in the environment file, comments kept.
    let out = sb
        .dispatch(&[
            "secret",
            "set",
            "api_key",
            "--env",
            "prod",
            "--description",
            "Partner API",
        ])
        .write_stdin("k-1")
        .assert()
        .success();
    assert!(
        stderr(&out).contains("declared in environments/prod.toml"),
        "{}",
        stderr(&out)
    );
    let prod = sb.file("environments/prod.toml");
    assert!(prod.contains("api_key"), "{prod}");
    assert!(prod.contains("Partner API"), "{prod}");
    assert!(!prod.contains("k-1"), "{prod}");

    let out = sb.dispatch(&["secret", "list"]).assert().success();
    let text = stdout(&out);
    assert!(text.contains("dev   token     memory"), "{text}");
    assert!(
        text.contains("dev   password  not set (dispatch secret set password --env dev)"),
        "{text}"
    );
    assert!(text.contains("prod  api_key   memory"), "{text}");
    let doc: Value = serde_json::from_str(&stdout(
        &sb.dispatch(&["secret", "list", "--env", "dev", "--json"])
            .assert()
            .success(),
    ))
    .unwrap();
    assert_eq!(doc["secrets"].as_array().unwrap().len(), 2);

    // The stored value resolves.
    let out = sb
        .dispatch(&[
            "export",
            "curl",
            "users/list-users",
            "--resolve",
            "--reveal-secrets",
        ])
        .assert()
        .success();
    assert!(stdout(&out).contains(VALUE), "{}", stdout(&out));

    // rm, then rm --undeclare.
    let out = sb
        .dispatch(&["secret", "rm", "api_key", "--env", "prod"])
        .assert()
        .success();
    assert!(stderr(&out).contains("still declared"), "{}", stderr(&out));
    let text = stdout(
        &sb.dispatch(&["secret", "list", "--env", "prod"])
            .assert()
            .success(),
    );
    assert!(text.contains("api_key  not set"), "{text}");
    sb.dispatch(&["secret", "rm", "api_key", "--env", "prod", "--undeclare"])
        .assert()
        .success();
    assert!(!sb.file("environments/prod.toml").contains("api_key"));

    // Unknown environment, bad name.
    let out = sb
        .dispatch(&["secret", "set", "token", "--env", "staging"])
        .write_stdin("x")
        .assert()
        .code(2);
    assert!(
        stderr(&out).contains("available: dev, prod"),
        "{}",
        stderr(&out)
    );
    sb.dispatch(&["secret", "set", "not a name"])
        .write_stdin("x")
        .assert()
        .code(2);

    // The value is nowhere on disk: not in the workspace, the daemon log or
    // the audit log.
    assert_eq!(sb.files_containing(VALUE), Vec::<PathBuf>::new());
}

#[test]
fn without_a_keychain_set_says_what_to_do() {
    let sb = Sandbox::new();
    let out = sb
        .dispatch(&["--no-daemon", "secret", "set", "token"])
        .env("DISPATCHER_SECRETS", "env")
        .write_stdin("x")
        .assert()
        .code(2);
    let err = stderr(&out);
    assert!(err.starts_with("error: cannot store token"), "{err}");
    assert!(err.contains("No OS keychain is available here"), "{err}");
    assert!(err.contains("set DISPATCHER_SECRET_TOKEN instead"), "{err}");
    // One error line, no log lines before it.
    assert!(!err.contains("WARN"), "{err}");

    let out = sb
        .dispatch(&["--no-daemon", "secret", "rm", "token"])
        .env("DISPATCHER_SECRETS", "env")
        .assert()
        .code(2);
    let err = stderr(&out);
    assert!(err.contains("cannot remove token"), "{err}");
    assert!(err.contains("set DISPATCHER_SECRET_TOKEN instead"), "{err}");
}

#[test]
fn secret_env_vars_come_from_the_caller_not_the_daemon() {
    let sb = Sandbox::new();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let server = runtime.block_on(MockServer::start());
    runtime.block_on(
        Mock::given(method("GET"))
            .and(path("/users"))
            .and(header("authorization", "Bearer caller-value"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server),
    );
    let dev = sb.ws().join("environments/dev.toml");
    let text = std::fs::read_to_string(&dev).unwrap();
    std::fs::write(&dev, text.replace("http://localhost:8080", &server.uri())).unwrap();

    // The daemon's own environment has another value.
    sb.start_daemon("env", &[("DISPATCHER_SECRET_TOKEN", "daemon-value")]);

    // The caller's value wins (the mock only answers 200 to it).
    let out = sb
        .dispatch(&["--daemon", "run", "users/list-users"])
        .env("DISPATCHER_SECRET_TOKEN", "caller-value")
        .assert()
        .success();
    assert!(stdout(&out).contains("200 GET"), "{}", stdout(&out));

    // Unset in the caller's shell: missing, as without a daemon, never the
    // daemon's value.
    let out = sb
        .dispatch(&["--daemon", "run", "users/list-users"])
        .assert()
        .code(2);
    assert!(
        stdout(&out).contains("missing variables: token"),
        "{}",
        stdout(&out)
    );
    let out = sb
        .dispatch(&["--no-daemon", "run", "users/list-users"])
        .env("DISPATCHER_SECRETS", "env")
        .assert()
        .code(2);
    assert!(
        stdout(&out).contains("missing variables: token"),
        "{}",
        stdout(&out)
    );

    // `secret list` reports the source the caller would get.
    let text = stdout(
        &sb.dispatch(&["--daemon", "secret", "list", "--env", "dev"])
            .env("DISPATCHER_SECRET_TOKEN", "caller-value")
            .assert()
            .success(),
    );
    assert!(
        text.contains("token     env DISPATCHER_SECRET_TOKEN"),
        "{text}"
    );
    let text = stdout(
        &sb.dispatch(&["--daemon", "secret", "list", "--env", "dev"])
            .assert()
            .success(),
    );
    assert!(text.contains("token     not set"), "{text}");

    // Forwarded values are never logged or audited.
    sb.dispatch(&["--daemon", "-v", "run", "users/list-users"])
        .env("DISPATCHER_SECRET_TOKEN", "caller-value")
        .assert()
        .success();
    assert_eq!(sb.files_containing("caller-value"), Vec::<PathBuf>::new());
}

#[test]
fn values_pasted_into_names_or_bodies_stay_out_of_output_and_files() {
    let sb = Sandbox::new();
    let out = sb
        .dispatch(&["--no-daemon", "secret", "set", "token=SEKRIT3"])
        .env("DISPATCHER_SECRETS", "memory")
        .assert()
        .code(2);
    let err = stderr(&out);
    assert!(!err.contains("SEKRIT3"), "{err}");
    assert!(err.contains("dispatch secret set token"), "{err}");

    // Nothing listens on port 9: the save happens before the send fails.
    let out = sb
        .dispatch(&[
            "--no-daemon",
            "post",
            "http://u:pw123@127.0.0.1:9/login",
            "username=a",
            "password=hunter2",
            "--save",
            "login",
        ])
        .env("DISPATCHER_SECRETS", "memory")
        .assert()
        .code(1);
    let err = stderr(&out);
    assert!(!err.contains("pw123"), "{err}");
    assert!(
        err.contains("saved body password as {{password}} (not stored)"),
        "{err}"
    );
    sb.dispatch(&[
        "--no-daemon",
        "post",
        "http://127.0.0.1:9/token",
        "-d",
        "grant_type=cc&client_secret=SEKRIT",
        "--save",
        "token",
    ])
    .env("DISPATCHER_SECRETS", "memory")
    .assert()
    .code(1);
    for leaked in ["hunter2", "pw123", "SEKRIT"] {
        assert_eq!(
            sb.files_containing(leaked),
            Vec::<PathBuf>::new(),
            "{leaked}"
        );
    }
}
