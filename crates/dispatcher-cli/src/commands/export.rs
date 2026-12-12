//! `dispatch export curl <ID>`: print a saved request as a cURL command
//! (`request.to_curl`).

use std::io::IsTerminal;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use dispatcher_core::action::ActionError;
use serde_json::{Map, Value, json};

use crate::cli::GlobalArgs;
use crate::commands::run::parse_var;
use crate::commands::{
    block_on, code_for, invoke, open, open_workspace, stdout_is_tty, to_json, workspace_root,
};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct ExportArgs {
    #[command(subcommand)]
    pub command: ExportCommand,
}

#[derive(Debug, Subcommand)]
pub enum ExportCommand {
    /// Print a saved request as a cURL command.
    Curl(CurlArgs),
}

#[derive(Debug, Args)]
#[command(after_long_help = "\
By default {{variables}} are kept as written. --resolve fills them in from
the environment (as `dispatch run` would) and masks secret values as ••••;
add --reveal-secrets to print them.")]
pub struct CurlArgs {
    /// The request id, e.g. `users/create-user`.
    #[arg(value_name = "ID")]
    pub id: String,
    /// Resolve {{variables}}.
    #[arg(long)]
    pub resolve: bool,
    /// Environment for --resolve. Default: the workspace's default_environment.
    #[arg(long, short, value_name = "NAME", requires = "resolve")]
    pub env: Option<String>,
    /// A variable for --resolve; wins over every other source. Repeatable.
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var, requires = "resolve")]
    pub vars: Vec<(String, String)>,
    /// With --resolve, print secret values instead of ••••.
    #[arg(long, requires = "resolve")]
    pub reveal_secrets: bool,
    /// Print the action's JSON output.
    #[arg(long)]
    pub json: bool,
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

pub fn run(global: &GlobalArgs, args: &ExportArgs) -> anyhow::Result<Code> {
    block_on(global, export(global, args))
}

async fn export(global: &GlobalArgs, args: &ExportArgs) -> anyhow::Result<Code> {
    let ExportCommand::Curl(curl) = &args.command;
    let cwd = std::env::current_dir()?;
    let root = workspace_root(curl.workspace.as_deref(), &cwd)?;
    let backend = open(global).await?.backend;
    let ws = open_workspace(&*backend, &root).await?;

    let mut input = Map::new();
    input.insert("workspace".into(), json!(ws.workspace.id));
    input.insert("id".into(), json!(curl.id));
    input.insert("resolve".into(), json!(curl.resolve));
    input.insert("reveal_secrets".into(), json!(curl.reveal_secrets));
    if let Some(env) = &curl.env {
        input.insert("env".into(), json!(env));
    }
    if !curl.vars.is_empty() {
        let vars: Map<String, Value> = curl
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        input.insert("vars".into(), Value::Object(vars));
    }
    let output = match invoke(&*backend, "request.to_curl", Value::Object(input)).await {
        Ok(output) => output,
        Err(e) => return fail(&e),
    };
    if curl.json {
        println!("{}", to_json(&output, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    for warning in output["warnings"].as_array().into_iter().flatten() {
        if let Some(warning) = warning.as_str() {
            eprintln!("warning: {warning}");
        }
    }
    println!("{}", output["command"].as_str().unwrap_or_default());
    Ok(Code::OK)
}

fn fail(error: &ActionError) -> anyhow::Result<Code> {
    eprintln!("{}", to_json(error, std::io::stderr().is_terminal())?);
    Ok(code_for(error.code))
}
