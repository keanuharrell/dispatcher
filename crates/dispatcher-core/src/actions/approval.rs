//! `approval.list`, `approval.respond`, `approval.grants` and
//! `approval.revoke`: how the user answers the [`ApprovalBroker`]
//! (ARCHITECTURE.md §8b, "Approvals").
//!
//! Policies must never let an agent or MCP client call these
//! ([`InteractivePolicy`](crate::action::InteractivePolicy) always denies
//! them), or an agent could approve itself.

use crate::action::ActionContextExt;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::{
    Action, ActionContext, ActionError, ApprovalBroker, ApprovalDecision, Caller, PendingApproval,
    SessionGrant, SideEffect,
};

fn broker(cx: &ActionContext) -> Result<std::sync::Arc<ApprovalBroker>, ActionError> {
    cx.services().get::<ApprovalBroker>().ok_or_else(|| {
        ActionError::unsupported(
            "approvals are disabled in this host: actions that need approval fail with approval_required",
        )
    })
}

/// Input of `approval.list` (no parameters).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListApprovalsInput {}

/// Output of `approval.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListApprovalsOutput {
    /// Pending approvals, oldest first.
    #[schemars(with = "Vec<super::approval_schema::PendingApprovalSchema>")]
    pub approvals: Vec<PendingApproval>,
}

/// `approval.list`: what is waiting for an answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListApprovals;

impl Action for ListApprovals {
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
                approvals: broker(&cx)?.pending(),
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
    #[schemars(with = "super::approval_schema::CallerSchema")]
    pub caller: Caller,
    /// The action that was waiting.
    pub action: String,
}

/// `approval.respond`: answers a pending approval.
#[derive(Debug, Clone, Copy, Default)]
pub struct RespondApproval;

impl Action for RespondApproval {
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
            let pending = broker(&cx)?.respond(
                cx.events(),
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
    #[schemars(with = "Vec<super::approval_schema::SessionGrantSchema>")]
    pub grants: Vec<SessionGrant>,
}

/// `approval.grants`: the remembered `allow_session` answers.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListGrants;

impl Action for ListGrants {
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
                grants: broker(&cx)?.grants(),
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
    #[schemars(with = "super::approval_schema::SessionGrantSchema")]
    pub grant: SessionGrant,
}

/// `approval.revoke`: forgets a session grant, so the next call asks again.
#[derive(Debug, Clone, Copy, Default)]
pub struct RevokeGrant;

impl Action for RevokeGrant {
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
            let grant = broker(&cx)?.revoke(&input.grant_id).ok_or_else(|| {
                ActionError::not_found(format!("no session grant {:?}", input.grant_id))
            })?;
            Ok(RevokeGrantOutput { grant })
        }
        .boxed()
    }
}
