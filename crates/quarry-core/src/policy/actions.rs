//! `policy.rules` and `policy.test`: the approval rules, listed and
//! explained. Read-only, and for the user only (the fixed rule
//! `fixed:policy`): `policy.test` resolves any workspace it is given.

use futures::FutureExt;
use futures::future::BoxFuture;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use windlass_core::action::{Action, ActionContext, ActionError, Caller, GrantScope, SideEffect};
use windlass_core::policy::{AGENT_CLI, RuleDecision, RuleSource, TraceStep};

use super::{ActionInfo, CallTarget, QuarryEngine, decision, reason, resolve_call};
use crate::actions::{
    ConnectionAdd, ConnectionList, ConnectionTest, QueryExplain, QueryList, QueryRun, QuerySave,
    SchemaDescribe, SecretDelete, SecretSet, WorkspaceAdd, WorkspaceInit,
};
use crate::approvals::{ListApprovals, ListGrants, RespondApproval, RevokeGrant};
use crate::known::KnownWorkspaces;
use crate::state::{WORKSPACE_FIELD, WorkspaceHandle};

/// The title and declared side effect of each of Quarry's actions, for
/// `policy.test` (a handler can't read the registry's specs).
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

fn engine(cx: &ActionContext) -> Result<std::sync::Arc<QuarryEngine>, ActionError> {
    cx.service::<QuarryEngine>().map_err(|_| {
        ActionError::failed("this registry's approval policy is not Quarry's rule engine")
    })
}

// ---------------------------------------------------------------- policy.rules

/// Input of `policy.rules` (no parameters).
#[derive(Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRulesInput {}

/// One rule, as `policy.rules` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RuleEntry {
    /// `<source>:<id>`, e.g. `builtin:prod`.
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

/// `policy.rules`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListRules;

impl Action for ListRules {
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
            let engine = engine(&cx)?;
            let user = engine.user_rules();
            let rules = engine
                .fixed_rules()
                .iter()
                .chain(&user)
                .chain(engine.builtin_rules())
                .map(|r| RuleEntry {
                    rule: r.reference(),
                    source: r.source(),
                    decision: r.decision(),
                    allow_session: r.rule().allow_session,
                    conditions: r.rule().conditions_text(),
                    note: r.rule().note.clone(),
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
    /// The workspace the call would name: the absolute path of the
    /// directory holding quarry.toml. The CLI fills it in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Who calls: `agent-cli:<harness>` (default `agent-cli:claude-code`),
    /// `mcp:<client>` or `agent:<session>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// The action, e.g. `query.run`.
    pub action: String,
    /// Its input, e.g. `{"connection": "app", "sql": "DELETE FROM t"}`.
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
    /// call of it), `<connection>:<kind>`, or `never` (asks every time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<String>,
    /// The database target the rules saw, if the call touches one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<Value>,
    /// Every rule checked, in order.
    pub trace: Vec<TraceStep>,
}

/// `policy.test`.
#[derive(Debug, Clone, Copy, Default)]
pub struct TestPolicy;

fn parse_caller(text: &str) -> Result<Caller, ActionError> {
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

impl Action for TestPolicy {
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
            let engine = engine(&cx)?;
            let caller_text = input
                .caller
                .unwrap_or_else(|| format!("{AGENT_CLI}:claude-code"));
            let caller = parse_caller(&caller_text)?;
            let Some(&(id, title, declared)) = ACTIONS.iter().find(|(id, ..)| *id == input.action)
            else {
                return Err(ActionError::invalid_input(format!(
                    "no action {:?} (`quarry actions` lists them)",
                    input.action
                )));
            };
            let mut tested = input
                .input
                .unwrap_or_else(|| Value::Object(Default::default()));
            if let (Some(workspace), Value::Object(map)) = (&input.workspace, &mut tested)
                && !map.contains_key(WORKSPACE_FIELD)
            {
                map.insert(WORKSPACE_FIELD.into(), Value::String(workspace.clone()));
            }
            let call: Option<CallTarget> = super::RESOLVED_ACTIONS.contains(&id).then(|| {
                let handle = cx.service::<WorkspaceHandle>();
                let known = cx.service::<KnownWorkspaces>();
                match (handle, known) {
                    (Ok(handle), Ok(known)) => {
                        resolve_call(&handle, &known, id, &tested, cx.client_root())
                    }
                    _ => CallTarget {
                        unapproved: None,
                        resolved: false,
                        db: None,
                        summary: None,
                    },
                }
            });
            let db = call.as_ref().and_then(|c| c.db.as_ref());
            let effect = db.map_or(declared, |db| db.effect().max(declared));
            let subject = windlass_core::policy::Subject {
                caller: &caller,
                action: id,
                effect,
                target: call.as_ref(),
            };
            let explanation = engine.explain(&subject, None);
            let evaluation = &explanation.evaluation;
            let info = ActionInfo { id, title, effect };
            let (prompt, grant) =
                match decision(evaluation, &caller, &info, call.as_ref()).into_ask() {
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
            Ok(TestPolicyOutput {
                caller: caller_text,
                action: id.to_owned(),
                decision: evaluation.decision,
                rule: evaluation.rule.clone(),
                reason: reason(evaluation, effect, call.as_ref()),
                prompt,
                grant,
                target: db.and_then(|db| serde_json::to_value(db).ok()),
                trace: explanation.trace,
            })
        }
        .boxed()
    }
}

/// Registers `policy.rules` and `policy.test`.
pub fn register(
    builder: &mut crate::RegistryBuilder,
) -> Result<(), windlass_core::action::RegistryError> {
    builder.register(ListRules)?.register(TestPolicy)?;
    Ok(())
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

    #[test]
    fn the_table_has_no_duplicates() {
        let mut ids: Vec<&str> = ACTIONS.iter().map(|(id, ..)| *id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), ACTIONS.len());
    }
}
