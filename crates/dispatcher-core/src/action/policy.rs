//! Approval policies: step 3 of the invoke pipeline.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use super::ActionSpec;
use super::approval::{ApprovalContext, GrantScope};
use super::context::Caller;
use crate::policy::{
    Evaluation, PolicyService, RequestTarget, RuleDecision, RuleSource, caller_label, effect_word,
};
pub use crate::policy::{PolicyFileError, PolicyRule};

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
    /// Ask, with what `allow_session` covers and what the prompt is about
    /// ([`InteractivePolicy`] for every ask).
    AskWith(Box<AskRequest>),
}

/// A [`Decision::AskWith`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRequest {
    /// One line for the user.
    pub prompt: String,
    /// What an `allow_session` answer remembers.
    pub scope: GrantScope,
    /// The rule that asked and the resolved request, shown with the prompt.
    pub context: Option<ApprovalContext>,
}

impl Decision {
    /// The prompt of an `Ask` or `AskScoped`.
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::Ask(prompt) | Self::AskScoped { prompt, .. } => Some(prompt),
            Self::AskWith(ask) => Some(&ask.prompt),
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

    /// The rules behind this policy, if it has a [`PolicyService`], so the
    /// host can share them with the `policy.*` actions.
    fn policy_service(&self) -> Option<Arc<PolicyService>> {
        None
    }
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

/// The policy the host installs (ARCHITECTURE.md §8b, "Approvals"): the
/// rules of a [`PolicyService`] (fixed, user, built-in and workspace rules,
/// first match wins; see [`crate::policy`]).
///
/// - `Ui` and `Cli` callers may run anything;
/// - agents and MCP clients may never run `approval.*`, `secret.*`,
///   `policy.add` or `policy.remove`;
/// - otherwise the first matching rule decides. `ask` becomes an
///   [`AskRequest`] whose prompt says what is sent where and which rule
///   asked, and whose "Allow for session" covers only the request's host,
///   environment and method class.
#[derive(Debug, Clone, Default)]
pub struct InteractivePolicy {
    service: Arc<PolicyService>,
}

impl InteractivePolicy {
    /// The fixed and built-in rules only.
    pub fn new() -> Self {
        Self::default()
    }

    /// The rules of `service` (shared: changes to its file apply).
    pub fn from_service(service: Arc<PolicyService>) -> Self {
        Self { service }
    }

    /// A policy with `rules`, checked in order before the built-in ones.
    pub fn with_rules(rules: Vec<PolicyRule>) -> Result<Self, PolicyFileError> {
        Ok(Self::from_service(Arc::new(PolicyService::with_rules(
            rules,
        )?)))
    }

    /// Parses a policy file's text: `[[rule]]` tables and `[approvals]`.
    pub fn from_toml(text: &str) -> Result<Self, PolicyFileError> {
        Ok(Self::from_service(Arc::new(PolicyService::from_toml(
            text,
        )?)))
    }

    /// Loads `path`, failing if it can't be read or parsed; a missing file
    /// means the default rules. The file is re-read when it changes.
    pub fn load(path: &Path) -> Result<Self, PolicyFileError> {
        Ok(Self::from_service(Arc::new(PolicyService::load(path)?)))
    }

    /// The user's rules, in order.
    pub fn rules(&self) -> Vec<PolicyRule> {
        self.service
            .user_rules()
            .into_iter()
            .map(|r| r.rule().clone())
            .collect()
    }

    pub fn service(&self) -> &Arc<PolicyService> {
        &self.service
    }
}

impl ApprovalPolicy for InteractivePolicy {
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        let (evaluation, target) = self.service.check(caller, spec, input);
        let id = spec.id.as_str();
        let who = caller_label(caller);
        match evaluation.decision {
            RuleDecision::Allow => Decision::Allow,
            RuleDecision::Deny => Decision::Deny(match evaluation.source {
                RuleSource::Fixed => format!("{who} cannot run {id}: {}", evaluation.reason),
                _ => format!(
                    "{who} cannot run {id}: denied by rule {} ({})",
                    evaluation.rule, evaluation.reason
                ),
            }),
            RuleDecision::Ask => {
                let prompt = prompt(&who, spec, target.as_ref(), &evaluation);
                let scope = match (&target, evaluation.allow_session) {
                    (_, false) => GrantScope::Never,
                    (Some(t), true) => GrantScope::Key(t.grant_scope()),
                    (None, true) => GrantScope::Action,
                };
                Decision::AskWith(Box::new(AskRequest {
                    prompt,
                    scope,
                    context: Some(ApprovalContext {
                        rule: evaluation.rule,
                        reason: evaluation.reason,
                        request: target,
                    }),
                }))
            }
        }
    }

    fn policy_service(&self) -> Option<Arc<PolicyService>> {
        Some(Arc::clone(&self.service))
    }
}

/// One line: who wants what, where, and which rule asked. The same text is
/// shown by the app, `dispatch approvals` and in errors MCP clients see.
fn prompt(
    who: &str,
    spec: &ActionSpec,
    target: Option<&RequestTarget>,
    evaluation: &Evaluation,
) -> String {
    let what = match target {
        Some(t) => {
            let mut place = Vec::new();
            if let Some(env) = &t.environment {
                place.push(format!("environment {env}"));
            }
            if let Some(ws) = &t.workspace {
                place.push(format!("workspace {ws:?}"));
            }
            let place = if place.is_empty() {
                String::new()
            } else {
                format!(" ({})", place.join(", "))
            };
            format!("send {} {}{place}", t.method, t.url)
        }
        None => format!(
            "run {} ({}, {})",
            spec.id,
            spec.title,
            effect_word(spec.side_effect)
        ),
    };
    format!(
        "{who} wants to {what}. Asked by {}: {}.",
        evaluation.rule, evaluation.reason
    )
}

/// `*` matches everything, `prefix*` matches ids starting with `prefix`,
/// anything else must be equal.
pub fn glob_matches(pattern: &str, id: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => id.starts_with(prefix),
        None => pattern == id,
    }
}
