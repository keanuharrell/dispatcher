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

use crate::commands::edit::{
    Change, Confirm, Plan, Transform, execute, read_optional, with_original_endings,
};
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
    /// Replace or remove a skill file dispatch didn't write (one without
    /// the generated-by line).
    #[arg(long)]
    pub force: bool,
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

/// The frontmatter line that marks a skill file as ours: only files with it
/// are replaced or removed (without `--force`). A YAML comment, so every
/// harness's frontmatter parser ignores it.
pub const GENERATED_MARK: &str = "# generated-by: dispatch skill install";

/// The skill file: frontmatter (with [`GENERATED_MARK`]), then the agents
/// guide.
pub fn skill_md() -> String {
    format!(
        "---\nname: {SKILL_NAME}\ndescription: \"{SKILL_DESCRIPTION}\"\n{GENERATED_MARK} \
         (edits are replaced; delete this line to keep yours)\n---\n\n{AGENTS_GUIDE}"
    )
}

/// The first version, written before the mark existed.
fn unmarked_skill_md() -> String {
    format!("---\nname: {SKILL_NAME}\ndescription: \"{SKILL_DESCRIPTION}\"\n---\n\n{AGENTS_GUIDE}")
}

/// Whether `text` is a skill file `dispatch skill install` wrote: the mark
/// in its frontmatter, or exactly a version we generated.
pub fn is_generated(text: &str) -> bool {
    let text = text.replace("\r\n", "\n");
    let frontmatter = text
        .strip_prefix("---\n")
        .and_then(|rest| rest.split_once("\n---\n"))
        .map(|(fm, _)| fm);
    frontmatter.is_some_and(|fm| {
        fm.lines()
            .any(|l| l.trim_start().starts_with(GENERATED_MARK))
    }) || text == unmarked_skill_md()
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
/// `None`), or appended if there is none. Markers count only as whole
/// lines; a start without an end (or several sections) is an error rather
/// than a guess that could delete the user's text.
pub fn splice_agents_md(text: &str, section: Option<&str>) -> Result<String, String> {
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut offset = 0;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with(AGENTS_MD_START) && trimmed.ends_with("-->") {
            starts.push((n + 1, offset));
        } else if trimmed == AGENTS_MD_END {
            ends.push((n + 1, offset + line.len()));
        }
        offset += line.len();
    }
    let fix = "fix AGENTS.md by hand (or delete the dispatch section) and re-run";
    match (starts.as_slice(), ends.as_slice()) {
        ([], []) => Ok(match section {
            None => text.to_owned(),
            Some(section) if text.trim().is_empty() => section.to_owned(),
            Some(section) => {
                let mut out = text.trim_end_matches('\n').to_owned();
                out.push_str("\n\n");
                out.push_str(section);
                out
            }
        }),
        ([(_, s)], [(_, e)]) if s < e => {
            let mut out = text[..*s].to_owned();
            match section {
                Some(section) => out.push_str(section),
                // Drop the blank line we put before the section.
                None if out.ends_with("\n\n") => {
                    out.pop();
                }
                None => {}
            }
            out.push_str(&text[*e..]);
            Ok(out)
        }
        ([(line, _)], []) => Err(format!(
            "the dispatch section starting on line {line} has no `{AGENTS_MD_END}` line: {fix}"
        )),
        ([], [(line, _)]) => Err(format!(
            "line {line} ends a dispatch section that never starts: {fix}"
        )),
        ([_], [_]) => Err(format!(
            "the dispatch section's end comes before its start: {fix}"
        )),
        _ => Err(format!(
            "AGENTS.md has {} dispatch start and {} end markers: {fix}",
            starts.len(),
            ends.len()
        )),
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
        let label = harness.harness().label();
        let shown = path.display().to_string();
        let nothing = format!("{label}: nothing to remove ({shown})");
        if args.agents_md {
            let section = install.then(agents_md_section);
            if !install && read_optional(&path)?.is_none() {
                plan.up_to_date.push(nothing);
                continue;
            }
            let transform: Transform = Box::new(move |before: Option<&str>| {
                let out = with_original_endings(before.unwrap_or(""), |text| {
                    splice_agents_md(text, section.as_deref()).map(Some)
                })
                .map_err(|e| Exit::new(Code::FAILED, format!("{shown}: {e}")))?;
                Ok(out.unwrap_or_default())
            });
            let up_to_date = if install {
                format!("{label}: {} is up to date", path.display())
            } else {
                nothing
            };
            plan.write(path, false, up_to_date, transform)?;
        } else if install {
            let force = args.force;
            let transform: Transform = Box::new(move |before: Option<&str>| match before {
                Some(text) if !force && !is_generated(text) => Err(Exit::new(
                    Code::FAILED,
                    format!(
                        "{shown} exists and wasn't written by dispatch (no `{GENERATED_MARK}` \
                         line): not replacing it; --force replaces it"
                    ),
                )
                .into()),
                _ => Ok(skill_md()),
            });
            let up_to_date = format!("{label}: {} is up to date", path.display());
            plan.write(path, false, up_to_date, transform)?;
        } else if let Some(before) = read_optional(&path)? {
            if !args.force && !is_generated(&before) {
                return Err(Exit::new(
                    Code::FAILED,
                    format!(
                        "{shown} wasn't written by dispatch (no `{GENERATED_MARK}` line): not \
                         removing it; --force removes it"
                    ),
                )
                .into());
            }
            plan.changes.push(Change::Delete { path, before });
        } else {
            plan.up_to_date.push(nothing);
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
        let (frontmatter, body) = skill
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n\n"))
            .expect("frontmatter");
        assert_eq!(body, AGENTS_GUIDE);
        let lines: Vec<&str> = frontmatter.lines().collect();
        assert_eq!(lines[0], "name: dispatch");
        let desc = lines[1]
            .strip_prefix("description: \"")
            .and_then(|d| d.strip_suffix('"'))
            .unwrap();
        assert!(!desc.contains('"') && desc.len() < 1024, "{desc}");
        assert!(lines[2].starts_with(GENERATED_MARK), "{frontmatter}");
    }

    #[test]
    fn only_generated_skills_count_as_ours() {
        assert!(is_generated(&skill_md()));
        assert!(is_generated(&skill_md().replace('\n', "\r\n")));
        assert!(is_generated(&unmarked_skill_md()));
        // An older generated file someone edited keeps the mark.
        assert!(is_generated(
            &skill_md().replace("Use `dispatch`", "Use it")
        ));
        assert!(!is_generated(
            "---\nname: dispatch\ndescription: mine\n---\n\nMy notes\n"
        ));
        // The mark only counts inside the frontmatter.
        assert!(!is_generated(&format!(
            "---\nname: dispatch\n---\n\n{GENERATED_MARK}\n"
        )));
    }

    #[test]
    fn agents_md_sections_are_appended_replaced_and_removed() {
        let section = agents_md_section();
        assert!(section.contains("## dispatch: HTTP requests for coding agents"));
        let fresh = splice_agents_md("", Some(&section)).unwrap();
        assert_eq!(fresh, section);

        let mine = "# My project\n\nRun tests with make.\n";
        let added = splice_agents_md(mine, Some(&section)).unwrap();
        assert_eq!(
            added,
            format!("# My project\n\nRun tests with make.\n\n{section}")
        );
        // Re-installing replaces in place.
        let edited = added.replace("Use `dispatch`", "OLD TEXT");
        let tail = format!("{edited}\n## More\n");
        let replaced = splice_agents_md(&tail, Some(&section)).unwrap();
        assert_eq!(replaced, format!("{added}\n## More\n"));
        // Removing leaves the user's text.
        assert_eq!(splice_agents_md(&added, None).unwrap(), mine);
    }

    #[test]
    fn broken_agents_md_markers_are_refused() {
        let section = agents_md_section();
        let start = section.lines().next().unwrap();
        // A start marker without an end: installing or removing would
        // otherwise take everything after it.
        let orphan = format!("# Mine\n{start}\nkeep me\n## Also mine\n");
        let err = splice_agents_md(&orphan, Some(&section)).unwrap_err();
        assert!(err.contains("line 2") && err.contains("by hand"), "{err}");
        assert!(splice_agents_md(&orphan, None).is_err());
        // Two sections.
        let twice = format!("{section}\n{section}");
        assert!(splice_agents_md(&twice, Some(&section)).is_err());
        // An end before the start.
        let reversed = format!("{AGENTS_MD_END}\nx\n{start}\n");
        assert!(splice_agents_md(&reversed, None).is_err());
        // Markers inside a line are text, not markers.
        let quoted = format!("Docs mention `{AGENTS_MD_END}` inline.\n");
        assert_eq!(
            splice_agents_md(&quoted, Some(&section)).unwrap(),
            format!("{quoted}\n{section}")
        );
    }
}
