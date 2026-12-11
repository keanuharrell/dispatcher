//! `dispatch actions list [--json]`: the action registry.

use std::io::Write;

use clap::{Args, Subcommand};
use dispatcher_core::action::ActionSpec;

use crate::cli::GlobalArgs;
use crate::commands::{block_on, open, to_json};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct ActionsArgs {
    #[command(subcommand)]
    pub command: ActionsCommand,
}

#[derive(Debug, Subcommand)]
pub enum ActionsCommand {
    /// List every action: id, side effect and title.
    List(ListArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Print the full specs (descriptions, input and output schemas) as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &ActionsArgs) -> anyhow::Result<Code> {
    match &args.command {
        ActionsCommand::List(list) => block_on(global, list_actions(global, list)),
    }
}

async fn list_actions(global: &GlobalArgs, args: &ListArgs) -> anyhow::Result<Code> {
    let opened = open(global).await?;
    let mut specs = opened.backend.specs().await?;
    specs.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    let mut out = std::io::stdout().lock();
    if args.json {
        writeln!(out, "{}", to_json(&specs, true)?)?;
    } else {
        write!(out, "{}", table(&specs))?;
    }
    Ok(Code::OK)
}

/// `ID  EFFECT  TITLE`, one row per action; long-running ones are marked.
fn table(specs: &[ActionSpec]) -> String {
    let rows: Vec<(String, String, String)> = specs
        .iter()
        .map(|s| {
            let effect = serde_json::to_value(s.side_effect)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let title = if s.long_running {
                format!("{} (long-running)", s.title)
            } else {
                s.title.clone()
            };
            (s.id.as_str().to_owned(), effect, title)
        })
        .collect();
    let id_w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(2);
    let fx_w = rows.iter().map(|r| r.1.len()).max().unwrap_or(0).max(6);
    let mut out = format!("{:<id_w$}  {:<fx_w$}  TITLE\n", "ID", "EFFECT");
    for (id, effect, title) in rows {
        out.push_str(&format!("{id:<id_w$}  {effect:<fx_w$}  {title}\n"));
    }
    out
}
