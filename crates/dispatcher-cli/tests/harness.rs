//! Coding-harness setup end to end: `mcp config --apply`, `skill install`,
//! `setup --yes` and `approvals watch --rex`.
//!
//! Every test runs with a temp `HOME`, a `PATH` holding only fake `claude`,
//! `codex`, `grok` and `rex` scripts (which record their arguments), and the
//! harness env vars removed, so the real configs are never touched.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;

const SOCKET: &str = "sock dir/d.sock";

struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The socket's directory has a space: argv must survive it (Rex).
        for sub in ["home", "bin", "project/.git", "sock dir"] {
            std::fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn project(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    /// A fake program on PATH that appends `NAME ARGS` to `calls.log`.
    fn fake(&self, name: &str) {
        let path = self.path("bin").join(name);
        let log = self.path("calls.log");
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A fake program that writes each argument on its own line to
    /// `<name>.argv`.
    fn fake_argv(&self, name: &str) {
        let path = self.path("bin").join(name);
        let log = self.path(&format!("{name}.argv"));
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.path("calls.log")).unwrap_or_default()
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.path(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.path(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn dispatch(&self, args: &[&str]) -> Command {
        let mut cmd = Command::cargo_bin("dispatch").unwrap();
        cmd.current_dir(self.project())
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.path("bin"))
            .env("NO_COLOR", "1")
            .env("DISPATCHER_SECRETS", "env")
            .env("DISPATCHER_MCP_CONFIG", self.path("mcp.toml"))
            .arg("--socket")
            .arg(self.path(SOCKET))
            .args(args)
            .timeout(Duration::from_secs(60));
        cmd
    }
}

fn stdout(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stdout).into_owned()
}

fn stderr(out: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&out.get_output().stderr).into_owned()
}

/// The `dispatch` binary path the configs point at.
fn exe() -> String {
    assert_cmd::cargo::cargo_bin("dispatch")
        .display()
        .to_string()
}

#[test]
fn apply_without_yes_and_without_a_terminal_only_prints() {
    let sb = Sandbox::new();
    let out = sb
        .dispatch(&["mcp", "config", "--client", "cursor", "--apply"])
        .assert()
        .success();
    assert!(stdout(&out).contains("+++ "), "{}", stdout(&out));
    assert!(stderr(&out).contains("--yes"), "{}", stderr(&out));
    assert!(!sb.home().join(".cursor/mcp.json").exists());
}

#[test]
fn codex_and_grok_configs_are_merged_into_toml() {
    let sb = Sandbox::new();
    sb.write(
        "home/.codex/config.toml",
        "# my settings\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"o\"\n",
    );
    sb.dispatch(&["mcp", "config", "--client", "codex", "--apply", "--yes"])
        .assert()
        .success();
    let text = sb.read("home/.codex/config.toml");
    assert!(
        text.starts_with("# my settings\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"o\"\n"),
        "{text}"
    );
    let doc: toml_edit::DocumentMut = text.parse().unwrap();
    let entry = &doc["mcp_servers"]["dispatcher"];
    assert_eq!(entry["command"].as_str(), Some(exe().as_str()));
    assert_eq!(
        entry["args"].as_array().unwrap().get(0).unwrap().as_str(),
        Some("mcp")
    );

    // Again: nothing changes.
    let out = sb
        .dispatch(&["mcp", "config", "--client", "codex", "--apply", "--yes"])
        .assert()
        .success();
    assert!(stdout(&out).contains("already has"), "{}", stdout(&out));
    assert_eq!(sb.read("home/.codex/config.toml"), text);

    // $GROK_HOME moves Grok's file; --project writes .grok/config.toml.
    sb.dispatch(&["mcp", "config", "--client", "grok", "--apply", "--yes"])
        .env("GROK_HOME", sb.path("grokhome"))
        .assert()
        .success();
    assert!(
        sb.read("grokhome/config.toml")
            .contains("[mcp_servers.dispatcher]")
    );
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "grok",
        "--apply",
        "--project",
        "--yes",
    ])
    .assert()
    .success();
    assert!(
        sb.read("project/.grok/config.toml")
            .contains("args = [\"mcp\"]")
    );
}

