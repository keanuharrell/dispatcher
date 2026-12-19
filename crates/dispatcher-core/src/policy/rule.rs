//! [`PolicyRule`]: one `[[rule]]` of a policy file, and its compiled,
//! matchable form.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use windlass_core::policy::{Condition, Rule, RuleHead};

use super::host::{HostPattern, HostPatternError};
use super::target::RequestTarget;
use crate::action::Caller;

pub(crate) use windlass_core::policy::wildcard_matches;
pub use windlass_core::policy::{
    AGENT_CLI, EffectMatch, RuleDecision, RuleError, RuleSource, caller_text,
};

/// A validated [`PolicyRule`], ready to match.
pub type CompiledRule = windlass_core::policy::CompiledRule<PolicyRule>;

/// What a rule is matched against: the caller, the action, its side effect
/// and, for actions that send one, the resolved request.
pub type Subject<'a> = windlass_core::policy::Subject<'a, RequestTarget>;

/// A string or a list of strings (`host = "*.example.com"` or
/// `host = ["loopback", "private"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    /// The entries.
    pub fn list(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }

    /// One entry as a string, several as a list.
    pub fn from_vec(mut items: Vec<String>) -> Option<Self> {
        match items.len() {
            0 => None,
            1 => items.pop().map(Self::One),
            _ => Some(Self::Many(items)),
        }
    }
}

fn star() -> String {
    "*".to_owned()
}

fn is_star(s: &str) -> bool {
    s == "*"
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

/// One `[[rule]]`. Every condition is optional; a rule matches when all of
/// its conditions do, and the first matching rule decides (ARCHITECTURE.md
/// §8b, "Policy file").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    /// A name for the rule, shown in prompts and used by
    /// `dispatch approvals rules rm`: lowercase letters, digits, `-` and
    /// `_`. Default: `rule-<position>` (1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Why the rule exists; shown in approval prompts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `any-agent` (or `*`, the default: every caller the rules see),
    /// `agent`, `agent:<session>`, `mcp`, `mcp:<client>`, `agent-cli`, or
    /// `agent-cli:<harness>` (a coding agent running `dispatch`, e.g.
    /// `agent-cli:claude-code`). Kinds and names are labels the client
    /// declares (an MCP client picks its own name; an agent with a shell
    /// can be any kind), not authentication: rules meant to hold for
    /// agents should use `any-agent`.
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub caller: String,
    /// An action id, or a prefix ending in `*` such as `request.*`; `*`
    /// (the default) matches every action.
    #[serde(default = "star", skip_serializing_if = "is_star")]
    pub action: String,
    /// The action's side effect: `read`, `write` or `external`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<EffectMatch>,
    /// Hosts of the request URL: `api.example.com`, `*.example.com`,
    /// `10.0.0.0/8`, `loopback`, `private` or `*`. Only actions that send a
    /// request (`request.send`) have a host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<OneOrMany>,
    /// Environment names, with `*` wildcards (`prod*`), case-insensitive.
    /// In an `allow` rule it only matches when the request's host is known
    /// and comes entirely from that environment's own `[vars]` (e.g. its
    /// `base_url`): not from a request's literal URL, `local.toml` or
    /// workspace vars, and nothing from the caller (an inline URL, `vars`
    /// or `overrides`). An environment vouches for the hosts it defines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<OneOrMany>,
    /// HTTP methods (`POST`), or `read` (GET, HEAD, OPTIONS) and `write`
    /// (every other method).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<OneOrMany>,
    /// `allow`, `ask` or `deny`.
    pub decision: RuleDecision,
    /// For `ask`: whether "Allow for session" is offered (default `true`).
    /// `false` asks every time.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub allow_session: bool,
}

impl PolicyRule {
    /// A rule matching everything with `decision`.
    pub fn new(decision: RuleDecision) -> Self {
        Self {
            id: None,
            note: None,
            caller: star(),
            action: star(),
            effect: None,
            host: None,
            env: None,
            method: None,
            decision,
            allow_session: true,
        }
    }

    /// The conditions in words, e.g. `request.send, method read, host
    /// loopback, private`. `any call` when there are none.
    pub fn conditions(&self) -> String {
        windlass_core::policy::describe(self)
    }
}

