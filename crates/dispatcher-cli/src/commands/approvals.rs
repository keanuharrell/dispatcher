//! `dispatch approvals [list|watch|allow|deny|grants|revoke|rules]`: answer
//! the approvals agents and MCP clients are waiting for, and manage the rules
//! that decide when they ask (ARCHITECTURE.md §8b).
//!
//! Approvals live in the daemon, so apart from `rules` (files, see
//! [`approval_rules`](super::approval_rules)) this never runs embedded and
//! never starts a daemon: without one it exits 3. `watch` is a terminal approval
//! console, e.g. next to Claude Code using Dispatcher over MCP.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;

use anstream::{eprintln, println};
use anstyle::AnsiColor;
use anyhow::Context;
use clap::{Args, Subcommand};
use dispatcher_core::action::{
    ActionError, ApprovalDecision, Caller, ErrorCode, PendingApproval, SessionGrant,
};
use dispatcher_core::events::Event;
use dispatcher_protocol::{Backend, Client};
use futures::StreamExt;
use serde_json::json;

use crate::cli::GlobalArgs;
use crate::commands::approval_rules::{self, RulesArgs};
use crate::commands::console::{
    StdinLines, caller_label, dim, parse_answer, print_approval_prompt, respond, short_json, style,
};
use crate::commands::harness::find_program;
use crate::commands::{block_on, code_for, invoke, stdout_is_tty, to_json};
use crate::daemon_spawn::connect;
use crate::exit::Code;

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// List pending approvals (the default).
    List(JsonArg),
    /// Prompt for each pending and new approval until Ctrl-C.
    #[command(after_help = "Examples:\n  \
        dispatch approvals watch\n  \
        dispatch approvals watch --rex   # inside Rex: in a split beside this pane")]
    Watch(WatchArgs),
    /// Allow a pending approval.
    Allow {
        /// The approval id (from `list`).
        id: String,
        /// Also allow this caller to run this action without asking, until
        /// the daemon restarts; for a request, only to the same host and
        /// environment with the same kind of method (read or write).
        #[arg(long)]
        session: bool,
    },
    /// Deny a pending approval.
    Deny {
        /// The approval id (from `list`).
        id: String,
        /// Told to the caller (the agent sees it).
        #[arg(long, value_name = "TEXT")]
        reason: Option<String>,
    },
    /// List session grants (from `allow --session`).
    Grants(JsonArg),
    /// Remove a session grant, so the caller is asked again.
    Revoke {
        /// The grant id (from `grants`).
        grant_id: String,
    },
    /// The rules that decide when agents and MCP clients are asked
    /// (`list`, `add`, `rm`, `test`).
    Rules(RulesArgs),
}

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Inside Rex ($REX_SESSION set), open the watcher in a split to the
    /// right of the current pane and return. Outside Rex, or without the
    /// `rex` CLI, it says so and watches here.
    #[arg(long)]
    pub rex: bool,
}

#[derive(Debug, Args)]
pub struct JsonArg {
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(global: &GlobalArgs, args: &ApprovalsArgs) -> anyhow::Result<Code> {
    if let Some(ApprovalsCommand::Rules(rules)) = &args.command {
        return block_on(global, approval_rules::run(global, rules));
    }
    if let Some(ApprovalsCommand::Watch(WatchArgs { rex: true })) = &args.command {
        let rex = RexEnv::from_process();
        return block_on(global, watch_in_rex(global, &rex));
    }
    block_on(global, approvals(global, args))
}

/// What `watch --rex` needs from the environment.
#[derive(Debug, Clone, Default)]
pub struct RexEnv {
    /// `$REX_SESSION`: set by Rex in its terminals.
    pub session: Option<String>,
    /// `$REX_BLOCK`: the pane this command runs in.
    pub block: Option<String>,
    /// The `rex` CLI on `$PATH`.
    pub program: Option<PathBuf>,
}

impl RexEnv {
    fn from_process() -> Self {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        Self {
            session: var("REX_SESSION"),
            block: var("REX_BLOCK"),
            program: find_program(std::env::var_os("PATH").as_deref(), "rex"),
        }
    }
}

/// `rex split` arguments that run `watch` (`exe`, `global_args`) beside
/// the current pane, or why it can't.
pub fn rex_split_args(
    rex: &RexEnv,
    exe: &str,
    global_args: &[String],
) -> Result<(PathBuf, Vec<String>), &'static str> {
    let Some(session) = &rex.session else {
        return Err("not inside Rex ($REX_SESSION is unset)");
    };
    let Some(program) = &rex.program else {
        return Err("the rex CLI is not on PATH");
    };
    let mut args: Vec<String> = vec!["split".into(), "-s".into(), session.clone()];
    if let Some(block) = &rex.block {
        args.extend(["-b".into(), block.clone()]);
    }
    args.extend([
        "--split=right".into(),
        "--label".into(),
        "approvals".into(),
        // Keep typing in the agent's pane; click over to answer.
        "--focus=false".into(),
        // Start the command directly, so its arguments stay argv (a socket
        // path with spaces) instead of going through a shell.
        "--shell=none".into(),
        "--".into(),
        exe.to_owned(),
    ]);
    args.extend(global_args.iter().cloned());
    args.extend(["approvals".into(), "watch".into()]);
    Ok((program.clone(), args))
}

