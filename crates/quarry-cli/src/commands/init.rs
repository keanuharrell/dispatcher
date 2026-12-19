//! `quarry init [DIR] [--name NAME] [--sqlite FILE]`.

use std::path::PathBuf;

use clap::Args;
use quarry_core::actions::WorkspaceInitOutput;
use serde_json::json;

use super::{Ctx, invoke_and_print};
use windlass_cli::Code;

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  quarry init
  quarry init my-db --sqlite app.db")]
pub struct InitArgs {
    /// Where to create it. Default: the current directory.
    #[arg(value_name = "DIR")]
    pub dir: Option<PathBuf>,
    /// The workspace name. Default: the directory name.
    #[arg(long)]
    pub name: Option<String>,
    /// Add a SQLite connection named `local` on this file (relative to the
    /// workspace).
    #[arg(long, value_name = "FILE")]
    pub sqlite: Option<String>,
}

pub async fn run(ctx: &Ctx, args: &InitArgs) -> anyhow::Result<Code> {
    let dir = match &args.dir {
        Some(dir) => dir.clone(),
        None => std::env::current_dir()?,
    };
    let dir = std::path::absolute(&dir)?;
    let mut input = json!({ "path": dir.display().to_string() });
    if let Some(name) = &args.name {
        input["name"] = json!(name);
    }
    if let Some(sqlite) = &args.sqlite {
        input["sqlite"] = json!(sqlite);
    }
    invoke_and_print(ctx, "workspace.init", input, |out: &WorkspaceInitOutput| {
        let agents = if out.known {
            "Agents may use it (as long as quarry.toml keeps its id and place).".to_owned()
        } else {
            format!("Agents can't use it until the user runs `quarry workspace add {}`.", out.root)
        };
        format!(
            "Created workspace {:?} in {}\n{agents}\nNext: add connections/<name>.toml, then `quarry connection list`.",
            out.name, out.root
        )
    })
    .await
}
