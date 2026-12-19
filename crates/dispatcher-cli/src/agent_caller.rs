//! Agent-driven CLI calls (ARCHITECTURE.md §8b, "Agent-driven CLI calls"):
//! when a coding agent runs `dispatch` through its shell tool, the CLI
//! runs as [`Caller::AgentCli`] instead of the user, so the same approval
//! rules apply as over MCP.
//!
//! Detection reads environment variables the harnesses set in the shells
//! they spawn (checked December 2026):
//!
//! - `DISPATCHER_CALLER=agent` or `agent:<name>`: set it yourself for a
//!   harness we don't recognize (`DISPATCHER_CALLER=agent:grok grok`).
//! - Claude Code: `CLAUDECODE=1` (also `CLAUDE_CODE_ENTRYPOINT`, not used).
//! - Codex CLI: `CODEX_SANDBOX` (seatbelt/landlock sandbox),
//!   `CODEX_SANDBOX_NETWORK_DISABLED`, `CODEX_THREAD_ID`.
//! - Cursor: `CURSOR_AGENT=1` (agent terminals and `cursor-agent`), or
//!   `CURSOR_EXTENSION_HOST_ROLE=agent-exec`.
//! - Gemini CLI: `GEMINI_CLI=1`.
//! - Grok Build documents no variable of its own; it is recognized through
//!   the generic ones below or `DISPATCHER_CALLER`.
//! - Generic: `AI_AGENT=<name>` (any value; Claude Code sets
//!   `claude-code_<version>_agent`), `AGENT=<name>` for known names only
//!   (`amp`, `goose`, ...: `AGENT` is too common a word to trust otherwise).
//!
//! This is best effort: an agent can unset these variables. There is no
//! `--as-user` switch, so nothing in `--help` invites one to; the real
//! boundary is the harness's own permission system plus Dispatcher keeping
//! secrets out of everything it returns.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use dispatcher_core::action::{
    ActionError, ActionSpec, ApprovalOutcome, Caller, ErrorCode, Invocation, Job, JobId, JobState,
    NO_RESPONDER_MESSAGE,
};
use dispatcher_core::events::Event;
use dispatcher_core::policy::harness_name;
use dispatcher_protocol::{Backend, EventStream};
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::Value;

use crate::exit::{Code, Exit};

/// Set to `agent` or `agent:<name>` to mark `dispatch` as run by a coding
/// agent. Other values are ignored (there is no way to claim "user").
pub const CALLER_ENV: &str = "DISPATCHER_CALLER";

/// Every variable [`detect`] reads, for tests that must run as the user
/// whatever harness runs them.
pub const DETECTION_VARS: &[&str] = &[
    CALLER_ENV,
    "CLAUDECODE",
    "CODEX_SANDBOX",
    "CODEX_SANDBOX_NETWORK_DISABLED",
    "CODEX_THREAD_ID",
    "CURSOR_AGENT",
    "CURSOR_EXTENSION_HOST_ROLE",
    "GEMINI_CLI",
    "AI_AGENT",
    "AGENT",
];

/// `AGENT` values trusted as a harness name.
const KNOWN_AGENT_VALUES: &[&str] = &[
    "amp",
    "goose",
    "claude",
    "claude-code",
    "codex",
    "cursor",
    "cursor-cli",
    "gemini",
    "gemini-cli",
    "grok",
    "grok-build",
    "opencode",
    "cline",
    "augment",
    "github-copilot",
    "github-copilot-cli",
];

/// An agent caller found in the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detection {
    /// The harness id (`claude-code`, `codex`, ...), as in
    /// [`Caller::AgentCli`].
    pub harness: String,
    /// The variable that gave it away.
    pub variable: &'static str,
}

impl Detection {
    pub fn caller(&self) -> Caller {
        Caller::AgentCli {
            harness: self.harness.clone(),
        }
    }

    /// `Claude Code`, `Codex`, ...
    pub fn name(&self) -> String {
        harness_name(&self.harness)
    }
}

/// A harness id from free text: lowercase `[a-z0-9-]`, at most 40
/// characters; `agent` when nothing is left.
fn normalize(raw: &str) -> String {
    let mut id = String::new();
    for c in raw.trim().chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            id.push(c);
        } else if !id.is_empty() && !id.ends_with('-') {
            id.push('-');
        }
        if id.len() >= 40 {
            break;
        }
    }
    let id = id.trim_end_matches('-');
    match id {
        "" => "agent".to_owned(),
        "claude" | "claudecode" => "claude-code".to_owned(),
        "cursor-cli" | "cursor-agent" => "cursor".to_owned(),
        "gemini" => "gemini-cli".to_owned(),
        "grok-build" => "grok".to_owned(),
        "github-copilot" | "github-copilot-cli" | "copilot-cli" => "copilot".to_owned(),
        other => other.to_owned(),
    }
}

