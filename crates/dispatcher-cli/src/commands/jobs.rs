//! `dispatch jobs list|get|cancel`: background jobs (from `call --detach`,
//! the app or agents). Jobs live in the daemon; an embedded backend has
//! none, so without `--no-daemon` a missing daemon exits 3.

use std::io::IsTerminal;

use clap::{Args, Subcommand};
use dispatcher_core::action::{ActionError, Job, JobId};

use crate::backend::{BackendKind, EmbeddedReason, OpenedBackend};
use crate::cli::GlobalArgs;
use crate::commands::{block_on, code_for, open_daemon_state, stdout_is_tty, to_json};
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct JobsArgs {
    #[command(subcommand)]
    pub command: JobsCommand,
}

#[derive(Debug, Subcommand)]
pub enum JobsCommand {
    /// List every known job, oldest first.
    List(ListArgs),
    /// Print one job (state and result) as JSON.
    Get {
        /// The job id.
        id: String,
    },
    /// Ask a job to stop.
    Cancel {
        /// The job id.
        id: String,
    },
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Print the jobs as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &JobsArgs) -> anyhow::Result<Code> {
    block_on(global, jobs(global, args))
}

fn fail(error: &ActionError) -> anyhow::Result<Code> {
    eprintln!("{}", to_json(error, std::io::stderr().is_terminal())?);
    Ok(code_for(error.code))
}

async fn jobs(global: &GlobalArgs, args: &JobsArgs) -> anyhow::Result<Code> {
    let OpenedBackend { backend, kind } = open_daemon_state(global).await?;
    if matches!(
        kind,
        BackendKind::Embedded(EmbeddedReason::NoDaemon | EmbeddedReason::Ci)
    ) {
        println!("not running (jobs live in the daemon; see `dispatch daemon start`)");
        return Ok(Code::NOT_RUNNING);
    }
    match &args.command {
        JobsCommand::List(list) => {
            let jobs = match backend.jobs().await {
                Ok(jobs) => jobs,
                Err(e) => return fail(&e),
            };
            if list.json {
                println!("{}", to_json(&jobs, stdout_is_tty())?);
            } else {
                print!("{}", table(&jobs));
            }
            Ok(Code::OK)
        }
        JobsCommand::Get { id } => match backend.job(JobId::from_string(id.clone())).await {
            Ok(Some(job)) => {
                println!("{}", to_json(&job, stdout_is_tty())?);
                Ok(Code::OK)
            }
            Ok(None) => fail(&ActionError::not_found(format!("no job {id:?}"))),
            Err(e) => fail(&e),
        },
        JobsCommand::Cancel { id } => {
            match backend.cancel_job(JobId::from_string(id.clone())).await {
                Ok(true) => {
                    println!("cancelling {id}");
                    Ok(Code::OK)
                }
                Ok(false) => fail(&ActionError::not_found(format!(
                    "no running job {id:?} (unknown or already finished)"
                ))),
                Err(e) => fail(&e),
            }
        }
    }
}

fn table(jobs: &[Job]) -> String {
    if jobs.is_empty() {
        return "no jobs\n".to_owned();
    }
    let rows: Vec<(String, String, String)> = jobs
        .iter()
        .map(|j| {
            let state = serde_json::to_value(j.state.status())
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            (j.id.to_string(), j.action.clone(), state)
        })
        .collect();
    let id_w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(2);
    let action_w = rows.iter().map(|r| r.1.len()).max().unwrap_or(0).max(6);
    let mut out = format!("{:<id_w$}  {:<action_w$}  STATE\n", "ID", "ACTION");
    for (id, action, state) in rows {
        out.push_str(&format!("{id:<id_w$}  {action:<action_w$}  {state}\n"));
    }
    out
}