#[test]
fn json_configs_keep_the_users_content() {
    let sb = Sandbox::new();
    let mine = "{\n  \"zzz\": 1,\n  \"mcpServers\": {\n    \"github\": { \"command\": \"gh-mcp\" }\n  }\n}\n";
    sb.write("home/.cursor/mcp.json", mine);
    sb.dispatch(&["mcp", "config", "--client", "cursor", "--apply", "--yes"])
        .assert()
        .success();
    let text = sb.read("home/.cursor/mcp.json");
    assert!(
        text.starts_with(
            "{\n  \"zzz\": 1,\n  \"mcpServers\": {\n    \"github\": { \"command\": \"gh-mcp\" },\n"
        ),
        "{text}"
    );
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(
        v["mcpServers"]["dispatcher"],
        json!({ "command": exe(), "args": ["mcp"] })
    );

    // VS Code: project only, `servers` with a type.
    sb.dispatch(&["mcp", "config", "--client", "vscode", "--apply", "--yes"])
        .assert()
        .code(2);
    sb.dispatch(&[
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
    let v: Value = serde_json::from_str(&sb.read("project/.vscode/mcp.json")).unwrap();
    assert_eq!(v["servers"]["dispatcher"]["type"], "stdio");

    // generic has no file.
    sb.dispatch(&["mcp", "config", "--apply", "--yes"])
        .assert()
        .code(2);
}

#[test]
fn claude_code_uses_the_claude_cli_when_present() {
    let sb = Sandbox::new();
    sb.fake("claude");
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--apply",
        "--yes",
    ])
    .assert()
    .success();
    assert_eq!(
        sb.calls(),
        format!("claude mcp add --scope user dispatcher -- {} mcp\n", exe())
    );

    // A different entry already there: remove, then add.
    sb.write(
        "home/.claude.json",
        r#"{"mcpServers": {"dispatcher": {"type": "stdio", "command": "/old/dispatch", "args": ["mcp"]}}}"#,
    );
    std::fs::remove_file(sb.path("calls.log")).unwrap();
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--apply",
        "--yes",
    ])
    .assert()
    .success();
    let calls = sb.calls();
    assert!(
        calls.starts_with("claude mcp remove --scope user dispatcher\nclaude mcp add"),
        "{calls}"
    );

    // The right entry: nothing to run.
    sb.write(
        "home/.claude.json",
        &format!(
            r#"{{"mcpServers": {{"dispatcher": {{"type": "stdio", "command": "{}", "args": ["mcp"], "env": {{}}}}}}}}"#,
            exe()
        ),
    );
    std::fs::remove_file(sb.path("calls.log")).unwrap();
    let out = sb
        .dispatch(&[
            "mcp",
            "config",
            "--client",
            "claude-code",
            "--apply",
            "--yes",
        ])
        .assert()
        .success();
    assert!(stdout(&out).contains("already has"), "{}", stdout(&out));
    assert_eq!(sb.calls(), "");
}

#[test]
fn claude_code_http_writes_the_file_not_the_cli_argv() {
    let sb = Sandbox::new();
    sb.fake("claude");
    // The token the daemon would have created.
    sb.write("sock dir/mcp-token", "s3cret\n");
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--http",
        "--apply",
        "--yes",
    ])
    .assert()
    .success();
    assert_eq!(
        sb.calls(),
        "",
        "the token must not go on claude's command line"
    );
    let v: Value = serde_json::from_str(&sb.read("home/.claude.json")).unwrap();
    assert_eq!(
        v["mcpServers"]["dispatcher"]["headers"]["Authorization"],
        "Bearer s3cret"
    );
    let mode = std::fs::metadata(sb.home().join(".claude.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn configs_are_written_through_symlinks() {
    let sb = Sandbox::new();
    sb.write("dotfiles/cursor-mcp.json", "{}\n");
    std::fs::create_dir_all(sb.home().join(".cursor")).unwrap();
    std::os::unix::fs::symlink(
        sb.path("dotfiles/cursor-mcp.json"),
        sb.home().join(".cursor/mcp.json"),
    )
    .unwrap();
    sb.dispatch(&["mcp", "config", "--client", "cursor", "--apply", "--yes"])
        .assert()
        .success();
    let link = std::fs::symlink_metadata(sb.home().join(".cursor/mcp.json")).unwrap();
    assert!(link.file_type().is_symlink());
    assert!(
        sb.read("dotfiles/cursor-mcp.json")
            .contains("\"dispatcher\"")
    );
}

#[test]
fn claude_code_without_its_cli_edits_the_json() {
    let sb = Sandbox::new();
    sb.write(
        "home/.claude.json",
        "{\n  \"numStartups\": 3,\n  \"projects\": {}\n}\n",
    );
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--apply",
        "--yes",
    ])
    .assert()
    .success();
    let text = sb.read("home/.claude.json");
    assert!(
        text.starts_with("{\n  \"numStartups\": 3,\n  \"projects\": {},\n  \"mcpServers\""),
        "{text}"
    );
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["mcpServers"]["dispatcher"]["type"], "stdio");

    // --project: .mcp.json at the git root, even from a subdirectory.
    std::fs::create_dir_all(sb.project().join("src/deep")).unwrap();
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--apply",
        "--project",
        "--yes",
    ])
    .current_dir(sb.project().join("src/deep"))
    .assert()
    .success();
    let v: Value = serde_json::from_str(&sb.read("project/.mcp.json")).unwrap();
    assert_eq!(v["mcpServers"]["dispatcher"]["command"], exe());

    // $CLAUDE_CONFIG_DIR moves the user file.
    sb.dispatch(&[
        "mcp",
        "config",
        "--client",
        "claude-code",
        "--apply",
        "--yes",
    ])
    .env("CLAUDE_CONFIG_DIR", sb.path("cc"))
    .assert()
    .success();
    assert!(sb.read("cc/.claude.json").contains("\"dispatcher\""));
}