/// The agent caller `get` (an environment lookup) describes, if any.
pub fn detect(get: impl Fn(&str) -> Option<String>) -> Option<Detection> {
    let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let found = |harness: &str, variable: &'static str| {
        Some(Detection {
            harness: harness.to_owned(),
            variable,
        })
    };
    if let Some(value) = set(CALLER_ENV) {
        let value = value.trim();
        if value == "agent" {
            return found("agent", CALLER_ENV);
        }
        if let Some(name) = value.strip_prefix("agent:") {
            return found(&normalize(name), CALLER_ENV);
        }
    }
    if set("CLAUDECODE").is_some() {
        return found("claude-code", "CLAUDECODE");
    }
    for var in [
        "CODEX_SANDBOX",
        "CODEX_SANDBOX_NETWORK_DISABLED",
        "CODEX_THREAD_ID",
    ] {
        if set(var).is_some() {
            return found("codex", var);
        }
    }
    if set("CURSOR_AGENT").is_some() {
        return found("cursor", "CURSOR_AGENT");
    }
    if set("CURSOR_EXTENSION_HOST_ROLE").is_some_and(|v| v.trim() == "agent-exec") {
        return found("cursor", "CURSOR_EXTENSION_HOST_ROLE");
    }
    if set("GEMINI_CLI").is_some() {
        return found("gemini-cli", "GEMINI_CLI");
    }
    if let Some(value) = set("AI_AGENT") {
        // `claude-code_2-1-346_agent`: the name is the first segment.
        let name = value.split(['_', '/', ' ']).next().unwrap_or_default();
        return found(&normalize(name), "AI_AGENT");
    }
    if let Some(value) = set("AGENT") {
        let lower = value.trim().to_ascii_lowercase();
        if KNOWN_AGENT_VALUES.contains(&lower.as_str()) {
            return found(&normalize(&lower), "AGENT");
        }
    }
    None
}

/// [`detect`] on this process's environment, once.
pub fn detected() -> Option<&'static Detection> {
    static DETECTED: OnceLock<Option<Detection>> = OnceLock::new();
    DETECTED
        .get_or_init(|| detect(|name| std::env::var(name).ok()))
        .as_ref()
}

/// Refuses a command only the user may run (`dispatch secret set`,
/// `dispatch approvals allow`, ...) when an agent runs it, telling the
/// agent to ask the user. `command` is what the user should run.
pub fn refuse_for_agent(detection: &Detection, command: &str) -> Exit {
    Exit::new(
        Code::FAILED,
        format!(
            "`{command}` is for the user only, and this looks like {} running dispatch (${} is \
             set). Ask the user to run `{command}` in their own terminal; never ask them to \
             paste a secret value into this conversation.",
            detection.name(),
            detection.variable
        ),
    )
}

/// Set when an agent's call needed an approval nobody could give (no
/// daemon, or no Dispatcher window and no `dispatch approvals watch`), so
/// the command exits with [`Code::NOT_RUNNING`] (3).
static UNANSWERABLE: AtomicBool = AtomicBool::new(false);

/// Whether an approval this process needed couldn't be answered.
pub fn approval_was_unanswerable() -> bool {
    UNANSWERABLE.load(Ordering::SeqCst)
}

