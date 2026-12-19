//! `<program> approvals [list|watch|allow|deny|grants|revoke]`: answer the
//! approvals agents and MCP clients are waiting for in the daemon.
//!
//! Approvals live in the daemon, so these never run embedded and never
//! start a daemon: without one they exit 3. `watch` is a terminal approval
//! console, e.g. next to a coding agent using the product over MCP.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anstream::{eprintln, println};
use anstyle::AnsiColor;
use anyhow::Context;
use futures::StreamExt;
use serde_json::json;
use windlass_core::action::{
    ActionError, ApprovalDecision, Caller, ErrorCode, PendingApproval, SessionGrant,
};
use windlass_core::events::Event;
use windlass_protocol::{Backend, Client, InitializeResult, WireEvent, kernel_event};

use crate::console::{
    StdinLines, caller_label, dim, invoke, parse_answer, print_approval_prompt, respond,
    short_json, style,
};
use crate::harness::find_program;
use crate::spawn::{connect, local_build};
use crate::{CliApp, Code, code_for};

/// What to do, parsed by the product's CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalsCommand {
    /// List pending approvals (as JSON with `json`).
    List { json: bool },
    /// Prompt for each pending and new approval until Ctrl-C.
    Watch,
    /// Allow a pending approval; `session` also allows later calls the
    /// approval's grant covers.
    Allow { id: String, session: bool },
    /// Deny a pending approval, telling the caller `reason`.
    Deny { id: String, reason: Option<String> },
    /// List session grants.
    Grants { json: bool },
    /// Remove a session grant.
    Revoke { grant_id: String },
}

/// Runs `command` against the daemon on `socket`. Exits 3 when no daemon
/// runs ([`CliApp::approvals_not_running`] on stdout).
pub async fn run<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    command: &ApprovalsCommand,
) -> anyhow::Result<Code> {
    let Some((client, init)) = connect::<E>(app, socket).await? else {
        println!("{}", app.approvals_not_running);
        return Ok(Code::NOT_RUNNING);
    };
    warn_if_other_build(app, &init);
    let backend: &dyn Backend<Event = E> = &client;
    match command {
        ApprovalsCommand::List { json } => list(app, backend, *json).await,
        ApprovalsCommand::Watch => watch(app, &client).await,
        ApprovalsCommand::Allow { id, session } => {
            let decision = if *session {
                ApprovalDecision::AllowSession
            } else {
                ApprovalDecision::AllowOnce
            };
            answer(app, backend, id, decision, None).await
        }
        ApprovalsCommand::Deny { id, reason } => {
            answer(app, backend, id, ApprovalDecision::Deny, reason.as_deref()).await
        }
        ApprovalsCommand::Grants { json } => grants(app, backend, *json).await,
        ApprovalsCommand::Revoke { grant_id } => {
            match invoke(
                app,
                backend,
                "approval.revoke",
                json!({ "grant_id": grant_id }),
            )
            .await
            {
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
    /// From this process's environment.
    pub fn from_process() -> Self {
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

/// `watch --rex`: a Rex split running `<exe> <global_args> approvals
/// watch`, or, when that isn't possible, the watcher right here.
pub async fn watch_in_rex<E: WireEvent>(
    app: &CliApp,
    socket: &Path,
    rex: &RexEnv,
    exe: impl FnOnce() -> anyhow::Result<String>,
    global_args: &[String],
) -> anyhow::Result<Code> {
    let Some((client, init)) = connect::<E>(app, socket).await? else {
        println!("{}", app.approvals_not_running);
        return Ok(Code::NOT_RUNNING);
    };
    warn_if_other_build(app, &init);
    let exe = exe()?;
    match rex_split_args(rex, &exe, global_args) {
        Ok((program, args)) => {
            // `rex split` returns once the pane exists.
            let out = std::process::Command::new(&program)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .output();
            match out {
                Ok(out) if out.status.success() => {
                    eprintln!(
                        "opened `{} approvals watch` in a Rex split to the right",
                        app.program
                    );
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
    watch(app, &client).await
}

/// Approvals live in this daemon: never restart it, but say when it is
/// another build.
pub fn warn_if_other_build(app: &CliApp, init: &InitializeResult) {
    let local = local_build(app);
    let fresh = windlass_protocol::build_info::freshness(&local, &init.server);
    if fresh != windlass_protocol::Freshness::Current {
        eprintln!(
            "warning: the daemon (pid {}) is another build ({}) than this {program} ({}); \
             `{program} daemon status` shows more",
            init.server.pid,
            init.server.label(),
            local.label(),
            program = app.program,
        );
    }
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

fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

fn to_json(value: &impl serde::Serialize, pretty: bool) -> anyhow::Result<String> {
    Ok(if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    })
}

async fn pending<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
) -> Result<Vec<PendingApproval>, ActionError> {
    let out = invoke(app, backend, "approval.list", json!({})).await?;
    serde_json::from_value(out["approvals"].clone())
        .map_err(|e| ActionError::internal(format!("unexpected approval.list output: {e}")))
}

async fn list<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
    json: bool,
) -> anyhow::Result<Code> {
    let approvals = match pending(app, backend).await {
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

async fn grants<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
    json: bool,
) -> anyhow::Result<Code> {
    let out = match invoke(app, backend, "approval.grants", json!({})).await {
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

async fn answer<E: WireEvent>(
    app: &CliApp,
    backend: &dyn Backend<Event = E>,
    id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> anyhow::Result<Code> {
    match respond(app, backend, id, decision, reason).await {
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

/// `allowed`, `allowed for the session` or `denied`.
pub fn decision_word(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::AllowOnce => "allowed",
        ApprovalDecision::AllowSession => "allowed for the session",
        ApprovalDecision::Deny => "denied",
    }
}

/// Prompts for every pending approval, then for each new one, until Ctrl-C
/// (exit 130) or the daemon goes away (exit 3). Lines come from stdin, so
/// answers can also be piped; at end of input it keeps printing requests.
pub async fn watch<E: WireEvent>(app: &CliApp, client: &Client<E>) -> anyhow::Result<Code> {
    let backend: &dyn Backend<Event = E> = client;
    let mut events = backend
        .subscribe()
        .await
        .map_err(|e| anyhow::anyhow!("cannot subscribe to events: {e}"))?;
    let mut queue: VecDeque<PendingApproval> = match pending(app, backend).await {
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
                match respond(app, backend, &id, decision, None).await {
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
                match kernel_event(&event) {
                    Some(Event::ApprovalRequested { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id }) => {
                        if !queue.iter().any(|p| p.approval_id == approval_id) {
                            queue.push_back(PendingApproval { approval_id, caller, action, summary, input, created_ms, expires_ms, grantable, grant_scope, context, invocation_id });
                        }
                    }
                    Some(Event::ApprovalResolved { approval_id, decision, by, .. }) => {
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
            rex_split_args(&rex, "/x/notes", &["--socket".into(), "/s".into()]).unwrap();
        assert_eq!(program, PathBuf::from("/bin/rex"));
        assert_eq!(
            args.join(" "),
            "split -s session:1 -b block:2 --split=right --label approvals --focus=false \
             --shell=none -- /x/notes --socket /s approvals watch"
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
