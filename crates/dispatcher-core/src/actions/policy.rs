//! `policy.rules`, `policy.add`, `policy.remove` and `policy.test`: the
//! approval rules (ARCHITECTURE.md §8b, "Policy file"), for
//! `dispatch approvals rules` and the app's settings.
//!
//! Agents and MCP clients may read and test the rules, never change them:
//! `policy.add` and `policy.remove` are fixed denials in every
//! [`PolicyService`].

use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::{Action, ActionContext, ActionError, Caller, SideEffect};
use crate::action::{DEFAULT_APPROVAL_TIMEOUT, DEFAULT_NO_RESPONDER_TIMEOUT};
use crate::policy::{
    CompiledRule, EffectMatch, PolicyFileError, PolicyRule, PolicyService, RequestTarget,
    RuleDecision, RuleSource, Subject, TraceStep, WORKSPACE_POLICY_FILE, test_target,
};
use crate::state::Workspaces;

fn service(cx: &ActionContext) -> Result<Arc<PolicyService>, ActionError> {
    cx.service::<PolicyService>()
}

fn file_error(e: PolicyFileError) -> ActionError {
    match e {
        PolicyFileError::NotFound(_) => ActionError::not_found(e.to_string()),
        PolicyFileError::NoFile => ActionError::unsupported(
            "this host has no user policy file (no config directory)".to_owned(),
        ),
        PolicyFileError::Io { .. } | PolicyFileError::Write { .. } => {
            ActionError::failed(e.to_string())
        }
        _ => ActionError::invalid_input(e.to_string()),
    }
}

/// A rule as listed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuleView {
    /// `<source>:<id>`, as prompts and `policy.test` name it.
    pub rule: String,
    pub source: RuleSource,
    /// Pass this to `policy.remove` (user rules).
    pub id: String,
    pub decision: RuleDecision,
    /// The conditions in words.
    pub when: String,
    /// The rule as written.
    pub definition: PolicyRule,
    /// `false` for a workspace rule that can't change anything (a workspace
    /// can only make decisions stricter, so its `allow` rules never apply).
    pub effective: bool,
}

impl RuleView {
    fn of(rule: &CompiledRule) -> Self {
        Self {
            rule: rule.reference(),
            source: rule.source(),
            id: rule.id().to_owned(),
            decision: rule.rule().decision,
            when: rule.rule().conditions(),
            definition: rule.rule().clone(),
            effective: !(rule.source() == RuleSource::Workspace
                && rule.rule().decision == RuleDecision::Allow),
        }
    }
}

/// Input of `policy.rules`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListRulesInput {
    /// Also list this workspace's rules (id or root path). Default: the
    /// only open workspace, if exactly one is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

/// Output of `policy.rules`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListRulesOutput {
    /// The user's policy file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Why the user's file is refused (its last good rules still apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The workspace policy file whose rules are listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_error: Option<String>,
    /// How long a prompt waits for an answer, in seconds.
    pub timeout_secs: u64,
    /// How long a prompt waits when nobody can answer, in seconds.
    pub no_responder_timeout_secs: u64,
    /// In evaluation order: fixed, user, built-in, then workspace rules.
    pub rules: Vec<RuleView>,
}

/// `policy.rules`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListRules;