/// Whether `error` is the policy failing fast because nobody can answer:
/// an embedded host (no responder at all) or a daemon with no window and
/// no `dispatch approvals watch` connected.
pub fn is_unanswerable(error: &ActionError) -> bool {
    if error.code != ErrorCode::Denied {
        return false;
    }
    let details = error.details.as_ref();
    details
        .and_then(|d| d.get("no_responder"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || error.message == NO_RESPONDER_MESSAGE
}

/// The message an agent gets for [`is_unanswerable`] errors.
fn unanswerable(error: ActionError, embedded: bool) -> ActionError {
    UNANSWERABLE.store(true, Ordering::SeqCst);
    let prompt = error
        .details
        .as_ref()
        .and_then(|d| d.get("prompt"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let what = prompt.unwrap_or_else(|| "this call needs the user's approval".to_owned());
    let how = if embedded {
        "but no Dispatcher daemon is running to ask them (this call ran in-process). Ask the \
         user to open the Dispatcher app, or to run `dispatch daemon start` and `dispatch \
         approvals watch` in a terminal of their own, then retry"
    } else {
        "but nobody answered: no Dispatcher window or `dispatch approvals watch` is connected. \
         Ask the user to open the Dispatcher app or run `dispatch approvals watch` in a \
         terminal of their own, then retry"
    };
    let mut out = ActionError::denied(format!("{what}\nThe user must approve it, {how}."));
    out.details = error.details;
    out
}

/// A job whose approval nobody could answer gets the actionable message.
fn map_job(mut job: Job, embedded: bool) -> Job {
    if let JobState::Failed(error) = &job.state
        && is_unanswerable(error)
    {
        job.state = JobState::Failed(unanswerable(error.clone(), embedded));
    }
    job
}

/// The backend an agent-driven CLI call uses: prints one line on stderr
/// when a call waits for the user's approval, and turns "nobody can
/// answer" denials into an actionable message (and exit code 3).
pub struct AgentCliBackend {
    inner: std::sync::Arc<dyn Backend>,
    caller: Caller,
    embedded: bool,
}

impl std::fmt::Debug for AgentCliBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentCliBackend")
            .field("caller", &self.caller)
            .field("embedded", &self.embedded)
            .finish_non_exhaustive()
    }
}

impl AgentCliBackend {
    pub fn new(inner: std::sync::Arc<dyn Backend>, caller: Caller, embedded: bool) -> Self {
        Self {
            inner,
            caller,
            embedded,
        }
    }

    fn wrap<T: Send + 'static>(
        &self,
        action: String,
        call: BoxFuture<'static, Result<T, ActionError>>,
    ) -> BoxFuture<'static, Result<T, ActionError>> {
        let embedded = self.embedded;
        // An embedded host never waits (it denies at once), so only a
        // daemon's events are worth watching.
        let watch = (!embedded).then(|| (self.inner.subscribe(), self.caller.clone()));
        Box::pin(async move {
            let notice = match watch {
                Some((subscribe, caller)) => match subscribe.await {
                    Ok(stream) => Some(tokio::spawn(print_waits(stream, caller, action))),
                    Err(_) => None,
                },
                None => None,
            };
            let result = call.await;
            if let Some(task) = notice {
                task.abort();
            }
            result.map_err(|e| {
                if is_unanswerable(&e) {
                    unanswerable(e, embedded)
                } else {
                    e
                }
            })
        })
    }
}

/// Prints `waiting for the user's approval ...` once per approval this
/// caller raises for `action`.
async fn print_waits(mut stream: EventStream, caller: Caller, action: String) {
    let mut seen = std::collections::HashSet::new();
    while let Some(event) = stream.next().await {
        let Ok(event) = event else { continue };
        match event {
            Event::ApprovalRequested {
                approval_id,
                caller: who,
                action: what,
                context,
                ..
            } if who == caller && what == action && seen.insert(approval_id.clone()) => {
                let rule = context
                    .map(|c| format!(" (asked by {}: {})", c.rule, c.reason))
                    .unwrap_or_default();
                eprintln!(
                    "waiting for the user's approval in Dispatcher or `dispatch approvals \
                     watch`{rule}"
                );
            }
            Event::ApprovalResolved {
                caller: who,
                decision,
                ..
            } if who == caller && decision == ApprovalOutcome::AllowSession => {
                eprintln!("approved for this session");
            }
            _ => {}
        }
    }
}

