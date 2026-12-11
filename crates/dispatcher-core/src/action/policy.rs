//! Approval policies: step 3 of the invoke pipeline.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::context::Caller;
use super::{ActionSpec, SideEffect};

/// What the policy decided for one invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Refuse, with a reason shown to the caller (`denied` error).
    Deny(String),
    /// A human must confirm first; the string is the prompt. With an
    /// [`ApprovalBroker`](super::ApprovalBroker) service installed the
    /// registry waits for an answer; without one it fails with
    /// `approval_required`.
    Ask(String),
    /// Like [`Ask`](Self::Ask), with control over what `allow_session`
    /// remembers. `scope: Some(key)`: a grant for (caller, action, `key`)
    /// only, e.g. one host of `browser.navigate`. `scope: None`: nothing is
    /// remembered and `allow_session` counts as `allow_once`, so every call
    /// asks (`browser.eval`).
    AskScoped {
        prompt: String,
        scope: Option<String>,
    },
}

impl Decision {
    /// The prompt of an `Ask` or `AskScoped`.
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Ask(prompt) | Self::AskScoped { prompt, .. } => Some(prompt),
            Self::Allow | Self::Deny(_) => None,
        }
    }

    /// Whether a human must confirm (`Ask` or `AskScoped`).
    pub fn is_ask(&self) -> bool {
        self.prompt().is_some()
    }
}

/// Decides whether `caller` may run the action described by `spec` with
/// `input`. Runs after input validation, so `input` matches the schema.
pub trait ApprovalPolicy: Send + Sync {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision;
}

/// The M1 policy: the user's own clients (`Ui`, `Cli`) may run anything;
/// agents and MCP clients are denied until the approval flow exists (M2).
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultPolicy;

impl ApprovalPolicy for DefaultPolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        match caller {
            Caller::Ui { .. } | Caller::Cli { .. } => Decision::Allow,
            Caller::Agent { .. } => Decision::Deny(format!(
                "agents cannot run {} yet: agent approval arrives in a later milestone",
                spec.id
            )),
            Caller::Mcp { client } => Decision::Deny(format!(
                "MCP client {client:?} cannot run {} yet: MCP approval arrives in a later milestone",
                spec.id
            )),
        }
    }
}

/// Allows everything. For tests and trusted headless setups only.
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl ApprovalPolicy for AllowAll {
    fn check(&self, _caller: &Caller, _spec: &ActionSpec, _input: &Value) -> Decision {
        Decision::Allow
    }
}

/// The M2 policy (ARCHITECTURE.md §8b, "Approvals"):
///
/// - `Ui` and `Cli` callers may run anything;
/// - `Agent` and `Mcp` callers may never run `approval.*` actions, whatever
///   the rules say, so no agent can approve itself, nor `secret.*` actions,
///   so no agent can plant or replace a stored credential;
/// - otherwise the first matching [`PolicyRule`] decides;
/// - otherwise `read` actions are allowed, and `write` and `external` ones
///   are [`Ask`](Decision::Ask)ed.
///
/// Rules come from the user's policy file ([`from_toml`](Self::from_toml)).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InteractivePolicy {
    rules: Vec<PolicyRule>,
}

/// A user rule: which callers, which actions, what decision.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    /// `agent`, `agent:<session>`, `mcp`, `mcp:<client>` or `*` (any agent or
    /// MCP client).
    pub caller: String,
    /// An action id, or a prefix ending in `*` such as `request.*` (`*`
    /// alone matches every action).
    pub action: String,
    pub decision: RuleDecision,
}

/// What a [`PolicyRule`] decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

/// Errors from loading a policy file.
#[derive(Debug, thiserror::Error)]
pub enum PolicyFileError {
    #[error("cannot read the policy file {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid policy file: {0}")]
    Parse(#[from] toml::de::Error),
    #[error(
        "rule {index}: invalid caller {caller:?}: expected agent, agent:<session>, mcp, mcp:<client> or *"
    )]
    InvalidCaller { index: usize, caller: String },
    #[error("rule {index}: the action pattern is empty")]
    EmptyAction { index: usize },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(default, rename = "rule")]
    rules: Vec<PolicyRule>,
}

