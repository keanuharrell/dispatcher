//! `dispatch help [COMMAND]...` and help topics (`dispatch help agents`).
//!
//! clap's own `help` subcommand is disabled so topics can live next to the
//! command help.

use clap::Args;

use crate::exit::{Code, Exit};

/// The usage guide for coding agents (`dispatch help agents`). README.md's
/// "Using dispatch from a coding agent" section embeds the same text; a
/// test keeps them identical.
pub const AGENTS_GUIDE: &str = include_str!("../agents-guide.txt");

/// Topic names that print [`AGENTS_GUIDE`].
const AGENT_TOPICS: &[&str] = &["agents", "agent-guide", "agents-guide", "ai", "llm"];

#[derive(Debug, Args)]
#[command(after_help = "Topics:\n  \
    agents   compact usage guide for coding agents (paste it into CLAUDE.md or AGENTS.md)\n\n\
    Examples:\n  \
    dispatch help agents\n  \
    dispatch help get\n  \
    dispatch help browser cookies")]
pub struct HelpArgs {
    /// A command (`get`, `browser cookies`) or a topic (`agents`).
    #[arg(value_name = "COMMAND|TOPIC")]
    pub topic: Vec<String>,
}

pub fn run(args: &HelpArgs) -> anyhow::Result<Code> {
    if let [topic] = args.topic.as_slice()
        && AGENT_TOPICS.contains(&topic.as_str())
    {
        print!("{AGENTS_GUIDE}");
        return Ok(Code::OK);
    }
    // `dispatch <path> --help`, so clap renders it (and suggests on typos).
    let argv = std::iter::once("dispatch".to_owned())
        .chain(args.topic.iter().cloned())
        .chain(std::iter::once("--help".to_owned()));
    match crate::cli::try_parse_from(argv) {
        Err(e) if matches!(e.kind(), clap::error::ErrorKind::DisplayHelp) => {
            e.print()?;
            Ok(Code::OK)
        }
        Err(e) => {
            let rendered = e.render().to_string();
            let rendered = rendered.trim_end().trim_start_matches("error: ");
            Err(Exit::usage(format!(
                "{rendered}\n  topics: agents. `dispatch --help` lists every command"
            ))
            .into())
        }
        Ok(_) => Ok(Code::OK),
    }
}
