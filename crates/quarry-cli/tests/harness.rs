//! `quarry mcp config --apply` and `quarry setup` against a temp `HOME`
//! with fake `claude`/`codex` scripts on `PATH`: never the real configs.
//! Every harness and agent-detection variable is cleared.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

/// Agent detection, and where harnesses keep their configs.
const CLEARED: &[&str] = &[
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
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GROK_HOME",
    "REX_SESSION",
    "REX_BLOCK",
    "CI",
];

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("bin")).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::create_dir_all(dir.path().join("project")).unwrap();
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// A fake program on `PATH` that appends its arguments to
    /// `<name>.log`.
    fn fake(&self, name: &str) {
        let path = self.dir.path().join("bin").join(name);
        let log = self.dir.path().join(format!("{name}.log"));
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho \"$@\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn log(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{name}.log"))).unwrap_or_default()
    }

    fn quarry(&self) -> Command {
        let mut cmd = Command::cargo_bin("quarry").unwrap();
        for var in CLEARED {
            cmd.env_remove(var);
        }
        cmd.env("HOME", self.home())
            .env("PATH", self.dir.path().join("bin"))
            .env("QUARRY_SECRETS", "memory")
            .env("QUARRY_SOCKET", self.dir.path().join("q.sock"))
            .current_dir(self.dir.path().join("project"));
        cmd
    }
}

fn exe() -> String {
    assert_cmd::cargo::cargo_bin("quarry").display().to_string()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn codex_config_is_merged_once() {
    let h = Home::new();
    let config = h.home().join(".codex/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "# mine\nmodel = \"x\"\n").unwrap();
    h.quarry()
        .args(["mcp", "config", "--client", "codex", "--apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[mcp_servers.quarry]"));
    let text = read(&config);
    assert!(text.starts_with("# mine\nmodel = \"x\"\n"), "{text}");
    assert!(
        text.contains(&format!(
            "[mcp_servers.quarry]\ncommand = \"{}\"\nargs = [\"mcp\"]",
            exe()
        )),
        "{text}"
    );
    h.quarry()
        .args(["mcp", "config", "--client", "codex", "--apply", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("already has the quarry server"));
    assert_eq!(read(&config), text);
}

#[test]
fn without_yes_or_a_terminal_apply_only_prints() {
    let h = Home::new();
    h.quarry()
        .args(["mcp", "config", "--client", "cursor", "--apply"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"quarry\""));
    assert!(!h.home().join(".cursor/mcp.json").exists());
}

#[test]
fn claude_code_goes_through_its_cli() {
    let h = Home::new();
    h.fake("claude");
    h.quarry()
        .args([
            "mcp",
            "config",
            "--client",
            "claude-code",
            "--tools",
            "all",
            "--apply",
            "--yes",
        ])
        .assert()
        .success();
    assert_eq!(
        h.log("claude").trim(),
        format!("mcp add --scope user quarry -- {} mcp --tools all", exe())
    );
}

#[test]
fn project_configs_go_in_the_project() {
    let h = Home::new();
    h.quarry()
        .args([
            "mcp",
            "config",
            "--client",
            "vscode",
            "--apply",
            "--project",
            "--yes",
        ])
        .assert()
        .success();
    let config: Value =
        serde_json::from_str(&read(&h.dir.path().join("project/.vscode/mcp.json"))).unwrap();
    assert_eq!(config["servers"]["quarry"]["type"], "stdio");
    assert_eq!(config["servers"]["quarry"]["args"][0], "mcp");
}

#[test]
fn setup_configures_every_agent_found() {
    let h = Home::new();
    h.quarry()
        .args(["setup", "--print"])
        .assert()
        .success()
        .stdout(predicate::str::contains("none found"));

    h.fake("codex");
    std::fs::create_dir_all(h.home().join(".cursor")).unwrap();
    h.quarry()
        .args(["setup", "--print"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Codex"))
        .stdout(predicate::str::contains(
            "quarry mcp config --client codex --apply",
        ))
        .stdout(predicate::str::contains(
            "quarry mcp config --client cursor --apply",
        ));
    assert!(!h.home().join(".codex/config.toml").exists());

    h.quarry().args(["setup", "--yes"]).assert().success();
    assert!(read(&h.home().join(".codex/config.toml")).contains("[mcp_servers.quarry]"));
    let cursor: Value = serde_json::from_str(&read(&h.home().join(".cursor/mcp.json"))).unwrap();
    assert_eq!(cursor["mcpServers"]["quarry"]["args"][0], "mcp");
    assert_eq!(h.log("codex"), "", "setup never runs codex");
}
