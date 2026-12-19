//! [`InteractivePolicy`], Dispatcher's approval policy: the rules of a
//! [`PolicyService`], with prompts that say what is sent where.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use super::{
    ActionSpec, ApprovalContext, ApprovalPolicy, AskRequest, Caller, Decision, GrantScope,
    ResolveContext, ResolveFn, Resolvers, Services,
};
use crate::policy::{
    Evaluation, PolicyFileError, PolicyRule, PolicyService, RequestTarget, RuleDecision,
    RuleSource, TargetCheck, TargetCheckExt, caller_label, effect_word, sanitize,
};

/// The policy the host installs (ARCHITECTURE.md §8b, "Approvals"): the
/// rules of a [`PolicyService`] (fixed, user, built-in and workspace rules,
/// first match wins; see [`crate::policy`]).
///
/// - `Ui` and `Cli` callers may run anything;
/// - agents and MCP clients may never run `approval.*`, `secret.*` writes,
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
        self.check_with_target(caller, spec, input).0
    }

    /// Resolves the target itself (as the `request.send` resolver does),
    /// then [`decide`](Self::decide)s.
    fn check_with_target(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Decision, TargetCheck) {
        let target = self.service.resolve_target(caller, spec, input);
        self.decide(caller, spec, input, target)
    }

    fn decide(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        target: TargetCheck,
    ) -> (Decision, TargetCheck) {
        let target = target.request().cloned();
        let mut evaluation = self
            .service
            .evaluate_call(caller, spec, input, target.as_ref());
        let sends = id_sends(spec);
        let id = spec.id.as_str();
        let who = caller_label(caller);
        // An agent may open only workspaces the user has opened before
        // (ARCHITECTURE.md §5, "Secrets").
        if id == "workspace.open"
            && caller.is_agent()
            && evaluation.decision != RuleDecision::Deny
            && let Some((decision, reason)) = self.service.workspace_open_check(input)
        {
            evaluation.decision = evaluation.decision.max(decision);
            evaluation.rule = "fixed:known-workspaces".to_owned();
            evaluation.source = RuleSource::Fixed;
            evaluation.reason = reason;
            evaluation.allow_session = false;
        }
        // The app opening a workspace whose id another root already owns
        // (a copy, possibly planted, would read that workspace's secrets):
        // the user confirms in the app before it opens and is remembered.
        if id == "workspace.open"
            && matches!(caller, Caller::Ui { .. })
            && let Some((RuleDecision::Deny, reason)) = self.service.workspace_open_check(input)
        {
            return (
                Decision::AskWith(Box::new(AskRequest {
                    prompt: sanitize(&format!("Open this workspace anyway? {reason}."), 900),
                    scope: GrantScope::Never,
                    context: Some(ApprovalContext {
                        rule: "fixed:known-workspaces".to_owned(),
                        reason: sanitize(&reason, 400),
                        target: None,
                    }),
                })),
                TargetCheck::NotApplicable,
            );
        }
        let decision = match evaluation.decision {
            RuleDecision::Allow => Decision::Allow,
            RuleDecision::Deny => Decision::Deny(match evaluation.source {
                RuleSource::Fixed => format!("{who} cannot run {id}: {}", evaluation.reason),
                _ => format!(
                    "{who} cannot run {id}: denied by rule {} ({})",
                    sanitize(&evaluation.rule, 80),
                    sanitize(&evaluation.reason, 200)
                ),
            }),
            RuleDecision::Ask => {
                let edit = edit_of(&self.service, id, input);
                let prompt = prompt(&who, spec, target.as_ref(), edit.as_ref(), &evaluation);
                let scope = match (&target, &edit, evaluation.allow_session) {
                    (_, _, false) => GrantScope::Never,
                    (Some(t), _, true) => GrantScope::Key(t.grant_scope()),
                    (None, Some(edit), true) => edit.scope.clone(),
                    // A send whose request couldn't be worked out: what a
                    // grant would cover is unknown.
                    (None, None, true) if sends => GrantScope::Never,
                    (None, None, true) => GrantScope::Action,
                };
                Decision::AskWith(Box::new(AskRequest {
                    prompt,
                    scope,
                    context: Some(ApprovalContext {
                        rule: evaluation.rule,
                        reason: sanitize(&evaluation.reason, 200),
                        target: target.clone().map(Into::into),
                    }),
                }))
            }
        };
        let check = match (sends, target) {
            (_, Some(t)) => TargetCheck::Resolved(t.into()),
            (true, None) => TargetCheck::Unresolved,
            (false, None) => TargetCheck::NotApplicable,
        };
        (decision, check)
    }

    /// `request.send`'s: the request it will send, re-read from the
    /// workspace files ([`PolicyService::resolve_target`]).
    fn resolvers(&self) -> Resolvers {
        let service = Arc::clone(&self.service);
        vec![(
            "request.send".to_owned(),
            Arc::new(ResolveFn(move |cx: &ResolveContext<'_>, input: &Value| {
                Ok(service.resolve_target(cx.caller(), cx.spec(), input))
            })),
        )]
    }

    /// The rules, for the `policy.*` actions.
    fn shared_services(&self) -> Services {
        let mut services = Services::new();
        services.insert_arc(Arc::clone(&self.service));
        services
    }
}

fn id_sends(spec: &ActionSpec) -> bool {
    spec.id.as_str() == "request.send"
}

/// What a request or workspace edit sets, for its prompt, and what a
/// session grant for it covers: never the whole action, since a saved URL
/// is sent later.
struct Edit {
    detail: String,
    scope: GrantScope,
}

