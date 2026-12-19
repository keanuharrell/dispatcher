//! `policy.rules` and `policy.test`: the approval rules, listed and
//! explained, for any product on [`EnginePolicy`]. Register both with
//! [`register_policy_actions`].
//!
//! Both only read, and both are for the user: `policy.test` resolves any
//! workspace it is given, so a product denies `policy.*` to agents in its
//! fixed rules.

use std::marker::PhantomData;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AGENT_CLI, EnginePolicy, PolicyEngine, Rule, RuleDecision, RuleSource, TraceStep};
use crate::Product;
use crate::action::{
    Action, ActionCatalog, ActionContext, ActionError, Caller, GrantScope, RegistryBuilder,
    RegistryError, ResolveContext, SideEffect, TargetCheck,
};

/// The input key `policy.test` fills in with its `workspace`.
pub const WORKSPACE_KEY: &str = "workspace";

/// Registers `policy.rules` and `policy.test` for rules of type `R`. The
/// registry's policy must be an [`EnginePolicy<R>`] (it shares itself and
/// its engine as services).
pub fn register_policy_actions<P: Product, R: Rule>(
    builder: &mut RegistryBuilder<P>,
) -> Result<&mut RegistryBuilder<P>, RegistryError>
where
    R::Target: Sized,
{
    builder
        .register(ListRules::<R>::default())?
        .register(TestPolicy::<R>::default())
}

macro_rules! rule_action {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        pub struct $name<R>(PhantomData<fn() -> R>);

        impl<R> Default for $name<R> {
            fn default() -> Self {
                Self(PhantomData)
            }
        }

        impl<R> Clone for $name<R> {
            fn clone(&self) -> Self {
                Self::default()
            }
        }

        impl<R> std::fmt::Debug for $name<R> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(stringify!($name))
            }
        }
    };
}

// ---------------------------------------------------------------- policy.rules

/// Input of `policy.rules` (no parameters).
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRulesInput {}

/// One rule, as `policy.rules` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuleEntry {
    /// `<source>:<id>`, e.g. `builtin:reads`.
    pub rule: String,
    pub source: RuleSource,
    pub decision: RuleDecision,
    /// For `ask`: whether "Allow for session" is offered.
    pub allow_session: bool,
    /// Its conditions in words.
    pub conditions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Output of `policy.rules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListRulesOutput {
    /// The user's policy file, if this policy reads one (it may not exist).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_file: Option<String>,
    /// Why the user's file was refused, if it was (its previous rules, or
    /// none, apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Every rule, in the order they are checked: fixed, the user's,
    /// built-in.
    pub rules: Vec<RuleEntry>,
}

rule_action!(
    /// `policy.rules`: every rule, in the order they are checked.
    ListRules
);

impl<R: Rule> Action for ListRules<R> {
    const ID: &'static str = "policy.rules";
    const TITLE: &'static str = "List Approval Rules";
    const DESCRIPTION: &'static str = "The approval rules in the order they are checked (fixed, \
        the user's policy.toml, built-in): the first that matches an agent's call decides.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListRulesInput;
    type Output = ListRulesOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: ListRulesInput,
    ) -> BoxFuture<'static, Result<ListRulesOutput, ActionError>> {
        async move {
            let engine = cx.service::<PolicyEngine<R>>()?;
            let user = engine.user_rules();
            let rules = engine
                .fixed_rules()
                .iter()
                .chain(&user)
                .chain(engine.builtin_rules())
                .map(|r| {
                    let head = r.rule().head();
                    RuleEntry {
                        rule: r.reference(),
                        source: r.source(),
                        decision: head.decision,
                        allow_session: head.allow_session,
                        conditions: r.describe(),
                        note: head.note.map(str::to_owned),
                    }
                })
                .collect();
            Ok(ListRulesOutput {
                policy_file: engine.path().map(|p| p.display().to_string()),
                error: engine.load_error(),
                rules,
            })
        }
        .boxed()
    }
}

// ---------------------------------------------------------------- policy.test

/// Input of `policy.test`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestPolicyInput {
    /// The workspace the call would name: an absolute path, filled into
    /// the input's `workspace` when it has none. The CLI fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Who calls: `agent-cli:<harness>` (default `agent-cli:claude-code`),
    /// `mcp:<client>` or `agent:<session>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// The action's id.
    pub action: String,
    /// Its input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
}

