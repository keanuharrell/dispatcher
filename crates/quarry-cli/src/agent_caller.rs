//! Is a coding agent running `quarry`? The same detection as `dispatch`
//! (dispatcher-cli's `agent_caller`), copied: it lives in the CLI crate,
//! not the kernel, and reads `DISPATCHER_CALLER`. Quarry reads
//! `QUARRY_CALLER=agent[:name]` instead, plus the harnesses' own variables.

use dispatcher_core::action::Caller;
use dispatcher_core::policy::harness_name;

/// Set to `agent` or `agent:<name>` to mark `quarry` as run by an agent.
pub const CALLER_ENV: &str = "QUARRY_CALLER";

/// Every variable [`detect`] reads, for tests that must run as the user.
#[cfg_attr(not(test), allow(dead_code))]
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
    pub harness: String,
    pub variable: &'static str,
}

impl Detection {
    pub fn caller(&self) -> Caller {
        Caller::AgentCli {
            harness: self.harness.clone(),
        }
    }

    pub fn name(&self) -> String {
        harness_name(&self.harness)
    }
}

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
    match id.trim_end_matches('-') {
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

/// [`detect`] on this process's environment.
pub fn detected() -> Option<Detection> {
    detect(|name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_harnesses() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(detect(env(&[])), None);
        assert_eq!(
            detect(env(&[("CLAUDECODE", "1")])).unwrap().harness,
            "claude-code"
        );
        assert_eq!(
            detect(env(&[(CALLER_ENV, "agent:Grok Build")]))
                .unwrap()
                .harness,
            "grok"
        );
        assert_eq!(detect(env(&[("AGENT", "something")])), None);
        assert!(DETECTION_VARS.contains(&CALLER_ENV));
    }
}