/// The body of a SKILL.md (after the frontmatter).
fn skill_body(text: &str) -> &str {
    text.split_once("\n---\n\n").expect("frontmatter").1
}

#[test]
fn skills_are_installed_for_each_harness() {
    let sb = Sandbox::new();
    // Nothing found and no --harness.
    let out = sb.dispatch(&["skill", "install", "--yes"]).assert().code(2);
    assert!(stderr(&out).contains("--harness"), "{}", stderr(&out));

    let guide = stdout(&sb.dispatch(&["help", "agents"]).assert().success());
    sb.dispatch(&[
        "skill",
        "install",
        "--harness",
        "claude-code",
        "--harness",
        "codex",
        "--harness",
        "grok",
        "--yes",
    ])
    .assert()
    .success();
    for rel in [
        "home/.claude/skills/dispatch/SKILL.md",
        "home/.agents/skills/dispatch/SKILL.md",
        "home/.grok/skills/dispatch/SKILL.md",
    ] {
        let text = sb.read(rel);
        assert!(
            text.starts_with("---\nname: dispatch\ndescription: "),
            "{rel}"
        );
        assert_eq!(skill_body(&text), guide, "{rel}");
    }
    let show = stdout(&sb.dispatch(&["skill", "show"]).assert().success());
    assert_eq!(show, sb.read("home/.claude/skills/dispatch/SKILL.md"));

    sb.dispatch(&[
        "skill",
        "install",
        "--harness",
        "claude-code",
        "--project",
        "--yes",
    ])
    .assert()
    .success();
    assert!(
        sb.project()
            .join(".claude/skills/dispatch/SKILL.md")
            .exists()
    );

    // A skill file dispatch didn't write is neither replaced nor removed.
    sb.write(
        "home/.agents/skills/dispatch/SKILL.md",
        "---\nname: dispatch\ndescription: my own notes\n---\n\nMine.\n",
    );
    let out = sb
        .dispatch(&["skill", "install", "--harness", "codex", "--yes"])
        .assert()
        .code(1);
    assert!(stderr(&out).contains("--force"), "{}", stderr(&out));
    sb.dispatch(&["skill", "uninstall", "--harness", "codex", "--yes"])
        .assert()
        .code(1);
    // setup --yes doesn't force either.
    sb.fake("codex");
    sb.dispatch(&["setup", "--yes"]).assert().code(1);
    assert!(
        sb.read("home/.agents/skills/dispatch/SKILL.md")
            .contains("Mine.")
    );
    sb.dispatch(&["skill", "install", "--harness", "codex", "--force", "--yes"])
        .assert()
        .success();
    assert_eq!(
        skill_body(&sb.read("home/.agents/skills/dispatch/SKILL.md")),
        guide
    );

    // Uninstall removes the file and the emptied directory.
    sb.dispatch(&["skill", "uninstall", "--harness", "claude-code", "--yes"])
        .assert()
        .success();
    assert!(!sb.home().join(".claude/skills/dispatch").exists());
    assert!(sb.home().join(".claude/skills").exists());
}

#[test]
fn agents_md_sections_keep_the_rest_of_the_file() {
    let sb = Sandbox::new();
    sb.write("project/AGENTS.md", "# Project\n\nUse pnpm.\n");
    sb.dispatch(&[
        "skill",
        "install",
        "--harness",
        "codex",
        "--harness",
        "grok",
        "--agents-md",
        "--project",
        "--yes",
    ])
    .assert()
    .success();
    let text = sb.read("project/AGENTS.md");
    assert!(
        text.starts_with("# Project\n\nUse pnpm.\n\n<!-- dispatch:start"),
        "{text}"
    );
    assert_eq!(text.matches("<!-- dispatch:start").count(), 1, "{text}");
    assert!(text.contains("## dispatch: HTTP requests for coding agents"));

    // Codex's user-level AGENTS.md; Grok has none.
    sb.dispatch(&[
        "skill",
        "install",
        "--harness",
        "codex",
        "--agents-md",
        "--yes",
    ])
    .assert()
    .success();
    assert!(
        sb.read("home/.codex/AGENTS.md")
            .contains("<!-- dispatch:end -->")
    );
    sb.dispatch(&[
        "skill",
        "install",
        "--harness",
        "grok",
        "--agents-md",
        "--yes",
    ])
    .assert()
    .code(2);

    sb.dispatch(&[
        "skill",
        "uninstall",
        "--harness",
        "codex",
        "--agents-md",
        "--project",
        "--yes",
    ])
    .assert()
    .success();
    assert_eq!(sb.read("project/AGENTS.md"), "# Project\n\nUse pnpm.\n");
}

