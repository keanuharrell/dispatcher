//! `quarry setup [--yes|--print] [--project]`: connects the coding agents
//! on this machine (Claude Code, Codex, Grok Build, Cursor) to Quarry over
//! MCP. For each one found, the same as `quarry mcp config --client <it>
//! --apply`: a diff (or the `claude mcp add` command), a question, the
//! write. The harness table and the merge are the kernel's
//! (`windlass_cli::harness`, `windlass_cli::mcp_config`).

use clap::Args;
use windlass_cli::Code;
use windlass_cli::harness::{Harness, HarnessEnv, detect, found_line};
use windlass_cli::mcp_config::Transport;

use crate::commands::mcp::{McpClient, apply, stdio_command};

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry setup
  quarry setup --yes
  quarry setup --print
  quarry setup --project --yes")]
pub struct SetupArgs {
    /// Don't ask before each change.
    #[arg(short, long, conflicts_with = "print")]
    pub yes: bool,
    /// Only print the commands that would configure each agent.
    #[arg(long)]
    pub print: bool,
    /// Configure the project (the git root around the current directory)
    /// instead of every project for this user.
    #[arg(long)]
    pub project: bool,
}

fn client(harness: Harness) -> McpClient {
    match harness {
        Harness::ClaudeCode => McpClient::ClaudeCode,
        Harness::Codex => McpClient::Codex,
        Harness::Grok => McpClient::Grok,
        Harness::Cursor => McpClient::Cursor,
    }
}

pub fn run(args: &SetupArgs) -> anyhow::Result<Code> {
    let env = HarnessEnv::from_process()?;
    let found = detect(&env);
    println!("{}", found_line(&found));
    if found.is_empty() {
        println!(
            "Configure a client by hand with `quarry mcp config --client <client>` \
             (claude-code, codex, grok, cursor, vscode, claude-desktop)."
        );
        return Ok(Code::OK);
    }
    let project = if args.project { " --project" } else { "" };
    let mut code = Code::OK;
    for detected in &found {
        let id = detected.harness.id();
        if args.print {
            println!("quarry mcp config --client {id} --apply{project}");
            continue;
        }
        println!("\n{}:", detected.harness.label());
        let transport = Transport::stdio_with(stdio_command(), None);
        match apply(client(detected.harness), &transport, args.project, args.yes) {
            Ok(Code::OK) => {}
            Ok(other) => code = other,
            Err(e) => {
                eprintln!("quarry: {}: {e:#}", detected.harness.label());
                code = Code::FAILED;
            }
        }
    }
    if !args.print {
        println!(
            "\nThen: `quarry init` in a project (or `quarry workspace add` for an existing \
             one), and `quarry daemon start` with `quarry approvals watch` to answer agents' \
             writes."
        );
    }
    Ok(code)
}
