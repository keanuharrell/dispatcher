//! `dispatch mcp add | servers | reload` against a temp `mcp.toml`
//! (`DISPATCHER_MCP_CONFIG`), with no daemon.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::time::Duration;

use assert_cmd::Command;
use predicates::prelude::*;

fn dispatch(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("dispatch").unwrap();
    // Run as the user, whatever harness runs the tests.
    for var in dispatcher_cli::agent_caller::DETECTION_VARS {
        cmd.env_remove(var);
    }
    cmd.current_dir(dir)
        .env_remove("DISPATCHER_SOCKET")
        .env_remove("RUST_LOG")
        .env("NO_COLOR", "1")
        .env("DISPATCHER_SECRETS", "env")
        .env("DISPATCHER_MCP_CONFIG", dir.join("mcp.toml"))
        .arg("--no-daemon")
        .arg("--socket")
        .arg(dir.join("unused.sock"))
        .args(args)
        .timeout(Duration::from_secs(60));
    cmd
}

#[test]
fn add_edits_the_config_and_keeps_comments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mcp.toml");
    std::fs::write(
        &path,
        "# My servers. Keep this comment.\n[servers.existing]\ncommand = \"x\" # inline\n",
    )
    .unwrap();

    dispatch(
        dir.path(),
        &[
            "mcp",
            "add",
            "github",
            "--env",
            "GITHUB_TOKEN={{secret:github_token}}",
            "--",
            "npx",
            "-y",
            "@modelcontextprotocol/server-github",
        ],
    )
    .assert()
    .success()
    .stderr(predicate::str::contains("added MCP server `github`"));
    dispatch(
        dir.path(),
        &[
            "mcp",
            "add",
            "docs",
            "--url",
            "https://example.com/mcp",
            "--header",
            "Authorization=Bearer {{secret:docs}}",
            "--disabled",
        ],
    )
    .assert()
    .success();

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(
        text.starts_with("# My servers. Keep this comment.\n[servers.existing]"),
        "{text}"
    );
    assert!(text.contains("command = \"x\" # inline"), "{text}");
    assert!(
        text.contains(r#"args = ["-y", "@modelcontextprotocol/server-github"]"#),
        "{text}"
    );
    assert!(
        text.contains(r#"GITHUB_TOKEN = "{{secret:github_token}}""#),
        "{text}"
    );
    assert!(
        text.contains(r#"Authorization = "Bearer {{secret:docs}}""#),
        "{text}"
    );
    assert!(text.contains("enabled = false"), "{text}");

    // Without a daemon, `servers` shows the config.
    let out = dispatch(dir.path(), &["mcp", "servers", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let out: serde_json::Value = serde_json::from_slice(&out).unwrap();
    let status = |name: &str| {
        out["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status("github"), "not_running");
    assert_eq!(status("docs"), "disabled");
    dispatch(dir.path(), &["mcp", "servers"])
        .assert()
        .success()
        .stdout(predicate::str::contains("NAME").and(predicate::str::contains("not_running")));
}

#[test]
fn add_needs_a_transport_and_reload_needs_the_daemon() {
    let dir = tempfile::tempdir().unwrap();
    dispatch(dir.path(), &["mcp", "add", "x"]).assert().code(2);
    dispatch(
        dir.path(),
        &["mcp", "add", "x", "--url", "http://x", "--", "cmd"],
    )
    .assert()
    .code(2);
    dispatch(dir.path(), &["mcp", "add", "x", "--env", "A", "--", "cmd"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("NAME=VALUE"));
    assert!(!dir.path().join("mcp.toml").exists());

    dispatch(dir.path(), &["mcp", "reload"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("daemon"));
}
