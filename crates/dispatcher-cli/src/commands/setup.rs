//! `dispatch setup`: a guided first run. Each step is skippable and only
//! runs an existing command (`init`, `browser install`, `mcp config
//! --apply`, `skill install`, `agent login`).
//!
//! Coding harnesses found on this machine (`claude`, `codex`, `grok` on
//! `$PATH`, or their config directories; [`super::harness::detect`]) each
//! get two steps: the MCP server config and the dispatch skill. The
//! built-in agent comes last and defaults to no: Dispatcher works with the
//! agent you already use.
//!
//! - On a terminal it asks before each step.
//! - `--yes` runs the harness steps without asking and only lists the
//!   others (they create files in the current directory or need a key).
//! - `--print`, or no terminal, prints the steps.

use std::io::{BufRead, IsTerminal, Write};

use clap::Args;
use dispatcher_core::find_root;

use crate::cli::GlobalArgs;
use crate::commands::harness::{self, Detected, HarnessEnv};
use crate::exit::Code;

#[derive(Debug, Args)]
#[command(
    after_help = "Examples:\n  dispatch setup\n  dispatch setup --yes\n  dispatch setup --print"
)]
pub struct SetupArgs {
    /// Print the steps instead of asking (the default without a terminal).
    #[arg(long, conflicts_with = "yes")]
    pub print: bool,
    /// Connect every coding harness found (MCP config and skill) without
    /// asking. The other steps are only listed.
    #[arg(short, long)]
    pub yes: bool,
}

/// One setup step: the question, the command it runs, and why.
#[derive(Debug)]
struct Step {
    question: String,
    command: Vec<String>,
    why: String,
    /// The answer on Enter.
    default_yes: bool,
    /// Run by `--yes`.
    auto: bool,
    /// The command confirms on its own (shows a diff and asks); `setup
    /// --yes` passes `--yes` to it. Interactive setup doesn't, so each diff
    /// is reviewed.
    pass_yes: bool,
}

impl Step {
    fn display(&self) -> String {
        format!("dispatch {}", self.command.join(" "))
    }
}

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|s| (*s).to_owned()).collect()
}

fn steps(in_workspace: bool, detected: &[Detected]) -> Vec<Step> {
    let mut steps = Vec::new();
    if !in_workspace {
        steps.push(Step {
            question: "Create a workspace in this directory?".into(),
            command: strings(&["init"]),
            why: "saved requests live in a folder of TOML files (one-off requests don't need it)"
                .into(),
            default_yes: true,
            auto: false,
            pass_yes: false,
        });
    }
    steps.push(Step {
        question: "Install the browser host for the Chrome extension?".into(),
        command: strings(&["browser", "install"]),
        why: "lets the extension sync cookies, capture traffic and send in-page".into(),
        default_yes: true,
        auto: false,
        pass_yes: false,
    });
    for found in detected {
        let h = found.harness;
        steps.push(Step {
            question: format!("Connect {} to Dispatcher over MCP?", h.label()),
            command: strings(&["mcp", "config", "--client", h.id(), "--apply"]),
            why: format!(
                "gives {} Dispatcher's actions as tools (request.send, request.get, ...)",
                h.label()
            ),
            default_yes: true,
            auto: true,
            pass_yes: true,
        });
        if h.has_skills() {
            steps.push(Step {
                question: format!("Install the dispatch skill for {}?", h.label()),
                command: strings(&["skill", "install", "--harness", h.id()]),
                why: format!(
                    "teaches {} the dispatch CLI (the text of `dispatch help agents`)",
                    h.label()
                ),
                default_yes: true,
                auto: true,
                pass_yes: true,
            });
        }
    }
    if detected.is_empty() {
        steps.push(Step {
            question: "Show the MCP config for your coding agent?".into(),
            command: strings(&["mcp", "config"]),
            why: "no Claude Code, Codex or Grok Build found; --client picks another format".into(),
            default_yes: true,
            auto: false,
            pass_yes: false,
        });
    }
    steps.push(Step {
        question: "Also set up the built-in agent (your own API key)?".into(),
        command: strings(&["agent", "login"]),
        why: "optional, only for `dispatch agent`; your coding agent doesn't need it".into(),
        default_yes: false,
        auto: false,
        pass_yes: false,
    });
    steps
}

fn found_line(detected: &[Detected]) -> String {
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

/// The approvals tip: inside Rex, a pane beside the agent.
fn approvals_tip(in_rex: bool) -> &'static str {
    if in_rex {
        "Approvals: agents' writes and sends wait for you. Inside Rex, \
         `dispatch approvals watch --rex` opens a pane beside this one to answer them."
    } else {
        "Approvals: agents' writes and sends wait for you. Answer them in the app, or run \
         `dispatch approvals watch` in a terminal next to your agent."
    }
}

