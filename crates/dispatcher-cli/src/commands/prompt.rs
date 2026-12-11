//! `dispatch prompt list | run | compare` (ARCHITECTURE.md §8d): the AI
//! module's prompt files, run from the terminal.
//!
//! - `run` streams the answer (`PromptRunDelta` events) to stdout and prints
//!   tool calls and a stats line (stop reason, model, latency, time to first
//!   token, tokens, run id) to stderr. `--json` prints only the run record.
//! - `compare` prints each model's answer and stats, then a table.
//!
//! Exit codes: 0 ok; 1 a failed run (or any failed model in a compare), a
//! refusal or `max_tokens`; 2 usage, workspace, unknown prompt, missing
//! variables or no credentials.

use std::io::Write;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use dispatcher_core::action::ActionError;
use dispatcher_core::events::Event;
use dispatcher_protocol::Backend;
use futures::StreamExt;
use futures::future::FutureExt;
use serde_json::{Map, Value, json};

use crate::cli::GlobalArgs;
use crate::commands::run::parse_var;
use crate::commands::{block_on, code_for, invoke, open, open_workspace, to_json, workspace_root};
use crate::exit::{Code, Exit};

#[derive(Debug, Args)]
pub struct PromptArgs {
    #[command(subcommand)]
    pub command: PromptCommand,
}

#[derive(Debug, Subcommand)]
pub enum PromptCommand {
    /// List the prompts under prompts/.
    List(ListArgs),
    /// Run a prompt and stream the answer.
    Run(RunArgs),
    /// Run a prompt on several models at once and compare.
    Compare(CompareArgs),
}

