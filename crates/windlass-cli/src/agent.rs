//! Agent-driven CLI calls: when a coding agent runs the product's CLI
//! through its shell tool, the CLI runs as [`Caller::AgentCli`] instead of
//! the user, so the same approval rules apply as over MCP.
//!
//! Detection reads environment variables the harnesses set in the shells
//! they spawn (checked December 2026):
//!
//! - `<PREFIX>_CALLER=agent` or `agent:<name>` ([`AppIdentity::caller_env`]):
//!   set it yourself for a harness we don't recognize.
//! - Claude Code: `CLAUDECODE=1` (also `CLAUDE_CODE_ENTRYPOINT`, not used).
//! - Codex CLI: `CODEX_SANDBOX` (seatbelt/landlock sandbox),
//!   `CODEX_SANDBOX_NETWORK_DISABLED`, `CODEX_THREAD_ID`.
//! - Cursor: `CURSOR_AGENT=1` (agent terminals and `cursor-agent`), or
//!   `CURSOR_EXTENSION_HOST_ROLE=agent-exec`.
//! - Gemini CLI: `GEMINI_CLI=1`.
//! - Grok Build documents no variable of its own; it is recognized through
//!   the generic ones below or `<PREFIX>_CALLER`.
//! - Generic: `AI_AGENT=<name>` (any value; Claude Code sets
//!   `claude-code_<version>_agent`), `AGENT=<name>` for known names only
//!   (`amp`, `goose`, ...: `AGENT` is too common a word to trust otherwise).
//!
//! This is best effort: an agent can unset these variables. The real
//! boundary is the harness's own permission system plus the product keeping
//! secrets out of everything it returns.

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;
use windlass_core::Product;
use windlass_core::action::{ActionError, Caller, ErrorCode};
use windlass_core::text::harness_name;
use windlass_protocol::AppIdentity;

/// The harnesses' own variables [`AgentDetector::detect`] reads, besides
/// the product's `<PREFIX>_CALLER`.
pub const HARNESS_VARS: &[&str] = &[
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
    pub variable: String,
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

/// Finds a coding agent in the environment, for one product: the
/// harnesses' variables ([`HARNESS_VARS`]) plus the product's own
/// `<PREFIX>_CALLER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentDetector {
    caller_env: String,
}

impl AgentDetector {
    /// A detector whose product variable is `caller_env`: set to `agent` or
    /// `agent:<name>`, it marks the CLI as run by an agent. Other values are
    /// ignored (there is no way to claim "user").
    pub fn new(caller_env: impl Into<String>) -> Self {
        Self {
            caller_env: caller_env.into(),
        }
    }

    /// The detector for `identity`: `<PREFIX>_CALLER`
    /// ([`AppIdentity::caller_env`]).
    pub fn for_identity(identity: &AppIdentity) -> Self {
        Self::new(identity.caller_env())
    }

    /// The product's variable.
    pub fn caller_env(&self) -> &str {
        &self.caller_env
    }

    /// Every variable [`detect`](Self::detect) reads, for tests that must
    /// run as the user whatever harness runs them.
    pub fn detection_vars(&self) -> Vec<&str> {
        std::iter::once(self.caller_env.as_str())
            .chain(HARNESS_VARS.iter().copied())
            .collect()
    }

