//! `quarry approvals [list|watch|allow|deny|grants|revoke]`: answer the
//! approvals agents and MCP clients wait for in the daemon.
//!
//! Approvals live in the daemon, so this never runs in-process and never
//! starts a daemon: without one it exits 3. `watch` is a terminal approval
//! console, e.g. next to Claude Code using Quarry.
//!
//! Modelled on `dispatch approvals` (dispatcher-cli), which Quarry can't
//! reuse (docs/plans/quarry-friction.md, F20).

use std::collections::VecDeque;
use std::io::{BufRead, IsTerminal};
use std::path::Path;
use std::time::Duration;

use clap::{Args, Subcommand};
use futures::StreamExt;
use quarry_core::QuarryEvent;
use quarry_core::approvals::{ListApprovalsOutput, ListGrantsOutput, RespondApprovalOutput};
use serde_json::{Value, json};
use windlass_core::action::{
    ActionError, ApprovalDecision, Caller, ErrorCode, Invocation, PendingApproval,
};
use windlass_core::events::Event;
use windlass_core::text::caller_label;
use windlass_protocol::{Backend, Client, kernel_event};

use crate::backend::{connect, local_build};
use crate::cli::GlobalArgs;
use crate::exit::{Code, code_for};
use crate::output;

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    #[command(subcommand)]
    pub command: Option<ApprovalsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ApprovalsCommand {
    /// List pending approvals (the default).
    List,
    /// Prompt for each pending and new approval until Ctrl-C.
    #[command(after_help = "Examples:\n  quarry approvals watch\n  \
        yes y | quarry approvals watch   # allow everything (careful)")]
    Watch,
    /// Allow a pending approval.
    Allow {
        /// The approval id (from `list`).
        id: String,
        /// Also allow what the approval's grant covers (for a write, the
        /// same connection and kind of statement) until the daemon restarts.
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
    Grants,
    /// Remove a session grant, so the caller is asked again.
    Revoke {
        /// The grant id (from `grants`).
        grant_id: String,
    },
}

const NOT_RUNNING: &str = "not running (approvals live in the daemon; start it with `quarry \
daemon start`)";

pub async fn run(global: &GlobalArgs, args: &ApprovalsArgs) -> anyhow::Result<Code> {
    let socket = global.socket_path()?;
    let Some((client, init)) = connect(&socket).await? else {
        println!("{NOT_RUNNING}");
        return Ok(Code::NOT_RUNNING);
    };
    // Approvals live in this daemon: never restart it, but say when it is
    // another build.
    let local = local_build();
    if windlass_protocol::build_info::freshness(&local, &init.server)
        != windlass_protocol::Freshness::Current
    {
        eprintln!(
            "warning: the daemon (pid {}) is another build ({}) than this quarry ({})",
            init.server.pid,
            init.server.label(),
            local.label()
        );
    }
    let json = global.json;
    match &args.command {
        None | Some(ApprovalsCommand::List) => list(&client, json).await,
        Some(ApprovalsCommand::Watch) => watch(&client, &socket).await,
        Some(ApprovalsCommand::Allow { id, session }) => {
            let decision = if *session {
                ApprovalDecision::AllowSession
            } else {
                ApprovalDecision::AllowOnce
            };
            answer(&client, id, decision, None, json).await
        }
        Some(ApprovalsCommand::Deny { id, reason }) => {
            answer(&client, id, ApprovalDecision::Deny, reason.as_deref(), json).await
        }
        Some(ApprovalsCommand::Grants) => grants(&client, json).await,
        Some(ApprovalsCommand::Revoke { grant_id }) => {
            match invoke(&client, "approval.revoke", json!({ "grant_id": grant_id })).await {
                Ok(out) => {
                    if json {
                        println!("{}", output::json(&out)?);
                    } else {
                        let action = out["grant"]["action"].as_str().unwrap_or("?");
                        println!("revoked {grant_id} ({action})");
                    }
                    Ok(Code::OK)
                }
                Err(e) => Ok(fail(&e)),
            }
        }
    }
}

async fn invoke(
    client: &Client<QuarryEvent>,
    action: &str,
    input: Value,
) -> Result<Value, ActionError> {
    // The daemon fixes the caller from the handshake.
    let caller = Caller::Cli {
        client: "quarry-cli".into(),
    };
    Backend::invoke(client, Invocation::new(action, input, caller)).await
}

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

async fn pending(client: &Client<QuarryEvent>) -> Result<Vec<PendingApproval>, ActionError> {
    let out = invoke(client, "approval.list", json!({})).await?;
    serde_json::from_value::<ListApprovalsOutput>(out)
        .map(|o| o.approvals)
        .map_err(|e| ActionError::internal(format!("unexpected approval.list output: {e}")))
}

async fn list(client: &Client<QuarryEvent>, json: bool) -> anyhow::Result<Code> {
    let approvals = match pending(client).await {
        Ok(a) => a,
        Err(e) => return Ok(fail(&e)),
    };
    if json {
        println!("{}", output::json(&json!({ "approvals": approvals }))?);
        return Ok(Code::OK);
    }
    if approvals.is_empty() {
        println!("no pending approvals");
        return Ok(Code::OK);
    }
    let now = now_ms();
    let rows: Vec<Vec<String>> = approvals
        .iter()
        .map(|a| {
            vec![
                a.approval_id.clone(),
                caller_label(&a.caller),
                a.action.clone(),
                format!("in {}", remaining(now, a.expires_ms)),
                a.summary.clone(),
            ]
        })
        .collect();
    println!(
        "{}",
        output::table(
            &["ID", "CALLER", "ACTION", "EXPIRES", "WHAT"].map(String::from),
            &rows
        )
    );
    Ok(Code::OK)
}

async fn grants(client: &Client<QuarryEvent>, json: bool) -> anyhow::Result<Code> {
    let out = match invoke(client, "approval.grants", json!({})).await {
        Ok(out) => out,
        Err(e) => return Ok(fail(&e)),
    };
    if json {
        println!("{}", output::json(&out)?);
        return Ok(Code::OK);
    }
    let grants = serde_json::from_value::<ListGrantsOutput>(out)?.grants;
    if grants.is_empty() {
        println!("no session grants");
        return Ok(Code::OK);
    }
    let rows: Vec<Vec<String>> = grants
        .iter()
        .map(|g| {
            vec![
                g.grant_id.clone(),
                caller_label(&g.caller),
                g.action.clone(),
                g.scope.clone().unwrap_or_else(|| "every call".into()),
            ]
        })
        .collect();
    println!(
        "{}",
        output::table(
            &["ID", "CALLER", "ACTION", "SCOPE"].map(String::from),
            &rows
        )
    );
    Ok(Code::OK)
}

async fn respond(
    client: &Client<QuarryEvent>,
    id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> Result<RespondApprovalOutput, ActionError> {
    let mut input = json!({ "approval_id": id, "decision": decision });
    if let Some(reason) = reason {
        input["reason"] = json!(reason);
    }
    let out = invoke(client, "approval.respond", input).await?;
    serde_json::from_value(out)
        .map_err(|e| ActionError::internal(format!("unexpected approval.respond output: {e}")))
}

async fn answer(
    client: &Client<QuarryEvent>,
    id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
    json: bool,
) -> anyhow::Result<Code> {
    match respond(client, id, decision, reason).await {
        Ok(out) => {
            if json {
                println!("{}", output::json(&out)?);
            } else {
                println!(
                    "{} {id} ({} by {})",
                    decision_word(out.decision),
                    out.action,
                    caller_label(&out.caller)
                );
            }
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

/// `y`/`yes`: allow once; `s`/`session`: allow for the session; `n`/`no`:
/// deny. Anything else asks again.
pub fn parse_answer(line: &str) -> Option<ApprovalDecision> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" | "allow" => Some(ApprovalDecision::AllowOnce),
        "s" | "session" | "a" | "always" => Some(ApprovalDecision::AllowSession),
        "n" | "no" | "d" | "deny" => Some(ApprovalDecision::Deny),
        _ => None,
    }
}

fn print_prompt(approval: &PendingApproval) {
    eprintln!();
    eprintln!(
        "{} wants to run {} ({})",
        caller_label(&approval.caller),
        approval.action,
        approval.approval_id
    );
    eprintln!("  {}", approval.summary);
    if let Some(context) = &approval.context {
        eprintln!("  rule: {} ({})", context.rule, context.reason);
    }
    let session = if approval.grantable {
        ", [s]ession"
    } else {
        ""
    };
    eprint!("allow? [y]es once{session}, [n]o: ");
}

/// Lines from stdin, read on a thread.
fn stdin_lines() -> tokio::sync::mpsc::UnboundedReceiver<String> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    rx
}

/// Prompts for every pending approval, then for each new one, until Ctrl-C
/// (exit 130) or the daemon goes away (exit 3). Answers come from stdin, so
/// they can be piped.
async fn watch(client: &Client<QuarryEvent>, socket: &Path) -> anyhow::Result<Code> {
    // Subscribing to approval events is what makes this connection a
    // responder: the daemon then waits for an answer instead of denying.
    let mut events = Backend::subscribe(client)
        .await
        .map_err(|e| anyhow::anyhow!("cannot subscribe to events: {e}"))?;
    let mut queue: VecDeque<PendingApproval> = match pending(client).await {
        Ok(list) => list.into(),
        Err(e) => return Ok(fail(&e)),
    };
    eprintln!(
        "watching for approvals on {} ({} pending); Ctrl-C to stop",
        socket.display(),
        queue.len()
    );
    let interactive = std::io::stdin().is_terminal();
    let mut stdin = stdin_lines();
    let mut stdin_open = true;
    let mut current: Option<PendingApproval> = None;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        if current.is_none()
            && let Some(next) = queue.pop_front()
        {
            if now_ms() < next.expires_ms {
                print_prompt(&next);
                if stdin_open {
                    current = Some(next);
                } else {
                    eprintln!();
                }
            }
            continue;
        }
        let answering = current.is_some() && stdin_open;
        tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                eprintln!();
                return Ok(Code::INTERRUPTED);
            }
            line = stdin.recv(), if answering => {
                let Some(line) = line else {
                    stdin_open = false;
                    eprintln!();
                    if interactive {
                        return Ok(Code::OK);
                    }
                    current = None;
                    continue;
                };
                let Some(pending) = current.take() else { continue };
                let Some(decision) = parse_answer(&line) else {
                    print_prompt(&pending);
                    current = Some(pending);
                    continue;
                };
                let id = pending.approval_id;
                match respond(client, &id, decision, None).await {
                    Ok(out) => eprintln!("{} {id}", decision_word(out.decision)),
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
                match kernel_event(&event) {
                    Some(Event::ApprovalRequested { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id }) => {
                        if !queue.iter().any(|p| p.approval_id == approval_id) {
                            queue.push_back(PendingApproval { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id });
                        }
                    }
                    Some(Event::ApprovalResolved { approval_id, by, .. }) => {
                        queue.retain(|p| p.approval_id != approval_id);
                        if current.as_ref().is_some_and(|p| p.approval_id == approval_id) {
                            current = None;
                            let who = by.as_ref().map_or_else(|| "nobody".into(), caller_label);
                            eprintln!();
                            eprintln!("answered elsewhere (by {who})");
                        }
                    }
                    _ => {}
                }
            }
            // Re-check expiry now and then while idle.
            () = tokio::time::sleep(Duration::from_secs(30)) => {}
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
    fn answers() {
        assert_eq!(parse_answer(" Y \n"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(
            parse_answer("session"),
            Some(ApprovalDecision::AllowSession)
        );
        assert_eq!(parse_answer("no"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_answer("maybe"), None);
        assert_eq!(remaining(0, 600_000), "10m");
        assert_eq!(remaining(10, 0), "0s");
    }
}
