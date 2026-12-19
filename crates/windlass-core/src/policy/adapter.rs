//! [`EnginePolicy`]: the rule engine as the registry's approval policy.
//!
//! What every product used to write around [`PolicyEngine`]: build the
//! [`Subject`] from the call and its resolved target, evaluate, turn the
//! [`Evaluation`] into a [`Decision`] (the deny message, the prompt, what
//! "Allow for session" covers, the [`ApprovalContext`]), hand the target to
//! the handler, install the resolvers and share the engine with the
//! actions. The product's words come in through [`PolicyHooks`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;

use super::{Evaluation, Explanation, PolicyEngine, Rule, RuleDecision, Subject};
use crate::action::{
    ActionError, ActionSpec, ApprovalContext, ApprovalPolicy, ApprovalTarget, Ask, Caller,
    Decision, GrantScope, ResolveContext, Resolvers, Services, TargetCheck, TargetResolver,
};
use crate::text::sanitize;

/// The longest prompt an approval shows.
const PROMPT_MAX: usize = 900;
/// The longest reason an approval shows.
const REASON_MAX: usize = 400;

/// One call, as the hooks see it after the rules decided.
#[derive(Debug)]
pub struct Call<'a, T: ?Sized> {
    pub caller: &'a Caller,
    /// The action's spec, with the call's effective side effect (the
    /// stronger of the declared one and the resolved target's).
    pub spec: &'a ActionSpec,
    /// The product's resolved target, if the action has one.
    pub target: Option<&'a T>,
    /// What the rules decided.
    pub evaluation: &'a Evaluation,
}

/// A product's words around the engine's decisions. Every method has a
/// default; implement the ones the product says differently.
pub trait PolicyHooks<R: Rule>: Send + Sync + 'static {
    /// How prompts and denials name `caller`
    /// ([`text::caller_label`](crate::text::caller_label)).
    fn caller_label(&self, caller: &Caller) -> String {
        crate::text::caller_label(caller)
    }

    /// The approval prompt, one line: "<caller> wants to run <action>".
    fn prompt(&self, call: &Call<'_, R::Target>) -> String {
        format!(
            "{} wants to run {}",
            self.caller_label(call.caller),
            call.spec.id
        )
    }

    /// Why, in words: the [`Evaluation`]'s reason (the explaining
    /// condition, else the rule's note, else its conditions).
    fn reason(&self, call: &Call<'_, R::Target>) -> String {
        call.evaluation.reason.clone()
    }

    /// What "Allow for session" covers when the rule offers it: `Some(key)`
    /// grants this caller the action on `key` only (one connection, say);
    /// `None` (the default) the whole action.
    fn grant_key(&self, _call: &Call<'_, R::Target>) -> Option<String> {
        None
    }

    /// What the handler gets back ([`ActionContext::approved_target`](crate::action::ActionContext::approved_target))
    /// and approvals show, from the target the rules matched: by default
    /// the resolved target itself. A product whose rules see more than
    /// its handlers check (whether the workspace is approved, say) hands
    /// over only the part that is approved.
    fn hand_off(&self, _target: &R::Target, resolved: ApprovalTarget) -> TargetCheck {
        TargetCheck::Resolved(resolved)
    }
}

/// The default words ([`PolicyHooks`]'s defaults).
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultHooks;

impl<R: Rule> PolicyHooks<R> for DefaultHooks {}

/// Everything [`EnginePolicy`] worked out about one call.
#[derive(Debug, Clone)]
pub struct Verdict {
    /// The decision and every rule checked.
    pub explanation: Explanation,
    /// Why, in the product's words ([`PolicyHooks::reason`]), before
    /// [`Decision`] wraps it.
    pub reason: String,
    pub decision: Decision,
    /// The target the handler gets ([`PolicyHooks::hand_off`]).
    pub check: TargetCheck,
}

/// The [`PolicyEngine`] as an [`ApprovalPolicy`]: the product's resolvers
/// work out each call's target, the rules decide on it, and the
/// [`PolicyHooks`] put the decision in the product's words.
///
/// - `allow` runs the call; `deny` fails it with "<caller> cannot run
///   <action>: <reason>".
/// - `ask` prompts with [`PolicyHooks::prompt`]. "Allow for session" covers
///   the action (or [`PolicyHooks::grant_key`]), unless the rule says
///   `allow_session = false`. The approval shows the deciding rule, the
///   reason and the handed-off target.
/// - The user's own clients run anything, and their calls aren't resolved.
///
/// The engine (`Arc<PolicyEngine<R>>`) and the policy itself are shared
/// with the actions as services: `policy.rules` and `policy.test`
/// ([`register_policy_actions`](super::register_policy_actions)) and
/// actions that filter what they list ([`PolicyEngine::visible`]).
pub struct EnginePolicy<R: Rule> {
    engine: Arc<PolicyEngine<R>>,
    hooks: Arc<dyn PolicyHooks<R>>,
    resolvers: BTreeMap<String, Arc<dyn TargetResolver>>,
}