/// `watch --rex`: a Rex split running `dispatch approvals watch`, or, when
/// that isn't possible, the watcher right here.
async fn watch_in_rex(global: &GlobalArgs, rex: &RexEnv) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    let Some((client, init)) = connect(&socket).await? else {
        println!("{NOT_RUNNING}");
        return Ok(Code::NOT_RUNNING);
    };
    warn_if_other_build(&init);
    let exe = crate::commands::mcp_config::stdio_command()?;
    let mut global_args = Vec::new();
    if let Some(socket) = &global.socket {
        global_args.extend(["--socket".to_owned(), socket.display().to_string()]);
    }
    match rex_split_args(rex, &exe, &global_args) {
        Ok((program, args)) => {
            // `rex split` returns once the pane exists.
            let out = std::process::Command::new(&program)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .output();
            match out {
                Ok(out) if out.status.success() => {
                    eprintln!("opened `dispatch approvals watch` in a Rex split to the right");
                    return Ok(Code::OK);
                }
                Ok(out) => eprintln!(
                    "`rex split` failed ({}): {}; watching here instead",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => eprintln!(
                    "cannot run {}: {e}; watching here instead",
                    program.display()
                ),
            }
        }
        Err(why) => eprintln!("{why}: watching here instead"),
    }
    watch(&client).await
}

/// Approvals live in this daemon: never restart it, but say when it is
/// another build.
fn warn_if_other_build(init: &windlass_protocol::InitializeResult) {
    let local = crate::daemon_spawn::local_build();
    let fresh = windlass_protocol::build_info::freshness(&local, &init.server);
    if fresh != windlass_protocol::Freshness::Current {
        eprintln!(
            "warning: the daemon (pid {}) is another build ({}) than this dispatch ({}); \
             `dispatch daemon status` shows more",
            init.server.pid,
            init.server.label(),
            local.label()
        );
    }
}

const NOT_RUNNING: &str = "not running (approvals live in the daemon; start it with \
`dispatch daemon start`, or run the agent, which starts it)";

fn fail(e: &ActionError) -> Code {
    if e.code == ErrorCode::NotFound {
        eprintln!(
            "error: {} (already answered, expired or cancelled?)",
            e.message
        );
    } else {
        eprintln!("error: {}", e.message);
    }
    code_for(e.code)
}

async fn approvals(global: &GlobalArgs, args: &ApprovalsArgs) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    let Some((client, init)) = connect(&socket).await? else {
        println!("{NOT_RUNNING}");
        return Ok(Code::NOT_RUNNING);
    };
    warn_if_other_build(&init);
    let backend: &dyn Backend = &client;
    match &args.command {
        None => list(backend, false).await,
        Some(ApprovalsCommand::List(a)) => list(backend, a.json).await,
        Some(ApprovalsCommand::Watch(_)) => watch(&client).await,
        Some(ApprovalsCommand::Allow { id, session }) => {
            let decision = if *session {
                ApprovalDecision::AllowSession
            } else {
                ApprovalDecision::AllowOnce
            };
            answer(backend, id, decision, None).await
        }
        Some(ApprovalsCommand::Deny { id, reason }) => {
            answer(backend, id, ApprovalDecision::Deny, reason.as_deref()).await
        }
        Some(ApprovalsCommand::Grants(a)) => grants(backend, a.json).await,
        // Handled in `run`, without connecting first.
        Some(ApprovalsCommand::Rules(rules)) => approval_rules::run(global, rules).await,
        Some(ApprovalsCommand::Revoke { grant_id }) => {
            match invoke(backend, "approval.revoke", json!({ "grant_id": grant_id })).await {
                Ok(out) => {
                    let action = out["grant"]["action"].as_str().unwrap_or("?");
                    println!("revoked {grant_id} ({action})");
                    Ok(Code::OK)
                }
                Err(e) => Ok(fail(&e)),
            }
        }
    }
}

