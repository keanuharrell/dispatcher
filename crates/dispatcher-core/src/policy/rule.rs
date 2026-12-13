//! [`PolicyRule`]: one `[[rule]]` of a policy file, and its compiled,
//! matchable form.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::host::{HostPattern, HostPatternError};
use super::target::RequestTarget;
use crate::action::{Caller, SideEffect, glob_matches};

/// What a rule decides. Ordered from loosest to strictest, so the stricter
/// of two decisions is their `max`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RuleDecision {
    Allow,
    Ask,
    Deny,
}

impl RuleDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

impl fmt::Display for RuleDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A rule's `effect` condition: the action's declared side effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EffectMatch {
    Read,
    Write,
    External,
}

impl EffectMatch {
    fn matches(self, effect: SideEffect) -> bool {
        matches!(
            (self, effect),
            (Self::Read, SideEffect::Read)
                | (Self::Write, SideEffect::Write)
                | (Self::External, SideEffect::External)
        )
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::External => "external",
        }
    }
}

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

    /// The conditions in words, e.g. `request.send to loopback, private in
    /// env dev`. `any call` when there are none.
    pub fn conditions(&self) -> String {
        let mut parts = Vec::new();
        if self.caller != "*" {
            parts.push(format!("caller {}", self.caller));
        }
        if self.action != "*" {
            parts.push(self.action.clone());
        }
        if let Some(effect) = self.effect {
            parts.push(format!("{} actions", effect.as_str()));
        }
        if let Some(method) = &self.method {
            parts.push(format!("method {}", method.list().join(", ")));
        }
        if let Some(host) = &self.host {
            parts.push(format!("host {}", host.list().join(", ")));
        }
        if let Some(env) = &self.env {
            parts.push(format!("env {}", env.list().join(", ")));
        }
        if parts.is_empty() {
            "any call".to_owned()
        } else {
            parts.join(", ")
        }
    }
}

/// Why a rule is invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleError {
    #[error(
        "invalid caller {0:?}: expected any-agent, agent, agent:<session>, mcp, mcp:<client>, \
         agent-cli, agent-cli:<harness> or *"
    )]
    Caller(String),
    #[error("the action pattern is empty")]
    EmptyAction,
    #[error("invalid id {0:?}: use lowercase letters, digits, `-` and `_`")]
    Id(String),
    #[error("invalid host: {0}")]
    Host(#[from] HostPatternError),
    #[error("invalid env {0:?}: environment patterns can't be empty")]
    Env(String),
    #[error("invalid method {0:?}: expected an HTTP method such as POST, or `read` / `write`")]
    Method(String),
    #[error("an empty {0} list matches nothing; leave the key out to match any")]
    EmptyList(&'static str),
    #[error("allow_session = false only makes sense with decision = \"ask\"")]
    AllowSession,
}

/// Where a rule comes from, in evaluation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleSource {
    /// Built in and checked first; no file can change it (`approval.*`,
    /// `secret.*` writes, `policy.add` / `policy.remove` are denied to agents).
    Fixed,
    /// The workspace's policy file; can only make a decision stricter.
    Workspace,
    /// The user's `policy.toml`.
    User,
    /// The defaults, checked after the user's rules.
    Builtin,
}

impl RuleSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fixed => "fixed",
            Self::Workspace => "workspace",
            Self::User => "user",
            Self::Builtin => "builtin",
        }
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

/// What a rule is matched against.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    pub caller: &'a Caller,
    pub action: &'a str,
    pub effect: SideEffect,
    /// The resolved request, for actions that send one.
    pub request: Option<&'a RequestTarget>,
}

/// A validated rule, ready to match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledRule {
    pub(crate) rule: PolicyRule,
    pub(crate) source: RuleSource,
    /// `rule.id`, or the default id.
    pub(crate) id: String,
    hosts: Option<Vec<HostPattern>>,
    envs: Option<Vec<String>>,
    methods: Option<Vec<MethodPattern>>,
}