    /// The agent caller `get` (an environment lookup) describes, if any.
    pub fn detect(&self, get: impl Fn(&str) -> Option<String>) -> Option<Detection> {
        let set = |name: &str| get(name).filter(|v| !v.trim().is_empty());
        let found = |harness: &str, variable: &str| {
            Some(Detection {
                harness: harness.to_owned(),
                variable: variable.to_owned(),
            })
        };
        let caller_env = self.caller_env.as_str();
        if let Some(value) = set(caller_env) {
            let value = value.trim();
            if value == "agent" {
                return found("agent", caller_env);
            }
            if let Some(name) = value.strip_prefix("agent:") {
                return found(&normalize(name), caller_env);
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

    /// [`detect`](Self::detect) on this process's environment.
    pub fn detect_process(&self) -> Option<Detection> {
        self.detect(|name| std::env::var(name).ok())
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

/// Whether `error` is the policy failing fast because nobody can answer an
/// approval: an embedded host (no responder at all, [`Product`]'s
/// `NO_RESPONDER_MESSAGE`) or a daemon with no window and no approvals
/// watcher connected (`details.no_responder`).
pub fn is_unanswerable<P: Product>(error: &ActionError) -> bool {
    if error.code != ErrorCode::Denied {
        return false;
    }
    let details = error.details.as_ref();
    details
        .and_then(|d| d.get("no_responder"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || error.message == P::NO_RESPONDER_MESSAGE
}

/// Set when an agent's call needed an approval nobody could give, so the
/// command exits with [`Code::APPROVAL_NEEDED`](crate::Code::APPROVAL_NEEDED).
static UNANSWERABLE: AtomicBool = AtomicBool::new(false);

/// Records that an approval this process needed couldn't be answered.
pub fn mark_unanswerable() {
    UNANSWERABLE.store(true, Ordering::SeqCst);
}

/// Whether an approval this process needed couldn't be answered.
pub fn approval_was_unanswerable() -> bool {
    UNANSWERABLE.load(Ordering::SeqCst)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTES: AppIdentity = AppIdentity::new("notes", "Notes", "NOTES", "0.1.0");

    fn with(vars: &[(&str, &str)]) -> Option<Detection> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        AgentDetector::for_identity(&NOTES)
            .detect(move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()))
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
        assert_eq!(harness(&[("CURSOR_AGENT", "1")]).as_deref(), Some("cursor"));
        assert_eq!(harness(&[("CURSOR_EXTENSION_HOST_ROLE", "ui")]), None);
        assert_eq!(
            harness(&[("AI_AGENT", "claude-code_2-1-346_agent")]).as_deref(),
            Some("claude-code")
        );
        assert_eq!(harness(&[("AGENT", "amp")]).as_deref(), Some("amp"));
        assert_eq!(harness(&[("AGENT", "smith")]), None);
        assert_eq!(harness(&[("CLAUDECODE", "")]), None);
    }

    #[test]
    fn the_products_variable_names_the_agent_but_never_the_user() {
        let detector = AgentDetector::for_identity(&NOTES);
        assert_eq!(detector.caller_env(), "NOTES_CALLER");
        assert_eq!(detector.detection_vars()[0], "NOTES_CALLER");
        assert_eq!(detector.detection_vars().len(), HARNESS_VARS.len() + 1);
        assert_eq!(
            harness(&[("NOTES_CALLER", "agent:My Bot!")]).as_deref(),
            Some("my-bot")
        );
        // Another product's variable means nothing here.
        assert_eq!(harness(&[("OTHER_CALLER", "agent")]), None);
        assert_eq!(
            harness(&[("NOTES_CALLER", "user"), ("CLAUDECODE", "1")]).as_deref(),
            Some("claude-code")
        );
        let d = with(&[("NOTES_CALLER", "agent:codex")]).unwrap();
        assert_eq!(d.variable, "NOTES_CALLER");
        assert_eq!(d.name(), "Codex");
        assert_eq!(
            d.caller(),
            Caller::AgentCli {
                harness: "codex".into()
            }
        );
    }

    enum Notes {}

    impl Product for Notes {
        type Event = windlass_core::events::Event;
        const NO_RESPONDER_MESSAGE: &'static str = "nobody can answer approvals here";
        const APPROVAL_HINT: &'static str = "answer approvals in Notes";
        const NO_RESPONDER_REASON: &'static str = "no Notes window is open";
        const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open Notes, then retry.";
        const SECRET_ENV_PREFIX: &'static str = "NOTES_SECRET_";
    }

    #[test]
    fn unanswerable_errors() {
        assert!(is_unanswerable::<Notes>(&ActionError::denied(
            Notes::NO_RESPONDER_MESSAGE
        )));
        let daemon =
            ActionError::denied("x").with_details(serde_json::json!({ "no_responder": true }));
        assert!(is_unanswerable::<Notes>(&daemon));
        assert!(!is_unanswerable::<Notes>(&ActionError::denied(
            "the user denied it"
        )));
        assert!(!approval_was_unanswerable());
        mark_unanswerable();
        assert!(approval_was_unanswerable());
    }
}
