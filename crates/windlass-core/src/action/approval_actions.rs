//! `approval.list`, `approval.respond`, `approval.grants` and
//! `approval.revoke`: how the user answers the [`ApprovalBroker`].
//!
//! Register all four with [`register_approval_actions`] (or
//! [`register_approval_actions_adjusted`] to rewrite their spec texts).
//! Agents never run them: the registry denies `approval.*` to every caller
//! that doesn't act for the user, whatever the product's policy says
//! ([`is_approval_action`]), or an agent could approve itself. A product's
//! policy usually denies them first, with its own words.

use std::marker::PhantomData;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    Action, ActionContext, ActionError, ActionSpec, ApprovalBroker, ApprovalDecision, Caller,
    PendingApproval, RegistryBuilder, RegistryError, SessionGrant, SideEffect,
};
use crate::Product;

/// The action-id pattern of the approval actions, as a policy rule writes
/// it.
pub const APPROVAL_ACTIONS: &str = "approval.*";

/// The ids of the four approval actions, in registration order.
pub const APPROVAL_ACTION_IDS: [&str; 4] = [
    "approval.list",
    "approval.respond",
    "approval.grants",
    "approval.revoke",
];

/// Whether `action` is one of the user's approval actions (`approval.*`),
/// which only the user's own clients may run.
pub fn is_approval_action(action: &str) -> bool {
    action.starts_with("approval.")
}

/// Registers the four approval actions with the kernel's spec texts.
pub fn register_approval_actions<P: Product>(
    builder: &mut RegistryBuilder<P>,
) -> Result<&mut RegistryBuilder<P>, RegistryError> {
    register_approval_actions_adjusted(builder, |_| {})
}

/// [`register_approval_actions`], with each spec passed through `adjust`
/// first (for a product that publishes its own schema texts).
pub fn register_approval_actions_adjusted<P: Product>(
    builder: &mut RegistryBuilder<P>,
    adjust: impl Fn(&mut ActionSpec),
) -> Result<&mut RegistryBuilder<P>, RegistryError> {
    builder
        .register_adjusted(ListApprovals::<P>::new(), &adjust)?
        .register_adjusted(RespondApproval::<P>::new(), &adjust)?
        .register_adjusted(ListGrants::<P>::new(), &adjust)?
        .register_adjusted(RevokeGrant::<P>::new(), &adjust)
}

fn broker<P: Product>(cx: &ActionContext) -> Result<Arc<ApprovalBroker<P>>, ActionError> {
    cx.services()
        .get::<ApprovalBroker<P>>()
        .ok_or_else(|| ActionError::unsupported(P::NO_BROKER_MESSAGE))
}

macro_rules! generic_action {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        pub struct $name<P>(PhantomData<fn() -> P>);

        impl<P> $name<P> {
            pub fn new() -> Self {
                Self(PhantomData)
            }
        }

        impl<P> Default for $name<P> {
            fn default() -> Self {
                Self::new()
            }
        }

        impl<P> Clone for $name<P> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<P> Copy for $name<P> {}

        impl<P> std::fmt::Debug for $name<P> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(stringify!($name))
            }
        }
    };
}

/// Input of `approval.list` (no parameters).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListApprovalsInput {}

/// Output of `approval.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListApprovalsOutput {
    /// Pending approvals, oldest first.
    pub approvals: Vec<PendingApproval>,
}

generic_action!(
    /// `approval.list`: what is waiting for an answer.
    ListApprovals
);

impl<P: Product> Action for ListApprovals<P> {
    const ID: &'static str = "approval.list";
    const TITLE: &'static str = "List Pending Approvals";
    const DESCRIPTION: &'static str = "List the agent and MCP invocations waiting for the user's approval, oldest first, \
with their caller, action, summary and (redacted) input. Answer one with approval.respond.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListApprovalsInput;
    type Output = ListApprovalsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: ListApprovalsInput,
    ) -> BoxFuture<'static, Result<ListApprovalsOutput, ActionError>> {
        async move {
            Ok(ListApprovalsOutput {
                approvals: broker::<P>(&cx)?.pending(),
            })
        }
        .boxed()
    }
}

