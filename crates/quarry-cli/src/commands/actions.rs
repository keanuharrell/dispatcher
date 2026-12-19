//! `quarry actions list`.

use clap::{Args, Subcommand};

use super::Ctx;
use crate::output::{self, table};
use windlass_cli::Code;

#[derive(Debug, Args)]
pub struct ActionsArgs {
    #[command(subcommand)]
    pub command: ActionsCommand,
}

#[derive(Debug, Subcommand)]
pub enum ActionsCommand {
    /// Every action with its side effect; `--json` adds the schemas.
    List,
}

pub async fn run(ctx: &Ctx, args: &ActionsArgs) -> anyhow::Result<Code> {
    let ActionsCommand::List = args.command;
    let specs = match ctx.backend.specs().await {
        Ok(specs) => specs,
        Err(error) => return ctx.fail(error),
    };
    if ctx.json {
        println!("{}", output::json(&specs)?);
        return Ok(Code::OK);
    }
    let rows: Vec<Vec<String>> = specs
        .iter()
        .map(|s| {
            vec![
                s.id.to_string(),
                serde_json::to_value(s.side_effect)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_default(),
                s.title.clone(),
            ]
        })
        .collect();
    println!(
        "{}",
        table(&["ACTION", "EFFECT", "TITLE"].map(String::from), &rows)
    );
    Ok(Code::OK)
}
