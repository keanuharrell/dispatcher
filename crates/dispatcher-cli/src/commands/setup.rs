//! `dispatch setup`: a guided first run. Each step is skippable and only
//! runs an existing command (`init`, `browser install`, `mcp config`,
//! `agent login`). Without a terminal it prints the steps instead.

use std::io::{BufRead, IsTerminal, Write};

use clap::Args;
use dispatcher_core::find_root;

use crate::cli::GlobalArgs;
use crate::exit::Code;

#[derive(Debug, Args)]
#[command(after_help = "Examples:\n  dispatch setup\n  dispatch setup --print")]
pub struct SetupArgs {
    /// Print the steps instead of asking (the default without a terminal).
    #[arg(long)]
    pub print: bool,
}

/// One setup step: the question, the command it runs, and why.
struct Step {
    question: &'static str,
    command: &'static [&'static str],
    why: &'static str,
}

const STEPS: &[Step] = &[
    Step {
        question: "Create a workspace in this directory?",
        command: &["init"],
        why: "saved requests live in a folder of TOML files (one-off requests don't need it)",
    },
    Step {
        question: "Install the browser host for the Chrome extension?",
        command: &["browser", "install"],
        why: "lets the extension sync cookies, capture traffic and send in-page",
    },
    Step {
        question: "Show the MCP config for Claude Code?",
        command: &["mcp", "config", "--client", "claude-code"],
        why: "gives Claude Code (or any MCP client) Dispatcher's actions as tools",
    },
    Step {
        question: "Store an API key for the built-in agent?",
        command: &["agent", "login"],
        why: "only for `dispatch agent`; coding agents just run dispatch commands",
    },
];

pub fn run(global: &GlobalArgs, args: &SetupArgs) -> anyhow::Result<Code> {
    let cwd = std::env::current_dir()?;
    let in_workspace = find_root(&cwd);
    let interactive =
        !args.print && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !interactive {
        println!("Dispatcher setup: run any of these (each is optional):\n");
        for step in STEPS {
            if step.command == ["init"]
                && let Some(root) = &in_workspace
            {
                println!("  # workspace: already in {}", root.display());
                continue;
            }
            println!("  dispatch {:<40} # {}", step.command.join(" "), step.why);
        }
        println!("\nThen try: dispatch get localhost:3000/health");
        return Ok(Code::OK);
    }

    eprintln!("Dispatcher setup. Every step is optional: Enter accepts, n skips, q quits.\n");
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    for step in STEPS {
        if step.command == ["init"]
            && let Some(root) = &in_workspace
        {
            eprintln!("workspace: already in {}\n", root.display());
            continue;
        }
        eprint!(
            "{} [Y/n/q]\n  ({}: dispatch {}) ",
            step.question,
            step.why,
            step.command.join(" ")
        );
        std::io::stderr().flush()?;
        let answer = match lines.next() {
            Some(line) => line?.trim().to_ascii_lowercase(),
            None => "q".to_owned(),
        };
        match answer.as_str() {
            "q" | "quit" => break,
            "n" | "no" => {
                eprintln!();
                continue;
            }
            _ => {}
        }
        let code = run_step(global, step.command);
        if code != Code::OK {
            eprintln!(
                "(`dispatch {}` exited {}; run it again later)",
                step.command.join(" "),
                code.0
            );
        }
        eprintln!();
    }
    eprintln!("Done. Try: dispatch get localhost:3000/health   (or `dispatch` for the status)");
    Ok(Code::OK)
}

/// Runs `dispatch <global flags> <command>` in this process.
fn run_step(global: &GlobalArgs, command: &[&str]) -> Code {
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
    argv.extend(command.iter().map(|s| (*s).to_owned()));
    match crate::cli::try_parse_from(argv) {
        Ok(cli) => crate::dispatch(cli),
        Err(e) => {
            let _ = e.print();
            Code::USAGE
        }
    }
}