fn edit_of(service: &PolicyService, action: &str, input: &Value) -> Option<Edit> {
    let str_at = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_owned);
    // Grants are per workspace, like a send's.
    let workspace = service
        .workspaces()
        .and_then(|w| {
            w.resolve(input.get("workspace").and_then(Value::as_str))
                .ok()
        })
        .map(|h| format!(" (workspace {})", h.id()))
        .unwrap_or_default();
    let (method, url) = match action {
        "request.create" => (str_at(input.get("method")), str_at(input.get("url"))),
        "request.update" => {
            let patch = input.get("patch");
            (
                str_at(patch.and_then(|p| p.get("method"))),
                str_at(patch.and_then(|p| p.get("url"))),
            )
        }
        "workspace.create" => {
            return Some(Edit {
                detail: workspace_detail(input),
                scope: GrantScope::Never,
            });
        }
        _ => return None,
    };
    let creating = action == "request.create";
    let detail = match (&method, &url) {
        (m, Some(u)) if creating => format!(
            "save {} {}",
            sanitize(m.as_deref().unwrap_or("GET"), 20),
            sanitize(u, 300)
        ),
        (Some(m), Some(u)) => format!("set {} {}", sanitize(m, 20), sanitize(u, 300)),
        (None, Some(u)) => format!("set the URL to {}", sanitize(u, 300)),
        (Some(m), None) => format!("set the method to {}", sanitize(m, 20)),
        (None, None) => "change neither the URL nor the method".to_owned(),
    };
    // A literal URL's host (as the HTTP client parses it); a templated or
    // unparseable one can't be scoped, so it asks every time.
    let host = url.as_deref().filter(|u| !u.contains("{{")).and_then(|u| {
        url::Url::parse(u)
            .ok()
            .and_then(|u| u.host_str().map(crate::policy::normalize_host))
    });
    let scope = match (&method, &url, host) {
        (None, None, _) => GrantScope::Key(sanitize(
            &format!("{action} without URL or method changes{workspace}"),
            500,
        )),
        (_, Some(_), Some(host)) => GrantScope::Key(sanitize(
            &format!("{action} with URLs on {host}{workspace}"),
            500,
        )),
        _ => GrantScope::Never,
    };
    Some(Edit { detail, scope })
}

/// `create a workspace at <path>: vars a=1, token=••••; environment dev
/// (vars base=https://…; secrets api_token)`: everything it defines,
/// credential-like values masked.
fn workspace_detail(input: &Value) -> String {
    use crate::action::{REDACTED, is_sensitive_key};
    let vars = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_object)
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        let value = if is_sensitive_key(k) {
                            REDACTED.to_owned()
                        } else {
                            v.as_str().map_or_else(|| v.to_string(), str::to_owned)
                        };
                        format!("{k}={value}")
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let path = input
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut parts = Vec::new();
    let top = vars(input.get("vars"));
    if !top.is_empty() {
        parts.push(format!("vars {}", top.join(", ")));
    }
    if let Some(envs) = input.get("environments").and_then(Value::as_object) {
        for (name, env) in envs {
            let mut inner = Vec::new();
            let v = vars(env.get("vars"));
            if !v.is_empty() {
                inner.push(format!("vars {}", v.join(", ")));
            }
            if let Some(secrets) = env.get("secrets").and_then(Value::as_object)
                && !secrets.is_empty()
            {
                let names: Vec<&str> = secrets.keys().map(String::as_str).collect();
                inner.push(format!("secrets {}", names.join(", ")));
            }
            parts.push(if inner.is_empty() {
                format!("environment {name}")
            } else {
                format!("environment {name} ({})", inner.join("; "))
            });
        }
    }
    let mut text = format!("create a workspace at {path}");
    if !parts.is_empty() {
        text.push_str(": ");
        text.push_str(&parts.join("; "));
    }
    sanitize(&text, 600)
}

/// One line: who wants what, where, and which rule asked. The same text is
/// shown by the app, `dispatch approvals` and in errors MCP clients see.
/// Everything shown that a caller or a file controls is escaped and cut.
fn prompt(
    who: &str,
    spec: &ActionSpec,
    target: Option<&RequestTarget>,
    edit: Option<&Edit>,
    evaluation: &Evaluation,
) -> String {
    let what = match target {
        Some(t) => {
            let mut place = Vec::new();
            if let Some(env) = &t.environment {
                place.push(format!("environment {}", sanitize(env, 60)));
            }
            if let Some(ws) = &t.workspace {
                place.push(format!("workspace {ws:?}"));
            }
            let place = if place.is_empty() {
                String::new()
            } else {
                format!(" ({})", place.join(", "))
            };
            // Lead with the host the client will contact.
            match &t.host {
                Some(host) => format!("send a request to {host}: {} {}{place}", t.method, t.path),
                None => format!(
                    "send a request to a host not known before sending: {} {}{place}",
                    t.method, t.url
                ),
            }
        }
        None => {
            let mut what = format!(
                "run {} ({}, {})",
                spec.id,
                sanitize(&spec.title, 60),
                effect_word(spec.side_effect)
            );
            if let Some(edit) = edit {
                what.push_str(": ");
                what.push_str(&edit.detail);
            }
            what
        }
    };
    let line = format!(
        "{who} wants to {what}. Asked by {}: {}.",
        sanitize(&evaluation.rule, 80),
        sanitize(&evaluation.reason, 200)
    );
    sanitize(&line, 900)
}
