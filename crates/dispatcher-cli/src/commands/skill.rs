//! `dispatch skill install|uninstall|show`: teach a coding harness about
//! `dispatch` with a skill (`SKILL.md`) or an `AGENTS.md` section, both made
//! from `agents-guide.txt` (the text of `dispatch help agents`).
//!
//! Named `skill`, not `agents`, because `dispatch agent` is the built-in
//! agent: `dispatch agents install` would sit one letter away from a
//! different feature. Claude Code, Codex and Grok Build all load
//! `SKILL.md` skills, so "skill" is also the word their users know.
//!
//! Where it writes ([`super::harness`] has the sources):
//!
//! | harness     | user                                 | `--project`                    |
//! |-------------|--------------------------------------|--------------------------------|
//! | claude-code | `~/.claude/skills/dispatch/SKILL.md` | `.claude/skills/dispatch/...`  |
//! | codex       | `~/.agents/skills/dispatch/SKILL.md` | `.agents/skills/dispatch/...`  |
//! | grok        | `~/.grok/skills/dispatch/SKILL.md`   | `.grok/skills/dispatch/...`    |
//!
//! `--agents-md` writes a marked section into `AGENTS.md` instead
//! (Codex: `~/.codex/AGENTS.md`, or the project's; Grok Build: the
//! project's only).

use std::path::PathBuf;

use clap::{Args, Subcommand, ValueEnum};

use crate::commands::edit::{Change, Confirm, Plan, execute, read_optional};
use crate::commands::harness::{self, Harness, HarnessEnv};
use crate::commands::help::AGENTS_GUIDE;
use crate::exit::{Code, Exit};

/// The skill's name (its directory).
pub const SKILL_NAME: &str = "dispatch";

/// The skill's `description`: when the harness should load it.
pub const SKILL_DESCRIPTION: &str = "Send and test HTTP requests with the dispatch CLI \
(curl-like one-off requests, saved requests in a TOML workspace, JSON output, stable exit \
codes). Use when calling, debugging or testing an HTTP API or endpoint.";

const AGENTS_MD_START: &str = "<!-- dispatch:start";
const AGENTS_MD_END: &str = "<!-- dispatch:end -->";

#[derive(Debug, Args)]
pub struct SkillArgs {
    #[command(subcommand)]
    pub command: SkillCommand,
}

#[derive(Debug, Subcommand)]
pub enum SkillCommand {
    /// Write the dispatch skill (or an AGENTS.md section) for coding
    /// harnesses. Shows the change and asks first.
    #[command(after_help = "Examples:\n  \
        dispatch skill install                      # every detected harness\n  \
        dispatch skill install --harness claude-code --project\n  \
        dispatch skill install --harness codex --agents-md --yes")]
    Install(InstallArgs),
    /// Remove what `install` wrote.
    Uninstall(InstallArgs),
    /// Print the skill file (SKILL.md) to stdout.
    Show,
}

#[derive(Debug, Args)]
pub struct InstallArgs {
    /// The harness (repeatable). Default: every harness found on this
    /// machine (binary on PATH or config directory).
    #[arg(long, value_enum)]
    pub harness: Vec<SkillHarness>,
    /// Write into the project (the git root around the current directory)
    /// instead of your home directory.
    #[arg(long)]
    pub project: bool,
    /// Write a section into AGENTS.md instead of a skill (codex, grok).
    #[arg(long)]
    pub agents_md: bool,
    /// Don't ask. Without a terminal, nothing is written unless --yes.
    #[arg(short, long)]
    pub yes: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SkillHarness {
    ClaudeCode,
    Codex,
    Grok,
}

impl SkillHarness {
    fn harness(self) -> Harness {
        match self {
            Self::ClaudeCode => Harness::ClaudeCode,
            Self::Codex => Harness::Codex,
            Self::Grok => Harness::Grok,
        }
    }