impl windlass_protocol::Backend for AgentCliBackend {
    type Event = dispatcher_core::events::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, mut invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        // In-process the invocation's caller is what the policy sees; make
        // sure it is ours whatever the command built.
        invocation.caller = self.caller.clone();
        let action = invocation.action.clone();
        let call = self.inner.invoke(invocation);
        self.wrap(action, call)
    }

    /// Like [`invoke`](Backend::invoke): the waiting line is printed for as
    /// long as this process follows the job, and [`job`](Backend::job)
    /// rewrites an unanswerable approval in its result.
    fn spawn_job(
        &self,
        mut invocation: Invocation,
    ) -> BoxFuture<'static, Result<JobId, ActionError>> {
        invocation.caller = self.caller.clone();
        let action = invocation.action.clone();
        let watch = (!self.embedded).then(|| (self.inner.subscribe(), self.caller.clone()));
        let spawn = self.inner.spawn_job(invocation);
        Box::pin(async move {
            if let Some((subscribe, caller)) = watch
                && let Ok(stream) = subscribe.await
            {
                // Detached: it ends with the process.
                drop(tokio::spawn(print_waits(stream, caller, action)));
            }
            spawn.await
        })
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        let embedded = self.embedded;
        let jobs = self.inner.jobs();
        Box::pin(async move {
            Ok(jobs
                .await?
                .into_iter()
                .map(|j| map_job(j, embedded))
                .collect())
        })
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        let embedded = self.embedded;
        let job = self.inner.job(id);
        Box::pin(async move { Ok(job.await?.map(|j| map_job(j, embedded))) })
    }

    /// Only jobs this harness started: an agent must not stop the user's
    /// (or another client's) work.
    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        let job = self.inner.job(id.clone());
        let cancel = self.inner.cancel_job(id.clone());
        let caller = self.caller.clone();
        Box::pin(async move {
            match job.await? {
                Some(job) if job.caller == caller => cancel.await,
                Some(_) => Err(ActionError::denied(format!(
                    "job {id} wasn't started by {}; only the user can cancel it (ask them \
                     to run `dispatch jobs cancel {id}`)",
                    dispatcher_core::policy::caller_label(&caller)
                ))),
                None => Ok(false),
            }
        })
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        self.inner.subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.inner.open_workspaces()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(vars: &[(&str, &str)]) -> Option<Detection> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        detect(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
    }

    fn harness(vars: &[(&str, &str)]) -> Option<String> {
        with(vars).map(|d| d.harness)
    }

    #[test]
    fn detects_harnesses() {
        assert_eq!(harness(&[]), None);
        assert_eq!(
            harness(&[("CLAUDECODE", "1")]).as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            harness(&[("CODEX_SANDBOX", "seatbelt")]).as_deref(),
            Some("codex")
        );
        assert_eq!(
            harness(&[("CODEX_THREAD_ID", "t")]).as_deref(),
            Some("codex")
        );
        assert_eq!(harness(&[("CURSOR_AGENT", "1")]).as_deref(), Some("cursor"));
        assert_eq!(
            harness(&[("CURSOR_EXTENSION_HOST_ROLE", "agent-exec")]).as_deref(),
            Some("cursor")
        );
        assert_eq!(harness(&[("CURSOR_EXTENSION_HOST_ROLE", "ui")]), None);
        assert_eq!(
            harness(&[("GEMINI_CLI", "1")]).as_deref(),
            Some("gemini-cli")
        );
        assert_eq!(
            harness(&[("AI_AGENT", "claude-code_2-1-346_agent")]).as_deref(),
            Some("claude-code")
        );
        assert_eq!(
            harness(&[("AI_AGENT", "Grok Build")]).as_deref(),
            Some("grok")
        );
        assert_eq!(harness(&[("AGENT", "amp")]).as_deref(), Some("amp"));
        // Too generic a word to trust any value.
        assert_eq!(harness(&[("AGENT", "smith")]), None);
        assert_eq!(harness(&[("CLAUDECODE", "")]), None);
    }

    #[test]
    fn dispatcher_caller_names_the_agent_but_never_the_user() {
        assert_eq!(harness(&[(CALLER_ENV, "agent")]).as_deref(), Some("agent"));
        assert_eq!(
            harness(&[(CALLER_ENV, "agent:grok")]).as_deref(),
            Some("grok")
        );
        assert_eq!(
            harness(&[(CALLER_ENV, "agent:My Bot!")]).as_deref(),
            Some("my-bot")
        );
        // `user` claims nothing: the harness's own variable still counts.
        assert_eq!(
            harness(&[(CALLER_ENV, "user"), ("CLAUDECODE", "1")]).as_deref(),
            Some("claude-code")
        );
        let d = with(&[(CALLER_ENV, "agent:codex")]).unwrap();
        assert_eq!(d.variable, CALLER_ENV);
        assert_eq!(d.name(), "Codex");
        assert_eq!(
            d.caller(),
            Caller::AgentCli {
                harness: "codex".into()
            }
        );
    }

    #[test]
    fn unanswerable_errors() {
        let embedded = ActionError::denied(NO_RESPONDER_MESSAGE);
        assert!(is_unanswerable(&embedded));
        let daemon = ActionError::denied("x")
            .with_details(serde_json::json!({ "no_responder": true, "prompt": "p" }));
        assert!(is_unanswerable(&daemon));
        assert!(!is_unanswerable(&ActionError::denied("the user denied it")));
        let out = unanswerable(daemon, false);
        assert!(out.message.starts_with("p\nThe user must approve it"));
        assert!(out.message.contains("dispatch approvals watch"));
        assert!(approval_was_unanswerable());
    }
}
