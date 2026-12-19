//! `policy.rules` and `policy.test`: the kernel's actions
//! ([`windlass_core::policy::actions`]) over [`QuarryRule`]s. Read-only,
//! and for the user only (the fixed rule `fixed:policy`): `policy.test`
//! resolves any workspace it is given.

use windlass_core::action::{Action, SideEffect};
use windlass_core::policy::actions as kernel;

pub use kernel::{ListRulesInput, ListRulesOutput, RuleEntry, TestPolicyInput, TestPolicyOutput};

use super::QuarryRule;
use crate::actions::{
    ConnectionAdd, ConnectionList, ConnectionTest, QueryExplain, QueryList, QueryRun, QuerySave,
    SchemaDescribe, SecretDelete, SecretSet, WorkspaceAdd, WorkspaceInit,
};
use crate::approvals::{ListApprovals, ListGrants, RespondApproval, RevokeGrant};

/// `policy.rules`.
pub type ListRules = kernel::ListRules<QuarryRule>;
/// `policy.test`.
pub type TestPolicy = kernel::TestPolicy<QuarryRule>;

/// The title and declared side effect of each of Quarry's actions.
/// `policy.test` reads them from the registry; this table pins them.
pub const ACTIONS: &[(&str, &str, SideEffect)] = &[
    action::<ConnectionList>(),
    action::<ConnectionTest>(),
    action::<SchemaDescribe>(),
    action::<QueryRun>(),
    action::<QueryExplain>(),
    action::<QueryList>(),
    action::<QuerySave>(),
    action::<ConnectionAdd>(),
    action::<SecretSet>(),
    action::<SecretDelete>(),
    action::<WorkspaceInit>(),
    action::<WorkspaceAdd>(),
    action::<ListApprovals>(),
    action::<RespondApproval>(),
    action::<ListGrants>(),
    action::<RevokeGrant>(),
    action::<ListRules>(),
    action::<TestPolicy>(),
];

const fn action<A: Action>() -> (&'static str, &'static str, SideEffect) {
    (A::ID, A::TITLE, A::SIDE_EFFECT)
}

/// Registers `policy.rules` and `policy.test`.
pub fn register(
    builder: &mut crate::RegistryBuilder,
) -> Result<(), windlass_core::action::RegistryError> {
    windlass_core::policy::register_policy_actions::<_, QuarryRule>(builder)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_no_duplicates() {
        let mut ids: Vec<&str> = ACTIONS.iter().map(|(id, ..)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), ACTIONS.len());
    }
}