/// Output of `policy.test`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TestPolicyOutput {
    pub caller: String,
    pub action: String,
    pub decision: RuleDecision,
    /// The deciding rule, `<source>:<id>`.
    pub rule: String,
    /// Why, as the caller or the approval would be told.
    pub reason: String,
    /// For `ask`: the prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// For `ask`: what "Allow for session" would cover: `action` (every
    /// call of it), a key (one target of it), or `never` (asks every time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    /// The target the handler would get, if the call has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Value>,
    /// Every rule checked, in order.
    pub trace: Vec<TraceStep>,
}

rule_action!(
    /// `policy.test`: what the rules would decide on an agent's call.
    TestPolicy
);

/// `agent-cli:<harness>`, `mcp:<client>` or `agent:<session>`; a missing
/// name is `test`.
pub fn parse_caller(text: &str) -> Result<Caller, ActionError> {
    let (kind, name) = text.split_once(':').unwrap_or((text, "test"));
    let name = if name.is_empty() { "test" } else { name }.to_owned();
    match kind {
        "agent" => Ok(Caller::Agent { session: name }),
        "mcp" => Ok(Caller::Mcp { client: name }),
        AGENT_CLI => Ok(Caller::AgentCli { harness: name }),
        _ => Err(ActionError::invalid_input(format!(
            "invalid caller {text:?}: expected agent-cli:<harness>, mcp:<client> or \
             agent:<session> (the user's own commands are never asked)"
        ))),
    }
}

impl<R: Rule> Action for TestPolicy<R>
where
    R::Target: Sized,
{
    const ID: &'static str = "policy.test";
    const TITLE: &'static str = "Test Approval Rules";
    const DESCRIPTION: &'static str = "Explains what the approval policy would decide if an agent \
        called an action with an input: the decision, the deciding rule, why, the prompt, and \
        every rule checked on the way. Runs nothing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = TestPolicyInput;
    type Output = TestPolicyOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: TestPolicyInput,
    ) -> BoxFuture<'static, Result<TestPolicyOutput, ActionError>> {
        async move {
            let policy = cx.service::<EnginePolicy<R>>().map_err(|_| {
                ActionError::failed("this registry's approval policy is not the rule engine")
            })?;
            let caller_text = input
                .caller
                .unwrap_or_else(|| format!("{AGENT_CLI}:claude-code"));
            let caller = parse_caller(&caller_text)?;
            let catalog = cx.service::<ActionCatalog>()?;
            let Some(spec) = catalog.get(&input.action) else {
                return Err(ActionError::invalid_input(format!(
                    "no action {:?} in this app",
                    input.action
                )));
            };
            let mut tested = input
                .input
                .unwrap_or_else(|| Value::Object(Default::default()));
            if let (Some(workspace), Value::Object(map)) = (&input.workspace, &mut tested)
                && !map.contains_key(WORKSPACE_KEY)
            {
                map.insert(WORKSPACE_KEY.into(), Value::String(workspace.clone()));
            }
            let check = match policy.resolver(spec.id.as_str()) {
                Some(resolver) => {
                    let invocation = cx.invocation_id();
                    let rcx = ResolveContext::new(&caller, spec, cx.services(), &invocation)
                        .with_client_root(cx.client_root());
                    resolver.resolve(&rcx, &tested).await?
                }
                None => TargetCheck::NotApplicable,
            };
            let mut spec = spec.clone();
            spec.side_effect = check.effective(spec.side_effect);
            let verdict = policy.verdict(&caller, &spec, check);
            let (prompt, grant) = match verdict.decision.into_ask() {
                Some(ask) => (
                    Some(ask.prompt),
                    Some(match ask.scope {
                        GrantScope::Action => "action".to_owned(),
                        GrantScope::Key(key) => key,
                        GrantScope::Never => "never".to_owned(),
                    }),
                ),
                None => (None, None),
            };
            let evaluation = verdict.explanation.evaluation;
            Ok(TestPolicyOutput {
                caller: caller_text,
                action: spec.id.as_str().to_owned(),
                decision: evaluation.decision,
                rule: evaluation.rule,
                reason: verdict.reason,
                prompt,
                grant,
                target: verdict.check.target().map(|t| t.to_json()),
                trace: verdict.explanation.trace,
            })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callers() {
        assert!(
            matches!(parse_caller("mcp:cursor"), Ok(Caller::Mcp { client }) if client == "cursor")
        );
        assert!(
            matches!(parse_caller("agent-cli"), Ok(Caller::AgentCli { harness }) if harness == "test")
        );
        assert!(parse_caller("cli").is_err());
        assert!(parse_caller("user").is_err());
    }
}
