//! `dispatch eval list | run` (ARCHITECTURE.md §8c): run an eval file's
//! cases and check their assertions, CI-friendly.
//!
//! `run` prints one line per case and model (✓/✗, latency, the first failed
//! assertion) and a summary; progress goes to stderr as cases finish.
//! `--json` prints only the `eval.run` result.
//!
//! Exit codes: 0 when the pass rate meets the eval's threshold; 1 when it
//! doesn't (or a run errored); 2 usage, workspace, unknown eval, missing
//! variables or no credentials.

use clap::{Args, Subcommand};
use dispatcher_core::events::Event;
use futures::StreamExt;
use futures::future::FutureExt;
use serde_json::{Value, json};

use crate::cli::GlobalArgs;
use crate::commands::prompt::{WorkspaceArg, action_exit, print_diagnostics, workspace};
use crate::commands::{block_on, invoke, stdout_is_tty, to_json};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct EvalArgs {
    #[command(subcommand)]
    pub command: EvalCommand,
}

#[derive(Debug, Subcommand)]
pub enum EvalCommand {
    /// List the evals under evals/.
    List(ListArgs),
    /// Run an eval; exits 1 when it fails.
    Run(RunArgs),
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
pub struct RunArgs {
    /// The eval id (path under evals/ without .toml).
    pub id: String,
    /// Run on this model instead of the eval's (repeatable):
    /// `[provider:]model`.
    #[arg(long = "model", value_name = "MODEL")]
    pub models: Vec<String>,
    /// The workspace environment for variables and secrets.
    #[arg(long, value_name = "NAME")]
    pub env: Option<String>,
    /// Cases in flight at once (1 to 16; default: the eval's, else 4).
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=16))]
    pub concurrency: Option<u32>,
    #[command(flatten)]
    pub workspace: WorkspaceArg,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &EvalArgs) -> anyhow::Result<Code> {
    match &args.command {
        EvalCommand::List(a) => block_on(global, list(global, a)),
        EvalCommand::Run(a) => block_on(global, run_eval(global, a)),
    }
}

async fn list(global: &GlobalArgs, args: &ListArgs) -> anyhow::Result<Code> {
    let (backend, root) = workspace(global, &args.workspace).await?;
    let out = invoke(&*backend, "eval.list", json!({ "workspace": root }))
        .await
        .map_err(|e| action_exit(&e))?;
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    for e in out["evals"].as_array().into_iter().flatten() {
        println!(
            "{}  {}  prompt {} · {} case{}",
            e["id"].as_str().unwrap_or_default(),
            e["name"].as_str().unwrap_or_default(),
            e["prompt"].as_str().unwrap_or_default(),
            e["cases"].as_u64().unwrap_or(0),
            if e["cases"] == 1 { "" } else { "s" }
        );
    }
    print_diagnostics(&out);
    Ok(Code::OK)
}

async fn run_eval(global: &GlobalArgs, args: &RunArgs) -> anyhow::Result<Code> {
    let (backend, root) = workspace(global, &args.workspace).await?;
    let eval_run_id = format!("cli-{}", uuid::Uuid::new_v4().simple());
    let mut input = json!({
        "workspace": root,
        "id": args.id,
        "eval_run_id": eval_run_id,
    });
    if !args.models.is_empty() {
        input["models"] = json!(args.models);
    }
    if let Some(env) = &args.env {
        input["env"] = json!(env);
    }
    if let Some(n) = args.concurrency {
        input["concurrency"] = json!(n);
    }

    // Progress on stderr as cases finish.
    let mut events = backend.subscribe().await.ok();
    let mut call = invoke(&*backend, "eval.run", input).boxed();
    let result = loop {
        let Some(stream) = events.as_mut() else {
            break (&mut call).await;
        };
        tokio::select! {
            result = &mut call => break result,
            event = stream.next() => match event {
                Some(Ok(Event::EvalCaseFinished { eval_run_id: id, case, model, passed }))
                    if id == eval_run_id && !args.json =>
                {
                    eprintln!("  {} {case} on {model}", if passed { "✓" } else { "✗" });
                }
                Some(_) => {}
                None => events = None,
            },
        }
    };
    let out = result.map_err(|e| action_exit(&e))?;
    let ok = out["summary"]["ok"] == true;
    let code = if ok { Code::OK } else { Code::FAILED };
    if args.json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(code);
    }
    print_results(&out);
    Ok(code)
}

fn print_results(out: &Value) {
    let results = out["results"].as_array().cloned().unwrap_or_default();
    let case_w = results
        .iter()
        .filter_map(|r| r["case"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(4);
    let model_w = results
        .iter()
        .filter_map(|r| r["model"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(5);
    for r in &results {
        let mark = if r["passed"] == true { "✓" } else { "✗" };
        let why = if let Some(message) = r["error"]["message"].as_str() {
            format!("error: {message}")
        } else {
            r["assertions"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|a| a["passed"] == false)
                .map(|a| {
                    format!(
                        "{}: {}",
                        a["type"].as_str().unwrap_or("?"),
                        a["message"].as_str().unwrap_or("failed")
                    )
                })
                .unwrap_or_default()
        };
        println!(
            "{mark} {:case_w$}  {:model_w$}  {:>6} ms  {why}",
            r["case"].as_str().unwrap_or("?"),
            r["model"].as_str().unwrap_or("?"),
            r["latency_ms"].as_u64().unwrap_or(0),
        );
    }
    let s = &out["summary"];
    let pct = |v: &Value| (v.as_f64().unwrap_or(0.0) * 100.0).round();
    println!(
        "{} cases: {} passed, {} failed, {} errored · pass rate {}% (threshold {}%) · {} in / {} out tokens · {}",
        s["total"],
        s["passed"],
        s["failed"],
        s["errored"],
        pct(&s["pass_rate"]),
        pct(&s["threshold"]),
        s["usage"]["input_tokens"],
        s["usage"]["output_tokens"],
        if s["ok"] == true { "PASS" } else { "FAIL" }
    );
}