impl CompiledRule {
    /// Validates `rule`. `position` is 1-based (for the default id).
    pub fn compile(
        rule: PolicyRule,
        source: RuleSource,
        position: usize,
    ) -> Result<Self, RuleError> {
        if !valid_caller_pattern(&rule.caller) {
            return Err(RuleError::Caller(rule.caller));
        }
        if rule.action.is_empty() {
            return Err(RuleError::EmptyAction);
        }
        if let Some(id) = &rule.id
            && !valid_id(id)
        {
            return Err(RuleError::Id(id.clone()));
        }
        if !rule.allow_session && rule.decision != RuleDecision::Ask {
            return Err(RuleError::AllowSession);
        }
        let hosts = match &rule.host {
            None => None,
            Some(h) => Some(
                non_empty(h, "host")?
                    .iter()
                    .map(|p| p.parse::<HostPattern>())
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        };
        let envs = match &rule.env {
            None => None,
            Some(e) => Some(
                non_empty(e, "env")?
                    .iter()
                    .map(|p| {
                        let p = p.trim();
                        if p.is_empty() {
                            Err(RuleError::Env(p.to_owned()))
                        } else {
                            Ok(p.to_ascii_lowercase())
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        };
        let methods = match &rule.method {
            None => None,
            Some(m) => Some(
                non_empty(m, "method")?
                    .iter()
                    .map(|p| parse_method(p))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        };
        let id = rule
            .id
            .clone()
            .unwrap_or_else(|| format!("rule-{position}"));
        Ok(Self {
            rule,
            source,
            id,
            hosts,
            envs,
            methods,
        })
    }

    /// `<source>:<id>`, e.g. `user:prod-writes` or `builtin:local-hosts`.
    pub fn reference(&self) -> String {
        format!("{}:{}", self.source.as_str(), self.id)
    }

    pub fn rule(&self) -> &PolicyRule {
        &self.rule
    }

    pub fn source(&self) -> RuleSource {
        self.source
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// `Ok(())` when every condition matches, else why not (for
    /// `policy.test`'s trace).
    pub fn check(&self, s: &Subject<'_>) -> Result<(), String> {
        if !caller_matches(&self.rule.caller, s.caller) {
            return Err(format!(
                "caller is {}, not {}",
                caller_text(s.caller),
                self.rule.caller
            ));
        }
        if !glob_matches(&self.rule.action, s.action) {
            return Err(format!("action is {}, not {}", s.action, self.rule.action));
        }
        if let Some(effect) = self.rule.effect
            && !effect.matches(s.effect)
        {
            return Err(format!("{} is not a {} action", s.action, effect.as_str()));
        }
        let needs_request = self.hosts.is_some() || self.envs.is_some() || self.methods.is_some();
        let Some(request) = s.request.filter(|_| needs_request) else {
            if needs_request {
                return Err(format!("{} sends no request", s.action));
            }
            return Ok(());
        };
        if let Some(methods) = &self.methods
            && !methods.iter().any(|m| m.matches(&request.method))
        {
            return Err(format!(
                "method {} is not {}",
                request.method,
                self.rule
                    .method
                    .as_ref()
                    .map(|m| m.list().join(", "))
                    .unwrap_or_default()
            ));
        }
        if let Some(hosts) = &self.hosts {
            let list = || {
                self.rule
                    .host
                    .as_ref()
                    .map(|h| h.list().join(", "))
                    .unwrap_or_default()
            };
            match &request.host {
                None => {
                    return Err(format!(
                        "the host isn't known before sending ({})",
                        request.url
                    ));
                }
                Some(host) if !hosts.iter().any(|p| p.matches(host)) => {
                    return Err(format!("host {host} is not {}", list()));
                }
                Some(_) => {}
            }
        }
        if let Some(envs) = &self.envs {
            let list = || {
                self.rule
                    .env
                    .as_ref()
                    .map(|e| e.list().join(", "))
                    .unwrap_or_default()
            };
            match &request.environment {
                None => return Err("no environment is selected".to_owned()),
                Some(env) => {
                    let lower = env.to_ascii_lowercase();
                    if !envs.iter().any(|p| wildcard_matches(p, &lower)) {
                        return Err(format!("environment {env} is not {}", list()));
                    }
                }
            }
            // An environment vouches only for the hosts its own [vars]
            // define, not for request literals, local or workspace vars, or
            // anything the caller picked; tightening (ask, deny) always
            // applies.
            if self.rule.decision == RuleDecision::Allow && !request.host_from_environment {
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
        }
        Ok(())
    }
}

fn non_empty<'a>(list: &'a OneOrMany, key: &'static str) -> Result<Vec<&'a str>, RuleError> {
    let items = list.list();
    if items.is_empty() {
        return Err(RuleError::EmptyList(key));
    }
    Ok(items)
}

fn parse_method(p: &str) -> Result<MethodPattern, RuleError> {
    let t = p.trim();
    match t.to_ascii_lowercase().as_str() {
        "read" => return Ok(MethodPattern::Read),
        "write" => return Ok(MethodPattern::Write),
        _ => {}
    }
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(MethodPattern::Exact(t.to_ascii_uppercase()))
    } else {
        Err(RuleError::Method(p.to_owned()))
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `*` anywhere in `pattern` matches any run of characters.
pub(crate) fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

/// The caller kind of agent-driven CLI calls in rules and texts
/// (`agent-cli:claude-code`).
pub const AGENT_CLI: &str = "agent-cli";

/// Every caller the rules see: the built-in agent, MCP clients and
/// agent-driven CLI calls. The same as `*`, spelled out: an agent with a
/// shell can be any of them (`dispatch mcp` over stdio makes it
/// `mcp:<any name>`), so rules that must hold for agents use this rather
/// than one kind or name.
pub const ANY_AGENT: &str = "any-agent";

pub(crate) fn valid_caller_pattern(pattern: &str) -> bool {
    match pattern.split_once(':') {
        None => matches!(pattern, "*" | ANY_AGENT | "agent" | "mcp" | AGENT_CLI),
        Some((kind, name)) => matches!(kind, "agent" | "mcp" | AGENT_CLI) && !name.is_empty(),
    }
}

/// Whether caller pattern `pattern` matches `caller`. Only agents and MCP
/// clients are matched; the user's own clients never reach the rules.
pub(crate) fn caller_matches(pattern: &str, caller: &Caller) -> bool {
    let (kind, name) = match caller {
        Caller::Agent { session } => ("agent", session),
        Caller::Mcp { client } => ("mcp", client),
        Caller::AgentCli { harness } => (AGENT_CLI, harness),
        Caller::Ui { .. } | Caller::Cli { .. } => return false,
    };
    match pattern.split_once(':') {
        None => pattern == "*" || pattern == ANY_AGENT || pattern == kind,
        Some((k, n)) => k == kind && n == name,
    }
}

/// `mcp:claude-code`, `agent:s1`, `ui:window`, `cli:dispatch`,
/// `agent-cli:codex`.
pub fn caller_text(caller: &Caller) -> String {
    match caller {
        Caller::Agent { session } => format!("agent:{session}"),
        Caller::Mcp { client } => format!("mcp:{client}"),
        Caller::Ui { client } => format!("ui:{client}"),
        Caller::Cli { client } => format!("cli:{client}"),
        Caller::AgentCli { harness } => format!("{AGENT_CLI}:{harness}"),
    }
}

/// `MCP client "claude-code"`, `Agent session "s1"`. Names are the
/// caller's own (an MCP client declares its name), so they are escaped and
/// cut for display.
pub fn caller_label(caller: &Caller) -> String {
    let clean = |s: &str| super::target::sanitize(s, 60);
    match caller {
        Caller::Agent { session } => format!("Agent session {:?}", clean(session)),
        Caller::Mcp { client } => format!("MCP client {:?}", clean(client)),
        Caller::Ui { client } if client.starts_with(crate::action::BROWSER_EXTENSION_CLIENT) => {
            "Chrome extension".to_owned()
        }
        Caller::Ui { client } => format!("Dispatcher window {:?}", clean(client)),
        Caller::Cli { client } => format!("CLI {:?}", clean(client)),
        Caller::AgentCli { harness } => format!("{} (via the CLI)", harness_name(harness)),
    }
}

/// A harness id as people call it: `claude-code` is `Claude Code`. Ids
/// we don't know are shown escaped and cut, in quotes.
pub fn harness_name(harness: &str) -> String {
    match harness {
        "claude-code" => "Claude Code".to_owned(),
        "codex" => "Codex".to_owned(),
        "grok" => "Grok Build".to_owned(),
        "cursor" => "Cursor".to_owned(),
        "gemini-cli" => "Gemini CLI".to_owned(),
        "copilot" => "GitHub Copilot".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        "amp" => "Amp".to_owned(),
        "goose" => "Goose".to_owned(),
        "agent" => "A coding agent".to_owned(),
        other => format!("Agent {:?}", super::target::sanitize(other, 40)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