/// Input of `approval.respond`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RespondApprovalInput {
    /// The `approval_id` from `approval.list` or the `approval_requested`
    /// event.
    pub approval_id: String,
    /// `allow_once`, `allow_session` (also allow later calls of this action
    /// by the same caller until the daemon restarts) or `deny`.
    pub decision: ApprovalDecision,
    /// Optional reason, passed to the caller with a denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Output of `approval.respond`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RespondApprovalOutput {
    /// The approval that was answered.
    pub approval_id: String,
    pub decision: ApprovalDecision,
    /// Who was waiting.
    pub caller: Caller,
    /// The action that was waiting.
    pub action: String,
}

generic_action!(
    /// `approval.respond`: answers a pending approval.
    RespondApproval
);

impl<P: Product> Action for RespondApproval<P> {
    const ID: &'static str = "approval.respond";
    const TITLE: &'static str = "Answer Approval";
    const DESCRIPTION: &'static str = "Answer a pending approval: allow_once, allow_session (remember for this caller and \
action, or for the approval's grant_scope, until the daemon restarts; allow_once when the approval is not \
grantable) or deny, with an optional reason. Fails with not_found if it was already answered, \
expired or cancelled.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = RespondApprovalInput;
    type Output = RespondApprovalOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RespondApprovalInput,
    ) -> BoxFuture<'static, Result<RespondApprovalOutput, ActionError>> {
        async move {
            let pending = broker::<P>(&cx)?.respond(
                cx.event_sink(),
                &input.approval_id,
                input.decision,
                input.reason,
                cx.caller(),
            )?;
            // allow_session on an approval that can't be remembered is
            // allow_once.
            let decision = match input.decision {
                ApprovalDecision::AllowSession if !pending.grantable => ApprovalDecision::AllowOnce,
                other => other,
            };
            Ok(RespondApprovalOutput {
                approval_id: pending.approval_id,
                decision,
                caller: pending.caller,
                action: pending.action,
            })
        }
        .boxed()
    }
}

/// Input of `approval.grants` (no parameters).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListGrantsInput {}

/// Output of `approval.grants`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListGrantsOutput {
    /// Session grants, oldest first.
    pub grants: Vec<SessionGrant>,
}

generic_action!(
    /// `approval.grants`: the remembered `allow_session` answers.
    ListGrants
);

impl<P: Product> Action for ListGrants<P> {
    const ID: &'static str = "approval.grants";
    const TITLE: &'static str = "List Session Grants";
    const DESCRIPTION: &'static str = "List the allow_session grants: which caller may run which action without asking, \
until the daemon restarts. Remove one with approval.revoke.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListGrantsInput;
    type Output = ListGrantsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: ListGrantsInput,
    ) -> BoxFuture<'static, Result<ListGrantsOutput, ActionError>> {
        async move {
            Ok(ListGrantsOutput {
                grants: broker::<P>(&cx)?.grants(),
            })
        }
        .boxed()
    }
}

/// Input of `approval.revoke`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevokeGrantInput {
    /// The `grant_id` from `approval.grants`.
    pub grant_id: String,
}

/// Output of `approval.revoke`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RevokeGrantOutput {
    /// The grant that was removed.
    pub grant: SessionGrant,
}

generic_action!(
    /// `approval.revoke`: forgets a session grant, so the next call asks
    /// again.
    RevokeGrant
);

impl<P: Product> Action for RevokeGrant<P> {
    const ID: &'static str = "approval.revoke";
    const TITLE: &'static str = "Revoke Session Grant";
    const DESCRIPTION: &'static str = "Remove an allow_session grant, so the caller is asked again next time. \
Fails with not_found for an unknown grant_id.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = RevokeGrantInput;
    type Output = RevokeGrantOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RevokeGrantInput,
    ) -> BoxFuture<'static, Result<RevokeGrantOutput, ActionError>> {
        async move {
            let grant = broker::<P>(&cx)?.revoke(&input.grant_id).ok_or_else(|| {
                ActionError::not_found(format!("no session grant {:?}", input.grant_id))
            })?;
            Ok(RevokeGrantOutput { grant })
        }
        .boxed()
    }
}