impl<R: Rule> Clone for EnginePolicy<R> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            hooks: Arc::clone(&self.hooks),
            resolvers: self.resolvers.clone(),
        }
    }
}

impl<R: Rule> fmt::Debug for EnginePolicy<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnginePolicy")
            .field("engine", &self.engine)
            .field("resolved", &self.resolvers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl<R: Rule> EnginePolicy<R>
where
    R::Target: Sized,
{
    /// `engine` with the default words and no resolvers.
    pub fn new(engine: impl Into<Arc<PolicyEngine<R>>>) -> Self {
        Self {
            engine: engine.into(),
            hooks: Arc::new(DefaultHooks),
            resolvers: BTreeMap::new(),
        }
    }

    /// The product's words.
    #[must_use]
    pub fn hooks(mut self, hooks: impl PolicyHooks<R>) -> Self {
        self.hooks = Arc::new(hooks);
        self
    }

    /// Resolves the target of each of `actions` with `resolver`, for
    /// agents' calls (the user's own clients' calls aren't resolved). The
    /// resolver returns a [`TargetCheck::Resolved`] holding an `R::Target`
    /// for the rules to match.
    #[must_use]
    pub fn resolve(mut self, actions: &[&str], resolver: impl TargetResolver + 'static) -> Self {
        let resolver: Arc<dyn TargetResolver> = Arc::new(AgentsOnly(Arc::new(resolver)));
        for action in actions {
            self.resolvers
                .insert((*action).to_owned(), Arc::clone(&resolver));
        }
        self
    }

    pub fn engine(&self) -> &Arc<PolicyEngine<R>> {
        &self.engine
    }

    /// The resolver of `action`, if this policy resolves it.
    pub fn resolver(&self, action: &str) -> Option<Arc<dyn TargetResolver>> {
        self.resolvers.get(action).cloned()
    }

    /// Decides `caller`'s call of `spec` (with the call's effective side
    /// effect) on the resolved `target`, with every rule checked.
    pub fn verdict(&self, caller: &Caller, spec: &ActionSpec, target: TargetCheck) -> Verdict {
        let typed = target.target().and_then(|t| t.get::<R::Target>());
        let subject = Subject {
            caller,
            action: spec.id.as_str(),
            effect: spec.side_effect,
            target: typed,
        };
        let explanation = self.engine.explain(&subject, None);
        let evaluation = &explanation.evaluation;
        let call = Call {
            caller,
            spec,
            target: typed,
            evaluation,
        };
        let reason = self.hooks.reason(&call);
        let check = match (&target, typed) {
            (TargetCheck::Resolved(resolved), Some(typed)) => {
                self.hooks.hand_off(typed, resolved.clone())
            }
            _ => target.clone(),
        };
        let decision = match evaluation.decision {
            RuleDecision::Allow => Decision::Allow,
            RuleDecision::Deny => Decision::Deny(format!(
                "{} cannot run {}: {reason}",
                self.hooks.caller_label(caller),
                spec.id
            )),
            RuleDecision::Ask => {
                let scope = if evaluation.allow_session {
                    self.hooks
                        .grant_key(&call)
                        .map_or(GrantScope::Action, GrantScope::Key)
                } else {
                    GrantScope::Never
                };
                Ask::new(sanitize(&self.hooks.prompt(&call), PROMPT_MAX))
                    .with_scope(scope)
                    .with_context(ApprovalContext {
                        rule: evaluation.rule.clone(),
                        reason: sanitize(&reason, REASON_MAX),
                        target: check.target().cloned(),
                    })
                    .into()
            }
        };
        Verdict {
            reason,
            decision,
            check,
            explanation,
        }
    }
}

impl<R: Rule> ApprovalPolicy for EnginePolicy<R>
where
    R::Target: Sized,
{
    /// What the rules say for a call that names nothing.
    fn check(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> Decision {
        self.decide(caller, spec, input, TargetCheck::NotApplicable)
            .0
    }

    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        _input: &Value,
        target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        let verdict = self.verdict(caller, spec, target);
        (verdict.decision, verdict.check)
    }

    fn resolvers(&self) -> Resolvers {
        self.resolvers
            .iter()
            .map(|(action, resolver)| (action.clone(), Arc::clone(resolver)))
            .collect()
    }

    /// The engine, and this policy (for `policy.test`).
    fn shared_services(&self) -> Services {
        let mut services = Services::new();
        services.insert_arc(Arc::clone(&self.engine));
        services.insert(self.clone());
        services
    }
}

/// A resolver that leaves the user's own clients' calls alone: no rule
/// applies to them, so there is nothing to resolve.
struct AgentsOnly(Arc<dyn TargetResolver>);

impl TargetResolver for AgentsOnly {
    fn resolve<'a>(
        &'a self,
        cx: &'a ResolveContext<'a>,
        input: &'a Value,
    ) -> BoxFuture<'a, Result<TargetCheck, ActionError>> {
        if cx.caller().acts_for_user() {
            return Box::pin(futures::future::ready(Ok(TargetCheck::NotApplicable)));
        }
        self.0.resolve(cx, input)
    }
}