impl Action for ListRules {
    const ID: &'static str = "policy.rules";
    const TITLE: &'static str = "List Approval Rules";
    const DESCRIPTION: &'static str = "List the approval rules in the order they are checked: fixed rules, the user's \
policy.toml, the built-in defaults, then the workspace's committed dispatcher.policy.toml (which can only make a \
decision stricter). The first matching rule decides allow, ask or deny for agents and MCP clients.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListRulesInput;
    type Output = ListRulesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListRulesInput,
    ) -> BoxFuture<'static, Result<ListRulesOutput, ActionError>> {
        async move {
            let service = service(&cx)?;
            let mut rules: Vec<RuleView> = PolicyService::fixed_rules()
                .iter()
                .map(RuleView::of)
                .collect();
            rules.extend(service.user_rules().iter().map(RuleView::of));
            rules.extend(PolicyService::builtin_rules().iter().map(RuleView::of));
            let root = cx
                .services()
                .get::<Workspaces>()
                .and_then(|w| w.resolve(input.workspace.as_deref()).ok())
                .map(|h| h.root().to_owned());
            let (mut workspace_path, mut workspace_error) = (None, None);
            if let Some(root) = &root {
                rules.extend(service.workspace_rules(root).iter().map(RuleView::of));
                workspace_path = Some(root.join(WORKSPACE_POLICY_FILE).display().to_string());
                workspace_error = service.workspace_error(root);
            }
            let settings = service.settings();
            Ok(ListRulesOutput {
                path: service.path().map(|p| p.display().to_string()),
                error: service.load_error(),
                workspace_path,
                workspace_error,
                timeout_secs: settings
                    .timeout
                    .unwrap_or(DEFAULT_APPROVAL_TIMEOUT)
                    .as_secs(),
                no_responder_timeout_secs: settings
                    .no_responder_timeout
                    .unwrap_or(DEFAULT_NO_RESPONDER_TIMEOUT)
                    .as_secs(),
                rules,
            })
        }
        .boxed()
    }
}

/// Input of `policy.add`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddRuleInput {
    /// The rule, as in policy.toml. Without an `id` one is made up from
    /// its conditions (e.g. `allow-api-example-com`).
    pub rule: PolicyRule,
    /// Put it before the user's other rules (default: after them; either
    /// way before the built-in defaults).
    #[serde(default)]
    pub first: bool,
}

/// Output of `policy.add` and `policy.remove`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RuleChangeOutput {
    pub rule: RuleView,
    /// The file that was changed.
    pub path: String,
}

/// `policy.add`.
#[derive(Debug, Clone, Copy, Default)]
pub struct AddRule;

impl Action for AddRule {
    const ID: &'static str = "policy.add";
    const TITLE: &'static str = "Add Approval Rule";
    const DESCRIPTION: &'static str = "Add a rule to the user's policy.toml (keeping its comments). Only the user can \
run this; agents and MCP clients are always denied.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = AddRuleInput;
    type Output = RuleChangeOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: AddRuleInput,
    ) -> BoxFuture<'static, Result<RuleChangeOutput, ActionError>> {
        async move {
            let service = service(&cx)?;
            let rule = service
                .add_rule(input.rule, input.first)
                .map_err(file_error)?;
            let id = rule.id.clone().unwrap_or_default();
            let view = service
                .user_rules()
                .iter()
                .find(|r| r.id() == id)
                .map(RuleView::of)
                .ok_or_else(|| ActionError::internal("the added rule is missing after reload"))?;
            Ok(RuleChangeOutput {
                rule: view,
                path: path_of(&service),
            })
        }
        .boxed()
    }
}

fn path_of(service: &PolicyService) -> String {
    service
        .path()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Input of `policy.remove`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveRuleInput {
    /// The rule's id in the user's file (`rule-<n>` for a rule without one).
    pub id: String,
}

/// `policy.remove`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveRule;

impl Action for RemoveRule {
    const ID: &'static str = "policy.remove";
    const TITLE: &'static str = "Remove Approval Rule";
    const DESCRIPTION: &'static str = "Remove a rule from the user's policy.toml by id. Only the user can run this; \
agents and MCP clients are always denied.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = RemoveRuleInput;
    type Output = RuleChangeOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RemoveRuleInput,
    ) -> BoxFuture<'static, Result<RuleChangeOutput, ActionError>> {
        async move {
            let service = service(&cx)?;
            let id = input
                .id
                .strip_prefix("user:")
                .unwrap_or(&input.id)
                .to_owned();
            // The view before removal, for the output.
            let before = service
                .user_rules()
                .iter()
                .find(|r| r.id() == id)
                .map(RuleView::of);
            service.remove_rule(&id).map_err(file_error)?;
            let rule =
                before.ok_or_else(|| ActionError::internal("the removed rule had no view"))?;
            Ok(RuleChangeOutput {
                rule,
                path: path_of(&service),
            })
        }
        .boxed()
    }
}

