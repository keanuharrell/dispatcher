//! `dispatch call <ACTION_ID> [--input JSON|-] [--detach]`: invoke any
//! action headlessly and print its JSON output.

use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use clap::Args;
use dispatcher_core::action::{ActionError, Invocation};
use dispatcher_core::find_root;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::{block_on, caller, code_for, invoke, open, stdout_is_tty, to_json};
use crate::exit::{Code, Exit};

const CALL_EXAMPLES: &str = "Examples:
  dispatch call workspace.open --input '{\"path\": \".\"}'
  dispatch call request.get --input '{\"id\": \"users/list\"}'
  echo '{\"request\": {\"url\": \"http://localhost:3000/health\"}}' | dispatch call request.send --input -";

#[derive(Debug, Args)]
#[command(after_help = CALL_EXAMPLES, after_long_help = "\
Examples:
  dispatch call workspace.open --input '{\"path\": \".\"}'
  dispatch call request.get --input '{\"id\": \"users/list\"}'
  echo '{\"request\": {\"url\": \"http://localhost:3000/health\"}}' | dispatch call request.send --input -

If the action takes a `workspace` and the input has none, the workspace
containing the current directory (or --workspace) is opened and used.

On error, the ActionError { code, message, details } is printed as JSON on
stderr. Exit codes: 0 ok; 2 invalid_input or not_found; 1 anything else.")]
pub struct CallArgs {
    /// The action id, e.g. `request.send` (see `dispatch actions list`).
    #[arg(value_name = "ACTION_ID")]
    pub action: String,
    /// The input as JSON, or `-` to read it from stdin. Default: `{}`.
    #[arg(long, short, value_name = "JSON|-")]
    pub input: Option<String>,
    /// Start the action as a background job in the daemon and print its id
    /// (see `dispatch jobs`). Needs the daemon.
    #[arg(long)]
    pub detach: bool,
    /// The workspace used to fill in a missing `workspace` input. Default:
    /// found by walking up from the current directory.
    #[arg(long, short, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

pub fn run(global: &GlobalArgs, args: &CallArgs) -> anyhow::Result<Code> {
    block_on(global, call(global, args))
}

/// Prints `error` as JSON on stderr and returns its exit code.
fn fail(error: &ActionError) -> anyhow::Result<Code> {
    let pretty = std::io::stderr().is_terminal();
    eprintln!("{}", to_json(error, pretty)?);
    Ok(code_for(error.code))
}

fn read_input(raw: Option<&str>) -> Result<Value, ActionError> {
    let text = match raw {
        None => return Ok(json!({})),
        Some("-") => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| ActionError::invalid_input(format!("cannot read stdin: {e}")))?;
            text
        }
        Some(text) => text.to_owned(),
    };
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text)
        .map_err(|e| ActionError::invalid_input(format!("--input is not valid JSON: {e}")))
}

async fn call(global: &GlobalArgs, args: &CallArgs) -> anyhow::Result<Code> {
    let mut input = match read_input(args.input.as_deref()) {
        Ok(input) => input,
        Err(e) => return fail(&e),
    };
    let opened = open(global).await?;
    if args.detach && !opened.kind.is_daemon() {
        return Err(Exit::usage(format!(
            "--detach needs the daemon, but this would run {}; \
             start it with `dispatch daemon start` or pass --daemon",
            opened.kind
        ))
        .into());
    }
    let backend = opened.backend;

    // Fill in `workspace` from the discovered workspace, opening it.
    let specs = backend.specs().await?;
    let takes_workspace = specs
        .iter()
        .find(|s| s.id.as_str() == args.action)
        .is_some_and(|s| s.input_schema["properties"].get("workspace").is_some());
    if takes_workspace
        && let Some(object) = input.as_object_mut()
        && !object.contains_key("workspace")
    {
        let cwd = std::env::current_dir()?;
        let start = args.workspace.as_ref().map_or(cwd.clone(), |w| cwd.join(w));
        if let Some(root) = find_root(&start) {
            let opened = match invoke(&*backend, "workspace.open", json!({ "path": root })).await {
                Ok(opened) => opened,
                Err(e) => return fail(&e),
            };
            let root = opened["workspace"]["root"]
                .as_str()
                .map_or_else(|| root.display().to_string(), str::to_owned);
            tracing::info!(workspace = %root, "filled in the workspace input");
            object.insert("workspace".into(), json!(root));
        }
    }

    let invocation = Invocation::new(args.action.clone(), input, caller());
    if args.detach {
        return match backend.spawn_job(invocation).await {
            Ok(job_id) => {
                println!("{job_id}");
                Ok(Code::OK)
            }
            Err(e) => fail(&e),
        };
    }
    match backend.invoke(invocation).await {
        Ok(output) => {
            println!("{}", to_json(&output, stdout_is_tty())?);
            Ok(Code::OK)
        }
        Err(e) => fail(&e),
    }
}