impl InteractivePolicy {
    /// The default rules only.
    pub fn new() -> Self {
        Self::default()
    }

    /// A policy with `rules`, checked in order. Fails on an invalid caller
    /// pattern or an empty action pattern.
    pub fn with_rules(rules: Vec<PolicyRule>) -> Result<Self, PolicyFileError> {
        for (index, rule) in rules.iter().enumerate() {
            if !valid_caller_pattern(&rule.caller) {
                return Err(PolicyFileError::InvalidCaller {
                    index,
                    caller: rule.caller.clone(),
                });
            }
            if rule.action.is_empty() {
                return Err(PolicyFileError::EmptyAction { index });
            }
        }
        Ok(Self { rules })
    }

    /// Parses a policy file: a list of `[[rule]]` tables with `caller`,
    /// `action` and `decision` (`allow`, `ask` or `deny`).
    pub fn from_toml(text: &str) -> Result<Self, PolicyFileError> {
        let file: PolicyFile = toml::from_str(text)?;
        Self::with_rules(file.rules)
    }

    /// Loads `path`; a missing file means the default rules.
    pub fn load(path: &Path) -> Result<Self, PolicyFileError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::from_toml(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(PolicyFileError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }

    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }
}

impl ApprovalPolicy for InteractivePolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, _input: &Value) -> Decision {
        let who = match caller {
            Caller::Ui { .. } | Caller::Cli { .. } => return Decision::Allow,
            Caller::Agent { session } => format!("Agent session {session:?}"),
            Caller::Mcp { client } => format!("MCP client {client:?}"),
        };
        let id = spec.id.as_str();
        if id.starts_with("approval.") {
            return Decision::Deny(format!(
                "{who} cannot run {id}: only you can answer approvals, in the Dispatcher app or with `dispatch approvals`"
            ));
        }
        if id.starts_with("secret.") {
            return Decision::Deny(format!(
                "{who} cannot run {id}: only you can change stored secrets, in the Dispatcher app or with `dispatch agent login`"
            ));
        }
        let prompt = || {
            let effect = match spec.side_effect {
                SideEffect::Read => "read",
                SideEffect::Write => "write",
                SideEffect::External => "external",
            };
            format!("{who} wants to run {id} ({}, {effect})", spec.title)
        };
        let rule = self
            .rules
            .iter()
            .find(|r| caller_matches(&r.caller, caller) && glob_matches(&r.action, id));
        match rule.map(|r| r.decision) {
            Some(RuleDecision::Allow) => Decision::Allow,
            Some(RuleDecision::Ask) => Decision::Ask(prompt()),
            Some(RuleDecision::Deny) => Decision::Deny(format!(
                "{who} cannot run {id}: denied by a rule in your policy file"
            )),
            None => match spec.side_effect {
                SideEffect::Read => Decision::Allow,
                SideEffect::Write | SideEffect::External => Decision::Ask(prompt()),
            },
        }
    }
}

fn valid_caller_pattern(pattern: &str) -> bool {
    match pattern.split_once(':') {
        None => matches!(pattern, "*" | "agent" | "mcp"),
        Some((kind, name)) => matches!(kind, "agent" | "mcp") && !name.is_empty(),
    }
}

/// Whether caller pattern `pattern` matches `caller` (only agents and MCP
/// clients are matched; see [`PolicyRule::caller`]).
fn caller_matches(pattern: &str, caller: &Caller) -> bool {
    let (kind, name) = match caller {
        Caller::Agent { session } => ("agent", session),
        Caller::Mcp { client } => ("mcp", client),
        Caller::Ui { .. } | Caller::Cli { .. } => return false,
    };
    match pattern.split_once(':') {
        None => pattern == "*" || pattern == kind,
        Some((k, n)) => k == kind && n == name,
    }
}

/// `*` matches everything, `prefix*` matches ids starting with `prefix`,
/// anything else must be equal.
pub fn glob_matches(pattern: &str, id: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => id.starts_with(prefix),
        None => pattern == id,
    }
}