async fn pending(backend: &dyn Backend) -> Result<Vec<PendingApproval>, ActionError> {
    let out = invoke(backend, "approval.list", json!({})).await?;
    serde_json::from_value(out["approvals"].clone())
        .map_err(|e| ActionError::internal(format!("unexpected approval.list output: {e}")))
}

async fn list(backend: &dyn Backend, json: bool) -> anyhow::Result<Code> {
    let approvals = match pending(backend).await {
        Ok(a) => a,
        Err(e) => return Ok(fail(&e)),
    };
    if json {
        println!(
            "{}",
            to_json(&json!({ "approvals": approvals }), stdout_is_tty())?
        );
        return Ok(Code::OK);
    }
    if approvals.is_empty() {
        println!("no pending approvals");
        return Ok(Code::OK);
    }
    let now = now_ms();
    let id_w = approvals
        .iter()
        .map(|a| a.approval_id.len())
        .max()
        .unwrap_or(2);
    let callers: Vec<String> = approvals.iter().map(|a| caller_label(&a.caller)).collect();
    let caller_w = callers
        .iter()
        .map(|c| c.chars().count())
        .max()
        .unwrap_or(6)
        .max(6);
    let action_w = approvals
        .iter()
        .map(|a| a.action.len())
        .max()
        .unwrap_or(6)
        .max(6);
    println!(
        "{:<id_w$}  {:<caller_w$}  {:<action_w$}  {:<9}  INPUT",
        "ID", "CALLER", "ACTION", "EXPIRES"
    );
    for (a, caller) in approvals.iter().zip(&callers) {
        println!(
            "{:<id_w$}  {:<caller_w$}  {:<action_w$}  {:<9}  {}",
            a.approval_id,
            caller,
            a.action,
            format!("in {}", remaining(now, a.expires_ms)),
            short_json(&a.input, 80)
        );
    }
    Ok(Code::OK)
}

async fn grants(backend: &dyn Backend, json: bool) -> anyhow::Result<Code> {
    let out = match invoke(backend, "approval.grants", json!({})).await {
        Ok(out) => out,
        Err(e) => return Ok(fail(&e)),
    };
    if json {
        println!("{}", to_json(&out, stdout_is_tty())?);
        return Ok(Code::OK);
    }
    let grants: Vec<SessionGrant> = serde_json::from_value(out["grants"].clone())
        .context("unexpected approval.grants output")?;
    if grants.is_empty() {
        println!("no session grants");
        return Ok(Code::OK);
    }
    let id_w = grants.iter().map(|g| g.grant_id.len()).max().unwrap_or(2);
    println!("{:<id_w$}  CALLER  ACTION", "ID");
    for g in &grants {
        let scope = g
            .scope
            .as_deref()
            .map(|s| format!(" ({s})"))
            .unwrap_or_default();
        println!(
            "{:<id_w$}  {}  {}{scope}",
            g.grant_id,
            caller_label(&g.caller),
            g.action
        );
    }
    Ok(Code::OK)
}

async fn answer(
    backend: &dyn Backend,
    id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> anyhow::Result<Code> {
    match respond(backend, id, decision, reason).await {
        Ok(out) => {
            let caller = serde_json::from_value::<Caller>(out["caller"].clone())
                .map(|c| caller_label(&c))
                .unwrap_or_else(|_| "?".into());
            println!(
                "{} {id} ({} by {caller})",
                decision_word(decision),
                out["action"].as_str().unwrap_or("?"),
            );
            Ok(Code::OK)
        }
        Err(e) => Ok(fail(&e)),
    }
}

fn decision_word(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::AllowOnce => "allowed",
        ApprovalDecision::AllowSession => "allowed for the session",
        ApprovalDecision::Deny => "denied",
    }
}

