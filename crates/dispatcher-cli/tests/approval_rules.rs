//! `dispatch approvals rules list|add|rm|test`, embedded (`--no-daemon`):
//! rules are files, so no daemon is needed. `HOME` is a temp dir and the
//! policy file is `$DISPATCHER_POLICY`, never the user's.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;
use tempfile::TempDir;

struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn policy(&self) -> PathBuf {
        self.dir.path().join("config/policy.toml")
    }

    fn cwd(&self) -> PathBuf {
        let cwd = self.dir.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        cwd
    }

    fn dispatch(&self, cwd: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        // Run as the user, whatever harness runs the tests.
        for var in dispatcher_cli::agent_caller::DETECTION_VARS {
            cmd.env_remove(var);
        }
        cmd.current_dir(cwd)
            .env("HOME", self.dir.path())
            .env("DISPATCHER_POLICY", self.policy())
            .env("DISPATCHER_SECRETS", "memory")
            .env_remove("DISPATCHER_SOCKET")
            .env_remove("CI")
            .arg("--no-daemon")
            .args(["approvals", "rules"])
            .args(args)
            .assert()
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> Value {
        let out = self
            .dispatch(cwd, args)
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    }
}

fn stdout(a: &assert_cmd::assert::Assert) -> String {
    String::from_utf8(a.get_output().stdout.clone()).unwrap()
}

#[test]
fn add_list_test_and_remove() {
    let env = Env::new();
    let cwd = env.cwd();

    let a = env
        .dispatch(
            &cwd,
            &[
                "add",
                "allow",
                "--host",
                "api.staging.example.com",
                "--method",
                "read",
            ],
        )
        .success();
    assert!(
        stdout(&a).contains("added user:allow-api-staging-example-com"),
        "{}",
        stdout(&a)
    );
    env.dispatch(
        &cwd,
        &[
            "add",
            "ask",
            "--env",
            "prod*",
            "--ask-every-time",
            "--note",
            "production",
            "--first",
        ],
    )
    .success();
    let text = std::fs::read_to_string(env.policy()).unwrap();
    assert!(text.contains("allow_session = false"), "{text}");

    let list = env.json(&cwd, &["list", "--json"]);
    let refs: Vec<&str> = list["rules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["rule"].as_str().unwrap())
        .collect();
    assert_eq!(
        &refs[4..6],
        ["user:ask-prod", "user:allow-api-staging-example-com"]
    );
    let human = stdout(&env.dispatch(&cwd, &[]).success());
    assert!(human.contains("user:ask-prod"), "{human}");
    assert!(human.contains("builtin:loopback"), "{human}");

    // A read to the staging host is allowed by the user rule...
    let t = env.json(
        &cwd,
        &[
            "test",
            "request.send",
            "https://api.staging.example.com/x",
            "--json",
        ],
    );
    assert_eq!(t["decision"], "allow");
    assert_eq!(t["rule"], "user:allow-api-staging-example-com");
    // ...a write asks, and the trace says why the rule didn't match.
    let a = env
        .dispatch(
            &cwd,
            &[
                "test",
                "request.send",
                "https://api.staging.example.com/x",
                "-X",
                "POST",
            ],
        )
        .success();
    let out = stdout(&a);
    assert!(out.starts_with("ask by builtin:ask"), "{out}");
    assert!(out.contains("method POST is not read"), "{out}");
    assert!(
        out.contains("would cover write requests to api.staging.example.com (no environment)"),
        "{out}"
    );
    // The user (not the agent) is shown how to allow it; callers are labels,
    // so the suggestion doesn't pretend to scope by one.
    assert!(
        out.contains(
            "to allow it without asking: dispatch approvals rules add allow --host \
             api.staging.example.com --method write"
        ),
        "{out}"
    );
    assert!(!out.contains("--caller"), "{out}");
    // Local hosts are allowed by default; approvals are never.
    let t = env.json(
        &cwd,
        &["test", "request.send", "http://localhost:3000/h", "--json"],
    );
    assert_eq!(t["rule"], "builtin:loopback");
    let t = env.json(&cwd, &["test", "approval.respond", "--json"]);
    assert_eq!(t["decision"], "deny");
    assert_eq!(t["rule"], "fixed:approvals");
    // The action's side effect comes from its spec: a read is allowed.
    let t = env.json(&cwd, &["test", "request.get", "--json"]);
    assert_eq!(t["rule"], "builtin:reads");

    let a = env.dispatch(&cwd, &["rm", "ask-prod"]).success();
    assert!(
        stdout(&a).contains("removed user:ask-prod"),
        "{}",
        stdout(&a)
    );
    env.dispatch(&cwd, &["rm", "ask-prod"]).code(2);
    env.dispatch(&cwd, &["add", "allow", "--host", "localhost:3000"])
        .code(2)
        .stderr(predicates::str::contains("ports aren't matched"));
}

#[test]
fn test_uses_the_workspace_around_the_current_directory() {
    let env = Env::new();
    let root = env.dir.path().join("ws");
    std::fs::create_dir_all(root.join("environments")).unwrap();
    std::fs::write(
        root.join("dispatcher.toml"),
        "format = 1\nname = \"Shop\"\nid = \"11111111-2222-4333-8444-555555555555\"\n\
         default_environment = \"dev\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("environments/dev.toml"),
        "[vars]\nbase = \"https://api.dev.example.com\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("environments/prod.toml"),
        "[vars]\nbase = \"https://api.example.com\"\n[secrets]\ntoken = {}\n",
    )
    .unwrap();

    let t = env.json(&root, &["test", "request.send", "{{base}}/users", "--json"]);
    assert_eq!(t["decision"], "allow");
    assert_eq!(t["rule"], "builtin:dev-environment-reads");
    assert_eq!(t["request"]["url"], "https://api.dev.example.com/users");

    let t = env.json(
        &root,
        &[
            "test",
            "request.send",
            "{{base}}/users?token={{token}}",
            "--env",
            "prod",
            "--json",
        ],
    );
    assert_eq!(t["decision"], "ask");
    assert_eq!(
        t["request"]["url"],
        "https://api.example.com/users?token={{token}}"
    );
    assert_eq!(t["request"]["workspace"], "Shop");

    // An agent's inline URL in dev isn't vouched for by the environment.
    let t = env.json(
        &root,
        &[
            "test",
            "request.send",
            "https://api.example.com/x",
            "--inline",
            "--json",
        ],
    );
    assert_eq!(t["decision"], "ask");

    // The workspace's own rules tighten.
    std::fs::write(
        root.join("dispatcher.policy.toml"),
        "[[rule]]\nid = \"no-writes\"\nmethod = \"write\"\ndecision = \"deny\"\n",
    )
    .unwrap();
    let t = env.json(
        &root,
        &[
            "test",
            "request.send",
            "{{base}}/users",
            "-X",
            "DELETE",
            "--json",
        ],
    );
    assert_eq!(t["decision"], "deny");
    assert_eq!(t["rule"], "workspace:no-writes");
    let human = stdout(&env.dispatch(&root, &["list"]).success());
    assert!(human.contains("workspace:no-writes"), "{human}");
}