/// Why a condition of a rule is invalid (a [`RuleError::Condition`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum ConditionError {
    #[error("invalid host: {0}")]
    Host(#[from] HostPatternError),
    #[error("invalid env {0:?}: environment patterns can't be empty")]
    Env(String),
    #[error("invalid method {0:?}: expected an HTTP method such as POST, or `read` / `write`")]
    Method(String),
    #[error("an empty {0} list matches nothing; leave the key out to match any")]
    EmptyList(&'static str),
}

impl From<ConditionError> for RuleError {
    fn from(e: ConditionError) -> Self {
        Self::Condition(e.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MethodPattern {
    Read,
    Write,
    Exact(String),
}

impl MethodPattern {
    fn matches(&self, method: &str) -> bool {
        match self {
            Self::Read => is_read_method(method),
            Self::Write => !is_read_method(method),
            Self::Exact(m) => m == method,
        }
    }
}

/// GET, HEAD and OPTIONS: methods that don't change anything on a
/// well-behaved server.
pub fn is_read_method(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

impl Rule for PolicyRule {
    type Target = RequestTarget;

    const USER_CLIENTS_REASON: &'static str = "the Dispatcher app and the CLI act for you";
    const LIST_HINT: &'static str = " (`dispatch approvals rules list` shows the ids)";

    fn new(decision: RuleDecision) -> Self {
        Self::new(decision)
    }

    fn head(&self) -> RuleHead<'_> {
        RuleHead {
            id: self.id.as_deref(),
            note: self.note.as_deref(),
            caller: &self.caller,
            action: &self.action,
            effect: self.effect,
            decision: self.decision,
            allow_session: self.allow_session,
        }
    }

    fn set_id(&mut self, id: Option<String>) {
        self.id = id;
    }

    fn set_note(&mut self, note: Option<String>) {
        self.note = note;
    }

    /// Validated host, env, method; checked method, host, env.
    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<RequestTarget>>>, RuleError> {
        let hosts = match &self.host {
            None => None,
            Some(h) => Some(Hosts {
                patterns: non_empty(h, "host")?
                    .iter()
                    .map(|p| p.parse::<HostPattern>())
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(ConditionError::from)?,
                shown: h.list().join(", "),
            }),
        };
        let envs = match &self.env {
            None => None,
            Some(e) => Some(Envs {
                patterns: non_empty(e, "env")?
                    .iter()
                    .map(|p| {
                        let p = p.trim();
                        if p.is_empty() {
                            Err(ConditionError::Env(p.to_owned()))
                        } else {
                            Ok(p.to_ascii_lowercase())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                shown: e.list().join(", "),
            }),
        };
        let methods = match &self.method {
            None => None,
            Some(m) => Some(Methods {
                patterns: non_empty(m, "method")?
                    .iter()
                    .map(|p| parse_method(p))
                    .collect::<Result<Vec<_>, _>>()?,
                shown: m.list().join(", "),
            }),
        };
        let mut out: Vec<Arc<dyn Condition<RequestTarget>>> = Vec::new();
        if let Some(m) = methods {
            out.push(Arc::new(m));
        }
        if let Some(h) = hosts {
            out.push(Arc::new(h));
        }
        if let Some(e) = envs {
            out.push(Arc::new(e));
        }
        Ok(out)
    }

    fn describe_conditions(&self, parts: &mut Vec<String>) {
        if let Some(method) = &self.method {
            parts.push(format!("method {}", method.list().join(", ")));
        }
        if let Some(host) = &self.host {
            parts.push(format!("host {}", host.list().join(", ")));
        }
        if let Some(env) = &self.env {
            parts.push(format!("env {}", env.list().join(", ")));
        }
    }

    fn write_conditions(&self, t: &mut toml_edit::Table) {
        for (key, list) in [
            ("host", &self.host),
            ("env", &self.env),
            ("method", &self.method),
        ] {
            match list {
                None => {}
                Some(OneOrMany::One(s)) => t[key] = toml_edit::value(s.as_str()),
                Some(OneOrMany::Many(v)) => {
                    let mut a = toml_edit::Array::new();
                    for s in v {
                        a.push(s.as_str());
                    }
                    t[key] = toml_edit::value(a);
                }
            }
        }
    }

    /// The first host, else the first environment.
    fn id_subject(&self) -> Option<String> {
        [&self.host, &self.env]
            .into_iter()
            .flatten()
            .map(|l| l.list().first().copied().unwrap_or_default().to_owned())
            .next()
    }
}

/// Every condition needs the request: without one, the action sends none.
fn request<'a>(s: &Subject<'a>) -> Result<&'a RequestTarget, String> {
    s.target
        .ok_or_else(|| format!("{} sends no request", s.action))
}

/// `method = ...`.
#[derive(Debug)]
struct Methods {
    patterns: Vec<MethodPattern>,
    shown: String,
}

impl Condition<RequestTarget> for Methods {
    fn check(&self, s: &Subject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let request = request(s)?;
        if self.patterns.iter().any(|m| m.matches(&request.method)) {
            Ok(())
        } else {
            Err(format!("method {} is not {}", request.method, self.shown))
        }
    }
}

/// `host = ...`.
#[derive(Debug)]
struct Hosts {
    patterns: Vec<HostPattern>,
    shown: String,
}

impl Condition<RequestTarget> for Hosts {
    fn check(&self, s: &Subject<'_>, _rule: &RuleHead<'_>) -> Result<(), String> {
        let request = request(s)?;
        match &request.host {
            None => Err(format!(
                "the host isn't known before sending ({})",
                request.url
            )),
            Some(host) if !self.patterns.iter().any(|p| p.matches(host)) => {
                Err(format!("host {host} is not {}", self.shown))
            }
            Some(_) => Ok(()),
        }
    }
}

/// `env = ...`.
#[derive(Debug)]
struct Envs {
    patterns: Vec<String>,
    shown: String,
}

impl Condition<RequestTarget> for Envs {
    fn check(&self, s: &Subject<'_>, rule: &RuleHead<'_>) -> Result<(), String> {
        let request = request(s)?;
        match &request.environment {
            None => return Err("no environment is selected".to_owned()),
            Some(env) => {
                let lower = env.to_ascii_lowercase();
                if !self.patterns.iter().any(|p| wildcard_matches(p, &lower)) {
                    return Err(format!("environment {env} is not {}", self.shown));
                }
            }
        }
        // An environment vouches only for the hosts its own [vars] define,
        // not for request literals, local or workspace vars, or anything
        // the caller picked; tightening (ask, deny) always applies.
        if rule.decision == RuleDecision::Allow && !request.host_from_environment {
            let host = request.host.as_deref().unwrap_or("(unknown)");
            let why = if request.host_from_caller {
                "was chosen by the caller"
            } else if request.host.is_none() {
                "isn't known before sending"
            } else {
                "doesn't come from the environment's [vars]"
            };
            return Err(format!(
                "environment allow rules don't apply: the host {host} {why}"
            ));
        }
        Ok(())
    }
}

fn non_empty<'a>(list: &'a OneOrMany, key: &'static str) -> Result<Vec<&'a str>, ConditionError> {
    let items = list.list();
    if items.is_empty() {
        return Err(ConditionError::EmptyList(key));
    }
    Ok(items)
}

fn parse_method(p: &str) -> Result<MethodPattern, ConditionError> {
    let t = p.trim();
    match t.to_ascii_lowercase().as_str() {
        "read" => return Ok(MethodPattern::Read),
        "write" => return Ok(MethodPattern::Write),
        _ => {}
    }
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(MethodPattern::Exact(t.to_ascii_uppercase()))
    } else {
        Err(ConditionError::Method(p.to_owned()))
    }
}

/// `MCP client "claude-code"`, `Agent session "s1"`, `Dispatcher window
/// "w1"`: the kernel's labels ([`windlass_core::text::caller_label`]), with
/// Dispatcher's windows and the browser extension by name. Names are the
/// caller's own (an MCP client declares its name), so they are escaped and
/// cut for display.
pub fn caller_label(caller: &Caller) -> String {
    match caller {
        Caller::Ui { client } if client.starts_with(crate::action::BROWSER_EXTENSION_CLIENT) => {
            "Chrome extension".to_owned()
        }
        Caller::Ui { client } => {
            format!(
                "Dispatcher window {:?}",
                super::target::sanitize(client, 60)
            )
        }
        other => windlass_core::text::caller_label(other),
    }
}

pub use windlass_core::text::harness_name;

#[cfg(test)]
mod tests {
    use super::*;
    use windlass_core::policy::{caller_matches, valid_caller_pattern};

    #[test]
    fn any_agent_matches_every_agent_kind_but_never_the_user() {
        let callers = [
            Caller::Agent {
                session: "s".into(),
            },
            Caller::Mcp {
                client: "claude-code".into(),
            },
            Caller::AgentCli {
                harness: "claude-code".into(),
            },
        ];
        assert!(valid_caller_pattern("any-agent"));
        assert!(!valid_caller_pattern("any-agent:x"));
        for caller in &callers {
            assert!(caller_matches("any-agent", caller), "{caller:?}");
        }
        assert!(caller_matches("agent-cli", &callers[2]));
        assert!(!caller_matches("agent-cli", &callers[1]));
        assert!(!caller_matches("mcp:claude-code", &callers[2]));
        assert!(!caller_matches(
            "any-agent",
            &Caller::Cli { client: "c".into() }
        ));
    }

    #[test]
    fn wildcards() {
        assert!(wildcard_matches("prod*", "production"));
        assert!(wildcard_matches("*-prod", "eu-prod"));
        assert!(wildcard_matches("*prod*", "eu-prod-2"));
        assert!(wildcard_matches("dev", "dev"));
        assert!(!wildcard_matches("dev", "devel"));
        assert!(!wildcard_matches("prod*", "preprod"));
        assert!(wildcard_matches("*", ""));
    }

    #[test]
    fn methods() {
        assert_eq!(
            parse_method("post"),
            Ok(MethodPattern::Exact("POST".into()))
        );
        assert_eq!(parse_method("READ"), Ok(MethodPattern::Read));
        assert!(parse_method("PO ST").is_err());
        assert!(MethodPattern::Write.matches("DELETE"));
        assert!(!MethodPattern::Write.matches("GET"));
        assert!(MethodPattern::Read.matches("OPTIONS"));
    }
}
