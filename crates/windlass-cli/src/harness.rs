//! Coding harnesses (Claude Code, Codex, Grok Build, Cursor, VS Code): where
//! they keep their MCP config and skills, and whether they are installed.
//! Shared by a product's `mcp config --apply`, skill installer and `setup`.
//!
//! Every path comes from the environment (`HOME`, `PATH`,
//! `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GROK_HOME`), so tests point them at a
//! temp dir and never touch the real configs.
//!
//! Formats and locations, from each harness's docs (December 2026):
//! - Claude Code (code.claude.com/docs/en/mcp, /skills): `claude mcp add
//!   [--scope local|project|user] NAME -- CMD ARGS` writes `~/.claude.json`
//!   (user scope: top-level `mcpServers`) or `.mcp.json` (project);
//!   skills in `~/.claude/skills/<name>/SKILL.md` or `.claude/skills/...`.
//!   `$CLAUDE_CONFIG_DIR` moves both (`<dir>/.claude.json`, `<dir>/skills`).
//! - Codex (learn.chatgpt.com/docs/extend/mcp, /docs/build-skills):
//!   `[mcp_servers.<name>]` in `~/.codex/config.toml` (`$CODEX_HOME`) or a
//!   trusted project's `.codex/config.toml`, keys `command`/`args`/`env` or
//!   `url`/`http_headers`; skills in `$HOME/.agents/skills/<name>/SKILL.md`
//!   or `.agents/skills/...`; instructions in `AGENTS.md`
//!   (`~/.codex/AGENTS.md` for every project).
//! - Grok Build (docs.grok.com/build/settings/reference, /features/skills-
//!   plugins-marketplaces): `[mcp_servers.<name>]` in `~/.grok/config.toml`
//!   (`$GROK_HOME`) or `.grok/config.toml`, keys `command`/`args`/`env` or
//!   `url`/`headers`; skills in `~/.grok/skills/` or `.grok/skills/`;
//!   instructions in the project's `AGENTS.md` (no user-level file).
//! - Cursor: `{"mcpServers": {...}}` in `~/.cursor/mcp.json` or
//!   `.cursor/mcp.json`.
//! - VS Code: `{"servers": {NAME: {"type": "stdio", ...}}}` in the
//!   workspace's `.vscode/mcp.json`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The environment the harness paths come from.
#[derive(Debug, Clone)]
pub struct HarnessEnv {
    pub home: PathBuf,
    pub path: Option<OsString>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub grok_home: Option<PathBuf>,
    /// The directory `--project` writes into: the git root around the
    /// current directory, else the current directory.
    pub project: PathBuf,
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

impl HarnessEnv {
    /// From this process's environment.
    pub fn from_process() -> anyhow::Result<Self> {
        let home = env_path("HOME")
            .or_else(dirs::home_dir)
            .ok_or_else(|| anyhow::anyhow!("cannot find the home directory ($HOME is unset)"))?;
        let cwd = std::env::current_dir()?;
        Ok(Self {
            home,
            path: std::env::var_os("PATH"),
            claude_config_dir: env_path("CLAUDE_CONFIG_DIR"),
            codex_home: env_path("CODEX_HOME"),
            grok_home: env_path("GROK_HOME"),
            project: project_root(&cwd),
        })
    }

    /// `name` on `$PATH`, if it is there.
    pub fn find_program(&self, name: &str) -> Option<PathBuf> {
        find_program(self.path.as_deref(), name)
    }

    /// Claude Code's file of user- and local-scope MCP servers.
    pub fn claude_json(&self) -> PathBuf {
        match &self.claude_config_dir {
            Some(dir) => dir.join(".claude.json"),
            None => self.home.join(".claude.json"),
        }
    }

    /// Claude Code's config directory (`~/.claude`).
    pub fn claude_dir(&self) -> PathBuf {
        self.claude_config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".claude"))
    }

    /// `$CODEX_HOME`, else `~/.codex`.
    pub fn codex_dir(&self) -> PathBuf {
        self.codex_home
            .clone()
            .unwrap_or_else(|| self.home.join(".codex"))
    }

    /// `$GROK_HOME`, else `~/.grok`.
    pub fn grok_dir(&self) -> PathBuf {
        self.grok_home
            .clone()
            .unwrap_or_else(|| self.home.join(".grok"))
    }

    pub fn cursor_dir(&self) -> PathBuf {
        self.home.join(".cursor")
    }

    /// Claude Desktop's config file.
    pub fn claude_desktop_config(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.home
                .join("Library/Application Support/Claude/claude_desktop_config.json")
        } else if cfg!(windows) {
            dirs::config_dir()
                .unwrap_or_else(|| self.home.join("AppData/Roaming"))
                .join("Claude/claude_desktop_config.json")
        } else {
            env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| self.home.join(".config"))
                .join("Claude/claude_desktop_config.json")
        }
    }
}