#[derive(Debug, Args)]
pub struct WorkspaceArg {
    /// The workspace (or a directory inside it). Default: found by walking
    /// up from the current directory.
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[command(flatten)]
    pub workspace: WorkspaceArg,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct VarsArgs {
    /// A variable, `NAME=VALUE` (repeatable); wins over the prompt's [vars].
    #[arg(long = "var", value_name = "NAME=VALUE", value_parser = parse_var)]
    pub vars: Vec<(String, String)>,
    /// The workspace environment for variables and secrets (default: the
    /// workspace's default environment).
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,
    #[command(flatten)]
    pub workspace: WorkspaceArg,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The prompt id (path under prompts/ without .toml).
    pub id: String,
    /// `[provider:]model`, overriding the prompt's.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    #[command(flatten)]
    pub vars: VarsArgs,
    /// Print the run record as JSON (no streaming).
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CompareArgs {
    /// The prompt id.
    pub id: String,
    /// A model to compare (repeat, 1 to 8): `[provider:]model`.
    #[arg(long = "model", value_name = "MODEL", required = true)]
    pub models: Vec<String>,
    #[command(flatten)]
    pub vars: VarsArgs,
    /// Print `{group_id, runs}` as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &PromptArgs) -> anyhow::Result<Code> {
    match &args.command {
        PromptCommand::List(a) => block_on(global, list(global, a)),
        PromptCommand::Run(a) => block_on(global, run_prompt(global, a)),
        PromptCommand::Compare(a) => block_on(global, compare(global, a)),
    }
}

/// Opens the backend and the workspace; returns the workspace root to pass
/// as `workspace`.
pub(crate) async fn workspace(
    global: &GlobalArgs,
    arg: &WorkspaceArg,
) -> anyhow::Result<(std::sync::Arc<dyn Backend>, String)> {
    let cwd = std::env::current_dir()?;
    let root = workspace_root(arg.workspace.as_deref(), &cwd)?;
    let opened = open(global).await?;
    let ws = open_workspace(&*opened.backend, &root).await?;
    Ok((opened.backend, ws.workspace.root))
}

/// An action error as an exit: usage (2) for bad input, unknown ids and
/// missing credentials, else failed (1).
pub(crate) fn action_exit(e: &ActionError) -> Exit {
    let no_credentials = e
        .details
        .as_ref()
        .and_then(|d| d.get("kind"))
        .and_then(Value::as_str)
        == Some("no_credentials");
    let code = if no_credentials {
        Code::USAGE
    } else {
        code_for(e.code)
    };
    let mut message = e.to_string();
    if let Some(missing) = e
        .details
        .as_ref()
        .and_then(|d| d.get("missing"))
        .and_then(Value::as_array)
    {
        let names: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
        message.push_str(&format!(
            "\nhint: pass them with --var {}=..., or define them in the prompt's [vars] or the environment",
            names.first().copied().unwrap_or("NAME")
        ));
    }
    if no_credentials {
        message.push_str(
            "\nhint: run `ant auth login`, set ANTHROPIC_API_KEY, or `dispatch agent login`",
        );
    }
    Exit::new(code, message)
}

async fn list(global: &GlobalArgs, args: &ListArgs) -> anyhow::Result<Code> {
    let (backend, root) = workspace(global, &args.workspace).await?;
    let out = invoke(&*backend, "prompt.list", json!({ "workspace": root }))
        .await
        .map_err(|e| action_exit(&e))?;
    if args.json {
        println!("{}", to_json(&out, crate::commands::stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let prompts = out["prompts"].as_array().cloned().unwrap_or_default();
    if prompts.is_empty() {
        eprintln!("no prompts: add TOML files under prompts/ (see ARCHITECTURE.md §8d)");
    }
    let width = prompts
        .iter()
        .filter_map(|p| p["id"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    for p in &prompts {
        println!(
            "{:width$}  {}{}",
            p["id"].as_str().unwrap_or_default(),
            p["name"].as_str().unwrap_or_default(),
            p["model"]
                .as_str()
                .map(|m| format!("  ({m})"))
                .unwrap_or_default(),
        );
    }
    print_diagnostics(&out);
    Ok(Code::OK)
}

pub(crate) fn print_diagnostics(out: &Value) {
    for d in out["diagnostics"].as_array().into_iter().flatten() {
        eprintln!(
            "{}: {}: {}",
            d["severity"].as_str().unwrap_or("warning"),
            d["path"].as_str().unwrap_or_default(),
            d["message"].as_str().unwrap_or_default()
        );
    }
}

fn vars_json(vars: &[(String, String)]) -> Value {
    Value::Object(
        vars.iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect::<Map<String, Value>>(),
    )
}

async fn run_prompt(global: &GlobalArgs, args: &RunArgs) -> anyhow::Result<Code> {
    let (backend, root) = workspace(global, &args.vars.workspace).await?;
    let run_id = format!("cli-{}", uuid::Uuid::new_v4().simple());
    let mut input = json!({
        "workspace": root,
        "id": args.id,
        "vars": vars_json(&args.vars.vars),
        "run_id": run_id,
    });
    if let Some(env) = &args.vars.env {
        input["env"] = json!(env);
    }
    if let Some(model) = &args.model {
        input["model"] = json!(model);
    }
    if args.json {
        let record = invoke(&*backend, "prompt.run", input)
            .await
            .map_err(|e| action_exit(&e))?;
        println!("{}", to_json(&record, crate::commands::stdout_is_tty())?);
        return Ok(exit_for_record(&record));
    }

    let mut events = backend
        .subscribe()
        .await
        .map_err(|e| anyhow::anyhow!("cannot watch events: {e}"))?;
    let mut call = invoke(&*backend, "prompt.run", input).boxed();
    let mut printed = String::new();
    let mut stdout = std::io::stdout();
    let result = loop {
        tokio::select! {
            result = &mut call => break result,
            event = events.next() => match event {
                Some(Ok(event)) => show_event(&event, &run_id, &mut printed, &mut stdout),
                Some(Err(_)) => {}
                None => break (&mut call).await,
            },
        }
    };
    // Events that were already queued when the call returned.
    while let Some(Some(Ok(event))) = events.next().now_or_never() {
        show_event(&event, &run_id, &mut printed, &mut stdout);
    }
    let record = result.map_err(|e| {
        if !printed.is_empty() {
            println!();
        }
        action_exit(&e)
    })?;
    let text = record["text"].as_str().unwrap_or_default();
    // Text the stream didn't deliver (a lagged subscriber).
    if let Some(rest) = text.strip_prefix(printed.as_str()) {
        print!("{rest}");
    } else if printed.is_empty() {
        print!("{text}");
    }
    if !text.is_empty() {
        println!();
    }
    stdout.flush().ok();
    print_tool_calls(&record);
    eprintln!("{}", stats_line(&record));
    Ok(exit_for_record(&record))
}

fn show_event(event: &Event, run_id: &str, printed: &mut String, out: &mut std::io::Stdout) {
    if let Event::PromptRunDelta { run_id: id, text } = event
        && id == run_id
    {
        print!("{text}");
        out.flush().ok();
        printed.push_str(text);
    }
}

fn print_tool_calls(record: &Value) {
    for call in record["tool_calls"].as_array().into_iter().flatten() {
        let input = serde_json::to_string(&call["input"]).unwrap_or_default();
        eprintln!(
            "→ {} {}",
            call["name"].as_str().unwrap_or("?"),
            short(&input, 120)
        );
        match call["source"].as_str() {
            Some("none") => eprintln!("  (not answered: no response or action in the prompt)"),
            Some(source) => {
                let output = serde_json::to_string(&call["output"]).unwrap_or_default();
                let mark = if call["is_error"] == true {
                    "✗"
                } else {
                    "✓"
                };
                eprintln!("  {mark} {source} {}", short(&output, 160));
            }
            None => {}
        }
    }
}

fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

pub(crate) fn stats_line(record: &Value) -> String {
    let mut parts = vec![
        record["stop_reason"].as_str().unwrap_or("?").to_owned(),
        record["model_used"]
            .as_str()
            .or(record["model"].as_str())
            .unwrap_or("?")
            .to_owned(),
        format!("{} ms", record["latency_ms"].as_u64().unwrap_or(0)),
    ];
    if let Some(ttft) = record["ttft_ms"].as_u64() {
        parts.push(format!("ttft {ttft} ms"));
    }
    parts.push(format!(
        "{} in / {} out tokens",
        record["usage"]["input_tokens"].as_u64().unwrap_or(0),
        record["usage"]["output_tokens"].as_u64().unwrap_or(0)
    ));
    let calls = record["tool_calls"].as_array().map_or(0, Vec::len);
    if calls > 0 {
        parts.push(format!(
            "{calls} tool call{}",
            if calls == 1 { "" } else { "s" }
        ));
    }
    parts.push(format!("run {}", record["run_id"].as_str().unwrap_or("?")));
    parts.join(" · ")
}

/// 0 for a finished run, 1 for a failed run, a refusal or a cut-off answer.
fn exit_for_record(record: &Value) -> Code {
    let ok = record["ok"] == true;
    match record["stop_reason"].as_str() {
        _ if !ok => Code::FAILED,
        Some("refusal") | Some("max_tokens") => Code::FAILED,
        _ => Code::OK,
    }
}

async fn compare(global: &GlobalArgs, args: &CompareArgs) -> anyhow::Result<Code> {
    let (backend, root) = workspace(global, &args.vars.workspace).await?;
    let mut input = json!({
        "workspace": root,
        "id": args.id,
        "models": args.models,
        "vars": vars_json(&args.vars.vars),
    });
    if let Some(env) = &args.vars.env {
        input["env"] = json!(env);
    }
    let out = invoke(&*backend, "prompt.compare", input)
        .await
        .map_err(|e| action_exit(&e))?;
    let runs = out["runs"].as_array().cloned().unwrap_or_default();
    let code = if runs.iter().all(|r| exit_for_record(r) == Code::OK) {
        Code::OK
    } else {
        Code::FAILED
    };
    if args.json {
        println!("{}", to_json(&out, crate::commands::stdout_is_tty())?);
        return Ok(code);
    }
    for run in &runs {
        let mark = if exit_for_record(run) == Code::OK {
            "✓"
        } else {
            "✗"
        };
        println!("── {mark} {} ──", run["model"].as_str().unwrap_or("?"));
        match run["error"]["message"].as_str() {
            Some(message) => println!("error: {message}"),
            None => println!("{}", run["text"].as_str().unwrap_or_default()),
        }
        print_tool_calls(run);
        println!();
    }
    let width = runs
        .iter()
        .filter_map(|r| r["model"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(5);
    println!(
        "{:width$}  {:>10}  {:>8}  {:>9}  {:>9}  stop",
        "model", "latency", "ttft", "in", "out"
    );
    for run in &runs {
        println!(
            "{:width$}  {:>7} ms  {:>8}  {:>9}  {:>9}  {}",
            run["model"].as_str().unwrap_or("?"),
            run["latency_ms"].as_u64().unwrap_or(0),
            run["ttft_ms"]
                .as_u64()
                .map(|t| format!("{t} ms"))
                .unwrap_or_else(|| "-".into()),
            run["usage"]["input_tokens"].as_u64().unwrap_or(0),
            run["usage"]["output_tokens"].as_u64().unwrap_or(0),
            run["stop_reason"].as_str().unwrap_or("?"),
        );
    }
    eprintln!("group {}", out["group_id"].as_str().unwrap_or("?"));
    Ok(code)
}
