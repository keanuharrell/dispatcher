//! `quarry workspace add [DIR]`: approve a workspace for agents (the user
//! only; see `quarry_core::known`).

use std::path::PathBuf;

use clap::{Args, Subcommand};
use quarry_core::known::KnownWorkspace;
use quarry_core::workspace::find_root;
use serde_json::json;

use super::{Ctx, invoke_and_print};
use windlass_cli::{Code, Exit};

#[derive(Debug, Args)]
pub struct WorkspaceArgs {
    #[command(subcommand)]
    pub command: WorkspaceCommand,
}

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// Let agents and MCP clients use a workspace (default: the one around
    /// the current directory). Workspaces you create with `quarry init` are
    /// approved already. The user only.
    #[command(after_help = "Examples:\n  quarry workspace add\n  quarry workspace add ~/db/app")]
    Add {
        /// The workspace directory, or a directory inside it.
        #[arg(value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

pub async fn run(ctx: &Ctx, args: &WorkspaceArgs) -> anyhow::Result<Code> {
    let WorkspaceCommand::Add { dir } = &args.command;
    ctx.user_only("quarry workspace add")?;
    let root = match dir {
        Some(dir) => {
            let dir = std::fs::canonicalize(dir)
                .map_err(|e| Exit::usage(format!("{}: {e}", dir.display())))?;
            find_root(&dir).unwrap_or(dir)
        }
        None => ctx
            .root()
            .map(PathBuf::from)
            .ok_or_else(|| Exit::usage("no quarry.toml here or in any parent directory"))?,
    };
    invoke_and_print(
        ctx,
        "workspace.add",
        json!({ "path": root.display().to_string() }),
        |out: &KnownWorkspace| {
            format!(
                "Agents may now use the workspace in {} (id {}).",
                out.root, out.id
            )
        },
    )
    .await
}
