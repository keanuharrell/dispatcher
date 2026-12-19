//! Approval policies: step 3 of the invoke pipeline.

use serde_json::Value;

use super::ActionSpec;
use super::approval::{ApprovalContext, GrantScope};
use super::context::{Caller, Services};
use super::target::TargetCheck;
use crate::text::caller_label;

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
    /// only, e.g. one target of the action. `scope: None`: nothing is
    /// remembered and `allow_session` counts as `allow_once`, so every call
    /// asks.
    AskScoped {
        prompt: String,
        scope: Option<String>,
    },
    /// Ask, with what `allow_session` covers and what the prompt is about.
    AskWith(Box<Ask>),
}

/// A [`Decision::AskWith`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    /// One line for the user.
    pub prompt: String,
    /// What an `allow_session` answer remembers.
    pub scope: GrantScope,
    /// The rule that asked and the resolved target, shown with the prompt.
    pub context: Option<ApprovalContext>,
}

impl Decision {
    /// The prompt of an `Ask`, `AskScoped` or `AskWith`.
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Ask(prompt) | Self::AskScoped { prompt, .. } => Some(prompt),
            Self::AskWith(ask) => Some(&ask.prompt),
            Self::Allow | Self::Deny(_) => None,
        }
    }

    /// Whether a human must confirm.
    pub fn is_ask(&self) -> bool {
        self.prompt().is_some()
    }
}

/// Decides whether `caller` may run the action described by `spec` with
/// `input`. Runs after input validation, so `input` matches the schema.
/// The product's policy is also its target resolver
/// ([`check_with_target`](Self::check_with_target)).
pub trait ApprovalPolicy: Send + Sync {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision;

    /// [`check`](Self::check), plus the target it decided on. The registry
    /// hands that to the handler
    /// ([`ActionContext::policy_check`](super::ActionContext::policy_check)),
    /// which refuses to act on something else (a file edited during the
    /// approval). Wrapping policies must forward it.
    fn check_with_target(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Decision, TargetCheck) {
        (self.check(caller, spec, input), TargetCheck::NotApplicable)
    }

    /// Services this policy shares with actions (its rule set, say).
    /// [`RegistryBuilder::policy`](super::RegistryBuilder::policy) installs
    /// each one that isn't installed yet.
    fn shared_services(&self) -> Services {
        Services::new()
    }
}

/// The starting policy: the user's own clients (`Ui`, `Cli`) may run
/// anything; agents and MCP clients are denied.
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
            Caller::AgentCli { .. } => Decision::Deny(format!(
                "{} cannot run {} under this policy",
                caller_label(caller),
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

/// `*` matches everything, `prefix*` matches ids starting with `prefix`,
/// anything else must be equal.
pub fn glob_matches(pattern: &str, id: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => id.starts_with(prefix),
        None => pattern == id,
    }
}
