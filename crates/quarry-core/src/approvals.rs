//! `approval.list`, `approval.respond`, `approval.grants` and
//! `approval.revoke`: how the user answers the approvals agents and MCP
//! clients wait for in the daemon (`quarry approvals`).
//!
//! The kernel's actions ([`windlass_core::action::approval_actions`]),
//! with Quarry's descriptions. [`QuarryPolicy`](crate::QuarryPolicy)
//! denies all four to every agent (`fixed:approvals`), and the registry
//! does too whatever the policy says, or an agent could approve itself.

use windlass_core::action::approval_actions::{self as kernel, register_approval_actions_adjusted};
use windlass_core::action::{ActionSpec, RegistryError};

use crate::product::{Quarry, RegistryBuilder};

pub use kernel::{
    ListApprovalsInput, ListApprovalsOutput, ListGrantsInput, ListGrantsOutput,
    RespondApprovalInput, RespondApprovalOutput, RevokeGrantInput, RevokeGrantOutput,
};

/// `approval.list`.
pub type ListApprovals = kernel::ListApprovals<Quarry>;
/// `approval.respond`.
pub type RespondApproval = kernel::RespondApproval<Quarry>;
/// `approval.grants`.
pub type ListGrants = kernel::ListGrants<Quarry>;
/// `approval.revoke`.
pub type RevokeGrant = kernel::RevokeGrant<Quarry>;

/// Registers the four actions, with Quarry's descriptions.
pub fn register(builder: &mut RegistryBuilder) -> Result<&mut RegistryBuilder, RegistryError> {
    register_approval_actions_adjusted(builder, |spec: &mut ActionSpec| {
        let description = match spec.id.as_str() {
            "approval.list" => {
                "The agent and MCP calls waiting for the user's approval, oldest first, with \
                 their caller, action, summary, target and (redacted) input. Answer one with \
                 approval.respond."
            }
            "approval.respond" => {
                "Answers a pending approval: allow_once, allow_session (allow_once when the \
                 approval is not grantable) or deny, with an optional reason. Fails with \
                 not_found if it was already answered, expired or cancelled."
            }
            "approval.grants" => {
                "The allow_session grants: which caller may run what without asking, until the \
                 daemon restarts. Remove one with approval.revoke."
            }
            "approval.revoke" => {
                "Removes an allow_session grant, so the caller is asked again. Fails with \
                 not_found for an unknown grant_id."
            }
            _ => return,
        };
        spec.description = description.to_owned();
    })
}