    fn from_harness(h: Harness) -> Option<Self> {
        match h {
            Harness::ClaudeCode => Some(Self::ClaudeCode),
            Harness::Codex => Some(Self::Codex),
            Harness::Grok => Some(Self::Grok),
            Harness::Cursor => None,
        }
    }
}

/// The skill file: frontmatter, then the agents guide.
pub fn skill_md() -> String {
    format!("---\nname: {SKILL_NAME}\ndescription: \"{SKILL_DESCRIPTION}\"\n---\n\n{AGENTS_GUIDE}")
}

/// The `AGENTS.md` section, between markers so it can be replaced.
pub fn agents_md_section() -> String {
    // The guide's `# ` title becomes a section heading.
    let guide = AGENTS_GUIDE
        .strip_prefix("# ")
        .map_or_else(|| AGENTS_GUIDE.to_owned(), |rest| format!("## {rest}"));
    format!(
        "{AGENTS_MD_START} (written by `dispatch skill install --agents-md`; edits here are \
         replaced) -->\n{}\n{AGENTS_MD_END}\n",
        guide.trim_end()
    )
}

/// `text` with the marked section replaced by `section` (or removed when
/// `None`), or appended if there is none.
pub fn splice_agents_md(text: &str, section: Option<&str>) -> String {
    let start = text.find(AGENTS_MD_START);
    let end = start.and_then(|s| text[s..].find(AGENTS_MD_END).map(|e| s + e));
    match (start, end) {
        (Some(s), Some(e)) => {
            let mut after = e + AGENTS_MD_END.len();
            if text[after..].starts_with('\n') {
                after += 1;
            }
            let mut out = text[..s].to_owned();
            match section {
                Some(section) => out.push_str(section),
                // Drop the blank line we put before the section.
                None if out.ends_with("\n\n") => {
                    out.pop();
                }
                None => {}
            }
            out.push_str(&text[after..]);
            out
        }
        _ => match section {
            None => text.to_owned(),
            Some(section) if text.trim().is_empty() => section.to_owned(),
            Some(section) => {
                let mut out = text.trim_end_matches('\n').to_owned();
                out.push_str("\n\n");
                out.push_str(section);
                out
            }
        },
    }
}

/// Where the skill or section goes for `harness`.
fn target(
    harness: SkillHarness,
    project: bool,
    agents_md: bool,
    env: &HarnessEnv,
) -> Result<PathBuf, Exit> {
    let p = &env.project;
    let skill = |dir: PathBuf| dir.join(SKILL_NAME).join("SKILL.md");
    Ok(match (harness, agents_md, project) {
        (SkillHarness::ClaudeCode, false, false) => skill(env.claude_dir().join("skills")),
        (SkillHarness::ClaudeCode, false, true) => skill(p.join(".claude/skills")),
        (SkillHarness::Codex, false, false) => skill(env.home.join(".agents/skills")),
        (SkillHarness::Codex, false, true) => skill(p.join(".agents/skills")),
        (SkillHarness::Grok, false, false) => skill(env.grok_dir().join("skills")),
        (SkillHarness::Grok, false, true) => skill(p.join(".grok/skills")),
        (SkillHarness::Codex, true, false) => env.codex_dir().join("AGENTS.md"),
        (SkillHarness::Codex | SkillHarness::Grok, true, true) => p.join("AGENTS.md"),
        (SkillHarness::Grok, true, false) => {
            return Err(Exit::usage(
                "Grok Build reads AGENTS.md only in projects: add --project, or drop \
                 --agents-md for a skill in ~/.grok/skills",
            ));
        }
        (SkillHarness::ClaudeCode, true, _) => {
            return Err(Exit::usage(
                "Claude Code reads CLAUDE.md, not AGENTS.md: drop --agents-md for a skill",
            ));
        }
    })
}

pub fn run(args: &SkillArgs) -> anyhow::Result<Code> {
    match &args.command {
        SkillCommand::Show => {
            print!("{}", skill_md());
            Ok(Code::OK)
        }
        SkillCommand::Install(a) => {
            let env = HarnessEnv::from_process()?;
            let plan = plan(a, &env, true)?;
            execute(&plan, confirm(a))
        }
        SkillCommand::Uninstall(a) => {
            let env = HarnessEnv::from_process()?;
            let plan = plan(a, &env, false)?;
            execute(&plan, confirm(a))
        }
    }
}

fn confirm(args: &InstallArgs) -> Confirm {
    if args.yes { Confirm::Yes } else { Confirm::Ask }
}

/// The harnesses to act on: the ones given, else the ones found.
fn harnesses(args: &InstallArgs, env: &HarnessEnv) -> Result<Vec<SkillHarness>, Exit> {
    if !args.harness.is_empty() {
        let mut list = args.harness.clone();
        list.dedup();
        return Ok(list);
    }
    let found: Vec<SkillHarness> = harness::detect(env)
        .into_iter()
        .filter_map(|d| SkillHarness::from_harness(d.harness))
        .collect();
    if found.is_empty() {
        return Err(Exit::usage(
            "no coding harness found (claude, codex or grok on PATH, or ~/.claude, ~/.codex, \
             ~/.grok): pick one with --harness claude-code|codex|grok",
        ));
    }
    Ok(found)
}

/// What `install` (or `uninstall`) would do.
pub fn plan(args: &InstallArgs, env: &HarnessEnv, install: bool) -> anyhow::Result<Plan> {
    let mut plan = Plan::default();
    let mut seen: Vec<PathBuf> = Vec::new();
    for harness in harnesses(args, env)? {
        let path = target(harness, args.project, args.agents_md, env)?;
        if seen.contains(&path) {
            continue;
        }
        seen.push(path.clone());
        let before = read_optional(&path)?;
        let label = harness.harness().label();
        if args.agents_md {
            let text = before.as_deref().unwrap_or("");
            let after = splice_agents_md(text, install.then(agents_md_section).as_deref());
            if before.is_none() && !install {
                plan.up_to_date
                    .push(format!("{label}: nothing to remove ({})", path.display()));
            } else {
                plan.write(path, before, after);
            }
        } else if install {
            plan.write(path, before, skill_md());
        } else if let Some(before) = before {
            plan.changes.push(Change::Delete { path, before });
        } else {
            plan.up_to_date
                .push(format!("{label}: nothing to remove ({})", path.display()));
        }
    }
    if install && !plan.changes.is_empty() {
        plan.after.push(
            "Harnesses load skills when a session starts: start a new one to use it.".to_owned(),
        );
    }
    Ok(plan)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn the_skill_is_the_agents_guide_with_frontmatter() {
        let skill = skill_md();
        let body = skill
            .strip_prefix("---\nname: dispatch\ndescription: \"")
            .and_then(|rest| rest.split_once("\"\n---\n\n"))
            .map(|(desc, body)| {
                assert!(!desc.contains('"'), "{desc}");
                body
            })
            .expect("frontmatter");
        assert_eq!(body, AGENTS_GUIDE);
        assert!(SKILL_DESCRIPTION.len() < 1024);
    }

    #[test]
    fn agents_md_sections_are_appended_replaced_and_removed() {
        let section = agents_md_section();
        assert!(section.contains("## dispatch: HTTP requests for coding agents"));
        let fresh = splice_agents_md("", Some(&section));
        assert_eq!(fresh, section);

        let mine = "# My project\n\nRun tests with make.\n";
        let added = splice_agents_md(mine, Some(&section));
        assert_eq!(
            added,
            format!("# My project\n\nRun tests with make.\n\n{section}")
        );
        // Re-installing replaces in place.
        let edited = added.replace("Use `dispatch`", "OLD TEXT");
        let tail = format!("{edited}\n## More\n");
        let replaced = splice_agents_md(&tail, Some(&section));
        assert_eq!(replaced, format!("{added}\n## More\n"));
        // Removing leaves the user's text.
        assert_eq!(splice_agents_md(&added, None), mine);
    }
}
