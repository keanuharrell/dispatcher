//! `approval.list`, `approval.respond`, `approval.grants` and
//! `approval.revoke`: how the user answers the [`ApprovalBroker`]
//! (ARCHITECTURE.md §8b, "Approvals").
//!
//! The actions are the Windlass kernel's
//! ([`windlass_core::action::approval_actions`]); Dispatcher registers them
//! with its own output schemas ([`register`]), which keep the descriptions
//! Dispatcher has always published.
//!
//! Policies must never let an agent or MCP client call these
//! ([`InteractivePolicy`](crate::action::InteractivePolicy) always denies
//! them, and so does the kernel's registry), or an agent could approve
//! itself.

#[cfg(doc)]
use crate::action::ApprovalBroker;
use crate::action::{
    ActionSpec, Dispatcher, RegistryBuilder, RegistryError, output_schema_for,
    register_approval_actions_adjusted,
};
use windlass_core::action::approval_actions as kernel;

pub use kernel::{
    ListApprovalsInput, ListApprovalsOutput, ListGrantsInput, ListGrantsOutput,
    RespondApprovalInput, RespondApprovalOutput, RevokeGrantInput, RevokeGrantOutput,
};

/// `approval.list`: what is waiting for an answer.
pub type ListApprovals = kernel::ListApprovals<Dispatcher>;
/// `approval.respond`: answers a pending approval.
pub type RespondApproval = kernel::RespondApproval<Dispatcher>;
/// `approval.grants`: the remembered `allow_session` answers.
pub type ListGrants = kernel::ListGrants<Dispatcher>;
/// `approval.revoke`: forgets a session grant, so the next call asks again.
pub type RevokeGrant = kernel::RevokeGrant<Dispatcher>;

/// Registers the four actions, with the output schemas Dispatcher
/// publishes (`site/generated/actions.json`).
pub fn register(builder: &mut RegistryBuilder) -> Result<&mut RegistryBuilder, RegistryError> {
    use super::approval_schema as schema;
    register_approval_actions_adjusted(builder, |spec: &mut ActionSpec| {
        spec.output_schema = match spec.id.as_str() {
            "approval.list" => output_schema_for::<schema::ListApprovalsOutput>(),
            "approval.respond" => output_schema_for::<schema::RespondApprovalOutput>(),
            "approval.grants" => output_schema_for::<schema::ListGrantsOutput>(),
            "approval.revoke" => output_schema_for::<schema::RevokeGrantOutput>(),
            _ => return,
        };
    })
}