/// Searches `path` (a `$PATH` value) for an executable `name`.
pub fn find_program(path: Option<&std::ffi::OsStr>, name: &str) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file() || path.with_extension("exe").is_file()
}

/// The nearest ancestor of `cwd` with a `.git`, else `cwd`.
pub fn project_root(cwd: &Path) -> PathBuf {
    cwd.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(cwd)
        .to_path_buf()
}

/// A coding harness `setup` knows how to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    ClaudeCode,
    Codex,
    Grok,
    Cursor,
}

impl Harness {
    pub const ALL: [Self; 4] = [Self::ClaudeCode, Self::Codex, Self::Grok, Self::Cursor];

    /// The `--client` / `--harness` value.
    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Grok => "grok",
            Self::Cursor => "cursor",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::Grok => "Grok Build",
            Self::Cursor => "Cursor",
        }
    }

    /// The CLI binary that marks it installed (Cursor's editor has none we
    /// rely on).
    pub fn program(self) -> Option<&'static str> {
        match self {
            Self::ClaudeCode => Some("claude"),
            Self::Codex => Some("codex"),
            Self::Grok => Some("grok"),
            Self::Cursor => None,
        }
    }

    pub fn config_dir(self, env: &HarnessEnv) -> PathBuf {
        match self {
            Self::ClaudeCode => env.claude_dir(),
            Self::Codex => env.codex_dir(),
            Self::Grok => env.grok_dir(),
            Self::Cursor => env.cursor_dir(),
        }
    }

    /// Whether it reads skills.
    pub fn has_skills(self) -> bool {
        !matches!(self, Self::Cursor)
    }
}

/// A harness found on this machine, and how.
#[derive(Debug, Clone)]
pub struct Detected {
    pub harness: Harness,
    pub program: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
}

/// The harnesses with their binary on `$PATH` or their config directory.
pub fn detect(env: &HarnessEnv) -> Vec<Detected> {
    Harness::ALL
        .into_iter()
        .filter_map(|harness| {
            let program = harness.program().and_then(|p| env.find_program(p));
            let dir = harness.config_dir(env);
            let config_dir = dir.is_dir().then_some(dir);
            (program.is_some() || config_dir.is_some()).then_some(Detected {
                harness,
                program,
                config_dir,
            })
        })
        .collect()
}

/// One line naming the harnesses found and how, for a setup screen.
pub fn found_line(detected: &[Detected]) -> String {
    if detected.is_empty() {
        return "Coding agents: none found (looked for claude, codex and grok on PATH, and \
                ~/.claude, ~/.codex, ~/.grok, ~/.cursor)"
            .to_owned();
    }
    let names: Vec<String> = detected
        .iter()
        .map(|d| {
            let how = match (&d.program, &d.config_dir) {
                (Some(p), _) => p.display().to_string(),
                (None, Some(dir)) => dir.display().to_string(),
                (None, None) => String::new(),
            };
            format!("{} ({how})", d.harness.label())
        })
        .collect();
    format!("Coding agents found: {}", names.join(", "))
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn env_in(dir: &Path) -> HarnessEnv {
        HarnessEnv {
            home: dir.join("home"),
            path: Some(dir.join("bin").into_os_string()),
            claude_config_dir: None,
            codex_home: None,
            grok_home: None,
            project: dir.join("project"),
        }
    }

    fn fake_program(dir: &Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn detects_binaries_and_config_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        assert!(detect(&env).is_empty());
        fake_program(&dir.path().join("bin"), "codex");
        std::fs::create_dir_all(dir.path().join("home/.claude")).unwrap();
        // Not executable: not a program.
        std::fs::write(dir.path().join("bin/grok"), "").unwrap();
        let found: Vec<Harness> = detect(&env).into_iter().map(|d| d.harness).collect();
        assert_eq!(found, [Harness::ClaudeCode, Harness::Codex]);
    }

    #[test]
    fn config_dirs_follow_the_env() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = env_in(dir.path());
        assert_eq!(env.claude_json(), dir.path().join("home/.claude.json"));
        assert_eq!(env.codex_dir(), dir.path().join("home/.codex"));
        env.claude_config_dir = Some(dir.path().join("cc"));
        env.codex_home = Some(dir.path().join("cx"));
        env.grok_home = Some(dir.path().join("gk"));
        assert_eq!(env.claude_json(), dir.path().join("cc/.claude.json"));
        assert_eq!(env.claude_dir(), dir.path().join("cc"));
        assert_eq!(env.codex_dir(), dir.path().join("cx"));
        assert_eq!(env.grok_dir(), dir.path().join("gk"));
    }

    #[test]
    fn project_root_is_the_git_root() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(project_root(&sub), sub);
        std::fs::create_dir_all(dir.path().join("a/.git")).unwrap();
        assert_eq!(project_root(&sub), dir.path().join("a"));
    }
}