/// Prompts for every pending approval, then for each new one, until Ctrl-C
/// (exit 130) or the daemon goes away (exit 3). Lines come from stdin, so
/// answers can also be piped; at end of input it keeps printing requests.
async fn watch(client: &Client) -> anyhow::Result<Code> {
    let backend: &dyn Backend = client;
    let mut events = backend
        .subscribe()
        .await
        .map_err(|e| anyhow::anyhow!("cannot subscribe to events: {e}"))?;
    let mut queue: std::collections::VecDeque<PendingApproval> = match pending(backend).await {
        Ok(list) => list.into(),
        Err(e) => return Ok(fail(&e)),
    };
    let d = dim();
    eprintln!(
        "{d}watching for approvals ({} pending); Ctrl-C to stop{d:#}",
        queue.len()
    );
    let interactive = std::io::stdin().is_terminal();
    let mut stdin = StdinLines::new();
    let mut current: Option<PendingApproval> = None;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        if current.is_none()
            && let Some(next) = queue.pop_front()
        {
            if now_ms() < next.expires_ms {
                stdin.discard_pending();
                print_approval_prompt(&next);
                if stdin.at_eof() {
                    eprintln!();
                } else {
                    current = Some(next);
                }
            }
            continue;
        }
        let answering = current.is_some() && !stdin.at_eof();
        tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                eprintln!();
                return Ok(Code::INTERRUPTED);
            }
            line = stdin.recv(), if answering => {
                let Some(pending) = &current else { continue };
                let Some(line) = line else {
                    eprintln!();
                    if interactive {
                        return Ok(Code::OK);
                    }
                    current = None;
                    continue;
                };
                let Some(decision) = parse_answer(&line) else {
                    print_approval_prompt(pending);
                    continue;
                };
                let id = pending.approval_id.clone();
                current = None;
                match respond(backend, &id, decision, None).await {
                    Ok(_) => eprintln!("{} {id}", decision_word(decision)),
                    Err(e) => {
                        fail(&e);
                    }
                }
            }
            event = events.next() => {
                let Some(event) = event else {
                    eprintln!("the daemon stopped");
                    return Ok(Code::NOT_RUNNING);
                };
                let Ok(event) = event else { continue };
                match event {
                    Event::ApprovalRequested { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id } => {
                        if !queue.iter().any(|p| p.approval_id == approval_id) {
                            queue.push_back(PendingApproval { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id });
                        }
                    }
                    Event::ApprovalResolved { approval_id, decision, by, .. } => {
                        queue.retain(|p| p.approval_id != approval_id);
                        if current.as_ref().is_some_and(|p| p.approval_id == approval_id) {
                            current = None;
                            let decision = serde_json::to_value(decision).ok().and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default();
                            let who = by.as_ref().map(caller_label).unwrap_or_else(|| "nobody".into());
                            let y = style(AnsiColor::Yellow);
                            eprintln!();
                            eprintln!("{y}answered elsewhere ({decision} by {who}){y:#}");
                        }
                    }
                    _ => {}
                }
            }
            // Re-check expiry now and then while idle.
            _ = tokio::time::sleep(Duration::from_secs(30)) => {}
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// `9m`, `42s`: time left until `deadline_ms`.
fn remaining(now: u64, deadline_ms: u64) -> String {
    let secs = deadline_ms.saturating_sub(now) / 1000;
    if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rex_split_beside_the_current_block() {
        let rex = RexEnv {
            session: Some("session:1".into()),
            block: Some("block:2".into()),
            program: Some(PathBuf::from("/bin/rex")),
        };
        let (program, args) =
            rex_split_args(&rex, "/x/dispatch", &["--socket".into(), "/s".into()]).unwrap();
        assert_eq!(program, PathBuf::from("/bin/rex"));
        assert_eq!(
            args.join(" "),
            "split -s session:1 -b block:2 --split=right --label approvals --focus=false \
             --shell=none -- /x/dispatch --socket /s approvals watch"
        );
        let outside = RexEnv {
            session: None,
            ..rex.clone()
        };
        assert!(
            rex_split_args(&outside, "d", &[])
                .unwrap_err()
                .contains("REX_SESSION")
        );
        let no_cli = RexEnv {
            program: None,
            ..rex
        };
        assert!(
            rex_split_args(&no_cli, "d", &[])
                .unwrap_err()
                .contains("rex CLI")
        );
    }

    #[test]
    fn remaining_time() {
        assert_eq!(remaining(0, 600_000), "10m");
        assert_eq!(remaining(0, 42_000), "42s");
        assert_eq!(remaining(10, 0), "0s");
    }
}