pub fn run(global: &GlobalArgs, args: &SetupArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let in_workspace = find_root(&cwd);
    let env = HarnessEnv::from_process()?;
    let detected = harness::detect(&env);
    let in_rex = std::env::var_os("REX_SESSION").is_some_and(|v| !v.is_empty());
    let steps = steps(in_workspace.is_some(), &detected);
    let interactive = !args.print
        && !args.yes
        && std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal();

    if args.yes {
        return run_yes(global, &steps, &detected, in_rex);
    }
    if !interactive {
        println!("Dispatcher setup: run any of these (each is optional):\n");
        println!("  # {}", found_line(&detected));
        if let Some(root) = &in_workspace {
            println!("  # workspace: already in {}", root.display());
        }
        for step in &steps {
            println!("  {:<48} # {}", step.display(), step.why);
        }
        println!("\n{}", approvals_tip(in_rex));
        println!("Then try: dispatch get localhost:3000/health");
        return Ok(Code::OK);
    }

    eprintln!("Dispatcher setup. Every step is optional: Enter accepts, n skips, q quits.");
    eprintln!("{}\n", found_line(&detected));
    if let Some(root) = &in_workspace {
        eprintln!("workspace: already in {}\n", root.display());
    }
    for step in &steps {
        let choices = if step.default_yes {
            "[Y/n/q]"
        } else {
            "[y/N/q]"
        };
        eprint!(
            "{} {choices}\n  ({}: {}) ",
            step.question,
            step.why,
            step.display()
        );
        std::io::stderr().flush()?;
        // One line, and the stdin lock released before the step runs: the
        // step reads its own confirmation.
        let mut line = String::new();
        let answer = match std::io::stdin().lock().read_line(&mut line)? {
            0 => "q".to_owned(),
            _ => line.trim().to_ascii_lowercase(),
        };
        let yes = match answer.as_str() {
            "q" | "quit" => break,
            "n" | "no" => false,
            "y" | "yes" => true,
            _ => step.default_yes,
        };
        if !yes {
            eprintln!();
            continue;
        }
        let code = run_step(global, step, false);
        if code != Code::OK {
            eprintln!(
                "(`{}` exited {}; run it again later)",
                step.display(),
                code.0
            );
        }
        eprintln!();
    }
    eprintln!("{}", approvals_tip(in_rex));
    eprintln!("Done. Try: dispatch get localhost:3000/health   (or `dispatch` for the status)");
    Ok(Code::OK)
}

/// `--yes`: the harness steps, then a list of the rest.
fn run_yes(
    global: &GlobalArgs,
    steps: &[Step],
    detected: &[Detected],
    in_rex: bool,
) -> anyhow::Result<Code> {
    eprintln!("{}", found_line(detected));
    let mut result = Code::OK;
    for step in steps.iter().filter(|s| s.auto) {
        eprintln!("\n> {}", step.display());
        let code = run_step(global, step, true);
        if code != Code::OK {
            eprintln!("(`{}` exited {})", step.display(), code.0);
            result = Code::FAILED;
        }
    }
    eprintln!("\nAlso available (not run by --yes):");
    for step in steps.iter().filter(|s| !s.auto) {
        eprintln!("  {:<48} # {}", step.display(), step.why);
    }
    eprintln!("\n{}", approvals_tip(in_rex));
    Ok(result)
}

/// Runs `dispatch <global flags> <command>` in this process, with `--yes`
/// when `yes` and the command takes it. `--yes` never adds `--force`: files
/// dispatch didn't write are not replaced.
fn run_step(global: &GlobalArgs, step: &Step, yes: bool) -> Code {
    let mut argv = vec!["dispatch".to_owned()];
    if let Some(socket) = &global.socket {
        argv.push("--socket".to_owned());
        argv.push(socket.display().to_string());
    }
    if global.daemon {
        argv.push("--daemon".to_owned());
    }
    if global.no_daemon {
        argv.push("--no-daemon".to_owned());
    }
    argv.extend(step.command.iter().cloned());
    if yes && step.pass_yes {
        argv.push("--yes".to_owned());
    }
    match crate::cli::try_parse_from(argv) {
        Ok(cli) => crate::dispatch(cli),
        Err(e) => {
            let _ = e.print();
            Code::USAGE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::harness::Harness;

    fn found(harness: Harness) -> Detected {
        Detected {
            harness,
            program: None,
            config_dir: None,
        }
    }

    #[test]
    fn harness_steps_come_before_the_built_in_agent() {
        let list = steps(true, &[found(Harness::ClaudeCode), found(Harness::Cursor)]);
        let commands: Vec<String> = list.iter().map(Step::display).collect();
        assert_eq!(
            commands,
            [
                "dispatch browser install",
                "dispatch mcp config --client claude-code --apply",
                "dispatch skill install --harness claude-code",
                "dispatch mcp config --client cursor --apply",
                "dispatch agent login",
            ]
        );
        let agent = list.last().map(|s| (s.default_yes, s.auto));
        assert_eq!(agent, Some((false, false)));
        // Every step parses as a command, with the --yes setup adds.
        for step in &list {
            let mut argv = vec!["dispatch".to_owned()];
            argv.extend(step.command.iter().cloned());
            if step.pass_yes {
                argv.push("--yes".to_owned());
            }
            assert!(
                crate::cli::try_parse_from(argv).is_ok(),
                "{}",
                step.display()
            );
        }
    }

    #[test]
    fn without_harnesses_it_offers_the_generic_config() {
        let commands: Vec<String> = steps(false, &[]).iter().map(Step::display).collect();
        assert_eq!(
            commands,
            [
                "dispatch init",
                "dispatch browser install",
                "dispatch mcp config",
                "dispatch agent login",
            ]
        );
    }
}