#[test]
fn setup_yes_connects_every_detected_harness() {
    let sb = Sandbox::new();
    sb.fake("claude");
    sb.fake("codex");
    sb.fake("grok");
    let out = sb.dispatch(&["setup", "--yes"]).assert().success();
    let err = stderr(&out);
    assert!(
        err.contains("Claude Code") && err.contains("Codex") && err.contains("Grok Build"),
        "{err}"
    );
    // MCP: through the claude CLI, and in Codex's and Grok's config files.
    assert!(
        sb.calls()
            .contains("claude mcp add --scope user dispatcher -- "),
        "{}",
        sb.calls()
    );
    for rel in ["home/.codex/config.toml", "home/.grok/config.toml"] {
        assert!(sb.read(rel).contains("[mcp_servers.dispatcher]"), "{rel}");
    }
    // Skills.
    for rel in [
        "home/.claude/skills/dispatch/SKILL.md",
        "home/.agents/skills/dispatch/SKILL.md",
        "home/.grok/skills/dispatch/SKILL.md",
    ] {
        assert!(sb.path(rel).exists(), "{rel}");
    }
    // Not run: init, browser host. The parked built-in agent isn't offered.
    assert!(!sb.project().join("dispatcher.toml").exists());
    assert!(!err.contains("dispatch agent login"), "{err}");

    // Running it again changes nothing.
    let codex = sb.read("home/.codex/config.toml");
    sb.dispatch(&["setup", "--yes"]).assert().success();
    assert_eq!(sb.read("home/.codex/config.toml"), codex);
}

#[test]
fn setup_print_mentions_rex_inside_rex() {
    let sb = Sandbox::new();
    let text = stdout(&sb.dispatch(&["setup", "--print"]).assert().success());
    assert!(text.contains("none found"), "{text}");
    assert!(text.contains("dispatch approvals watch"), "{text}");
    assert!(!text.contains("--rex"), "{text}");
    let text = stdout(
        &sb.dispatch(&["setup", "--print"])
            .env("REX_SESSION", "session:1")
            .assert()
            .success(),
    );
    assert!(text.contains("dispatch approvals watch --rex"), "{text}");
}

#[test]
fn approvals_watch_rex_needs_the_daemon() {
    let sb = Sandbox::new();
    sb.fake("rex");
    sb.dispatch(&["approvals", "watch", "--rex"])
        .env("REX_SESSION", "session:1")
        .assert()
        .code(3);
    assert_eq!(sb.calls(), "");
}

/// `daemon run` in the background, stopped on drop.
struct Daemon<'a> {
    sb: &'a Sandbox,
    child: std::process::Child,
}

impl<'a> Daemon<'a> {
    fn start(sb: &'a Sandbox) -> Self {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("dispatch"));
        cmd.env_clear()
            .env("HOME", sb.home())
            .env("PATH", "")
            .env("DISPATCHER_SECRETS", "env")
            .env("DISPATCHER_MCP_CONFIG", sb.path("mcp.toml"))
            .args(["--socket"])
            .arg(sb.path(SOCKET))
            .args(["daemon", "run", "--idle-timeout", "never"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let child = cmd.spawn().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !sb.path(SOCKET).exists() {
            assert!(std::time::Instant::now() < deadline, "daemon did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        Self { sb, child }
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = self.sb.dispatch(&["daemon", "stop"]).output();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn approvals_watch_rex_opens_a_split_beside_the_pane() {
    let sb = Sandbox::new();
    sb.fake_argv("rex");
    let _daemon = Daemon::start(&sb);
    let out = sb
        .dispatch(&["approvals", "watch", "--rex"])
        .env("REX_SESSION", "session:1")
        .env("REX_BLOCK", "block:7")
        .assert()
        .success();
    assert!(stderr(&out).contains("Rex split"), "{}", stderr(&out));
    let argv = std::fs::read_to_string(sb.path("rex.argv")).unwrap();
    let argv: Vec<&str> = argv.lines().collect();
    let socket = sb.path(SOCKET).display().to_string();
    let exe = exe();
    assert_eq!(
        argv,
        [
            "split",
            "-s",
            "session:1",
            "-b",
            "block:7",
            "--split=right",
            "--label",
            "approvals",
            "--focus=false",
            "--shell=none",
            "--",
            exe.as_str(),
            "--socket",
            socket.as_str(),
            "approvals",
            "watch",
        ]
    );
}
