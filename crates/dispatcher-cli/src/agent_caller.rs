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

use dispatcher_core::action::{
    ActionError, ActionSpec, ApprovalOutcome, Caller, Dispatcher, Invocation, Job, JobId, JobState,
};
use dispatcher_core::events::Event;
use dispatcher_protocol::{Backend, EventStream};
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::Value;
use windlass_cli::agent::{AgentDetector, mark_unanswerable};
pub use windlass_cli::agent::{Detection, approval_was_unanswerable};

use crate::exit::Exit;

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

/// Dispatcher's detector: the harnesses' variables plus [`CALLER_ENV`]
/// (the kernel's [`AgentDetector`]).
fn detector() -> AgentDetector {
    AgentDetector::new(CALLER_ENV)
}

/// The agent caller `get` (an environment lookup) describes, if any.
pub fn detect(get: impl Fn(&str) -> Option<String>) -> Option<Detection> {
    detector().detect(get)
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
    windlass_cli::refuse_for_agent(detection, "dispatch", command)
}

/// Whether `error` is the policy failing fast because nobody can answer:
/// an embedded host (no responder at all) or a daemon with no window and
/// no `dispatch approvals watch` connected.
pub fn is_unanswerable(error: &ActionError) -> bool {
    windlass_cli::agent::is_unanswerable::<Dispatcher>(error)
}

/// The message an agent gets for [`is_unanswerable`] errors.
fn unanswerable(error: ActionError, embedded: bool) -> ActionError {
    mark_unanswerable();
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
    use dispatcher_core::action::NO_RESPONDER_MESSAGE;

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

    /// Dispatcher's names are the kernel's for its identity.
    #[test]
    fn names_match_the_kernel() {
        assert_eq!(dispatcher_protocol::DISPATCHER.caller_env(), CALLER_ENV);
        assert_eq!(detector().detection_vars(), DETECTION_VARS);
    }
}