/// Input of `policy.test`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TestPolicyInput {
    /// The action id (default `request.send`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Its side effect (default: `external` for request.send, else
    /// `write`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectMatch>,
    /// `agent:<session>`, `mcp:<client>` or `agent-cli:<harness>` (default
    /// `mcp:test`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// The request URL; may use the workspace's `{{variables}}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The HTTP method (default GET).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// The environment (default: the workspace's default environment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// The workspace (id or root path) whose variables and policy file
    /// apply. Default: the only open workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Treat the URL as the caller's (an inline request), not a saved
    /// request's: environment allow rules then don't vouch for its host.
    #[serde(default)]
    pub inline: bool,
}

/// Output of `policy.test`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TestPolicyOutput {
    pub decision: RuleDecision,
    /// The deciding rule, `<source>:<id>`.
    pub rule: String,
    pub reason: String,
    /// For `ask`: whether "Allow for session" would be offered.
    pub allow_session: bool,
    /// The request as the policy sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestTarget>,
    /// What "Allow for session" would cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_scope: Option<String>,
    /// Every rule checked, in order, and why each didn't match.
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
        "ui" => Ok(Caller::Ui { client: name }),
        "cli" => Ok(Caller::Cli { client: name }),
        crate::policy::AGENT_CLI => Ok(Caller::AgentCli { harness: name }),
        _ => Err(ActionError::invalid_input(format!(
            "invalid caller {text:?}: expected agent:<session>, mcp:<client>, agent-cli:<harness>, ui or cli"
        ))),
    }
}

impl Action for TestPolicy {
    const ID: &'static str = "policy.test";
    const TITLE: &'static str = "Test Approval Rules";
    const DESCRIPTION: &'static str = "Explain what the approval policy would decide for an action (default \
request.send) by a caller, for a URL, method and environment: the decision, the deciding rule, why, and every rule \
checked on the way. Changes nothing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = TestPolicyInput;
    type Output = TestPolicyOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: TestPolicyInput,
    ) -> BoxFuture<'static, Result<TestPolicyOutput, ActionError>> {
        async move {
            let service = service(&cx)?;
            let action = input
                .action
                .clone()
                .unwrap_or_else(|| "request.send".into());
            crate::action::ActionId::new(&action).map_err(|_| {
                ActionError::invalid_input(format!(
                    "invalid action id {action:?}: expected dotted lowercase segments like \
                     \"request.send\" ([a-z][a-z0-9_]* separated by '.', at least two segments)"
                ))
            })?;
            let effect = match input.effect {
                Some(EffectMatch::Read) => SideEffect::Read,
                Some(EffectMatch::Write) => SideEffect::Write,
                Some(EffectMatch::External) => SideEffect::External,
                None if action == "request.send" => SideEffect::External,
                None => SideEffect::Write,
            };
            let caller = parse_caller(input.caller.as_deref().unwrap_or("mcp:test"))?;
            let workspaces = cx.services().get::<Workspaces>();
            let resolved = match &input.url {
                Some(url) => test_target(
                    workspaces.as_deref(),
                    input.workspace.as_deref(),
                    input.env.as_deref(),
                    input.method.as_deref().unwrap_or("GET"),
                    url,
                    input.inline,
                ),
                None => crate::policy::ResolvedSend {
                    target: None,
                    workspace_root: workspaces
                        .as_deref()
                        .and_then(|w| w.resolve(input.workspace.as_deref()).ok())
                        .map(|h| h.root().to_owned()),
                },
            };
            let subject = Subject {
                caller: &caller,
                action: &action,
                effect,
                request: resolved.target.as_ref(),
            };
            let explanation = service.explain(&subject, resolved.workspace_root.as_deref());
            let e = explanation.evaluation;
            let grant_scope = (e.decision == RuleDecision::Ask && e.allow_session)
                .then(|| resolved.target.as_ref().map(RequestTarget::grant_scope))
                .flatten();
            Ok(TestPolicyOutput {
                decision: e.decision,
                rule: e.rule,
                reason: e.reason,
                allow_session: e.allow_session,
                request: resolved.target,
                grant_scope,
                trace: explanation.trace,
            })
        }
        .boxed()
    }
}
