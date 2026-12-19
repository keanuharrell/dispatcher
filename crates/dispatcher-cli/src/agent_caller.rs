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

use dispatcher_core::action::{ActionError, Dispatcher};
use windlass_cli::agent::AgentDetector;
pub use windlass_cli::agent::{Detection, approval_was_unanswerable};

use crate::daemon_spawn::app;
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
    app().detected()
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
#[cfg(test)]
fn unanswerable(error: ActionError, embedded: bool) -> ActionError {
    windlass_cli::agent_backend::unanswerable(app(), error, embedded)
}

/// The backend an agent-driven CLI call uses (the kernel's): prints one
/// line on stderr when a call waits for the user's approval, and turns
/// "nobody can answer" denials into an actionable message (and exit code
/// 3).
pub type AgentCliBackend = windlass_cli::agent_backend::AgentCliBackend<Dispatcher>;

#[cfg(test)]
mod tests {
    use dispatcher_core::action::{Caller, NO_RESPONDER_MESSAGE};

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
