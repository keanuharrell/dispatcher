//! Rules: what every `[[rule]]` has (id, note, caller, action, effect,
//! decision, `allow_session`), the [`Rule`] trait a product's rule type
//! implements to add its own conditions, and [`CompiledRule`], a rule ready
//! to match.

use std::fmt;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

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
    /// Whether `effect` is this one.
    pub fn matches(self, effect: SideEffect) -> bool {
        matches!(
            (self, effect),
            (Self::Read, SideEffect::Read)
                | (Self::Write, SideEffect::Write)
                | (Self::External, SideEffect::External)
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::External => "external",
        }
    }
}

impl From<EffectMatch> for SideEffect {
    fn from(effect: EffectMatch) -> Self {
        match effect {
            EffectMatch::Read => Self::Read,
            EffectMatch::Write => Self::Write,
            EffectMatch::External => Self::External,
        }
    }
}

/// A condition key's value: a string or a list of strings (`tags =
/// "prod"` or `tags = ["prod", "eu"]`).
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

    /// One entry as a string, several as a list, none as `None`.
    pub fn from_vec(mut items: Vec<String>) -> Option<Self> {
        match items.len() {
            0 => None,
            1 => items.pop().map(Self::One),
            _ => Some(Self::Many(items)),
        }
    }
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
    #[error("allow_session = false only makes sense with decision = \"ask\"")]
    AllowSession,
    /// A product condition is invalid; the text says why.
    #[error("{0}")]
    Condition(String),
}

/// What every rule has, whatever product it belongs to: the part the
/// kernel matches itself. A product's rule type lends it out through
/// [`Rule::head`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleHead<'a> {
    /// The rule's own id, if it has one.
    pub id: Option<&'a str>,
    /// Why the rule exists; shown in prompts.
    pub note: Option<&'a str>,
    /// A caller pattern ([`caller_matches`]); `*` matches every caller the
    /// rules see.
    pub caller: &'a str,
    /// An action id, or a prefix ending in `*`.
    pub action: &'a str,
    /// The action's side effect.
    pub effect: Option<EffectMatch>,
    pub decision: RuleDecision,
    /// For `ask`: whether "Allow for session" is offered.
    pub allow_session: bool,
}

/// What a rule is matched against: who calls which action, how far its
/// effects reach, and the product's resolved target (`None` when the
/// action has none, or it couldn't be worked out).
#[derive(Debug)]
pub struct Subject<'a, T: ?Sized> {
    pub caller: &'a Caller,
    pub action: &'a str,
    /// The effect the rules see (`effect = "read"`): the stronger of the
    /// action's declared side effect and the one its resolved target
    /// reports ([`ApprovalTarget::with_effect`](crate::action::ApprovalTarget::with_effect)).
    pub effect: SideEffect,
    pub target: Option<&'a T>,
}

impl<T: ?Sized> Clone for Subject<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized> Copy for Subject<'_, T> {}

/// One of a product's rule conditions, compiled: `tags = ["prod"]` or
/// `folder = "drafts/*"`, matched against the resolved target.
///
/// A condition is declared once: its key is a field of the rule type
/// (serde reads and writes it), and this type matches it
/// ([`check`](Self::check)), says it in words ([`describe`](Self::describe))
/// and, when its match carries facts the rule's note can't know, explains
/// it ([`explain`](Self::explain)).
pub trait Condition<T: ?Sized>: Send + Sync + fmt::Debug {
    /// `Ok(())` when `subject` matches, else why not, in words (shown in
    /// `policy.test`-style traces). `rule` is the rule it belongs to (some
    /// conditions apply only to some decisions).
    fn check(&self, subject: &Subject<'_, T>, rule: &RuleHead<'_>) -> Result<(), String>;

    /// The condition in words, as rule listings show it (`tagged prod`).
    fn describe(&self) -> String;

    /// Why this call matched, when the deciding rule's reason should be
    /// about the call rather than the rule's note: which workspace isn't
    /// approved and how to approve it, say. Asked only of the rule that
    /// decides, after it matched; the first condition that explains wins
    /// over the note. `None` (the default) keeps the note.
    fn explain(&self, _subject: &Subject<'_, T>, _rule: &RuleHead<'_>) -> Option<String> {
        None
    }
}

/// The kernel's fields of a rule type: what [`policy_rule!`](crate::policy_rule)
/// generates, or what a product writes by hand when its fields need their
/// own documentation.
pub trait RuleFields {
    /// A rule matching everything with `decision`.
    fn new(decision: RuleDecision) -> Self;

    /// The kernel's fields.
    fn head(&self) -> RuleHead<'_>;

    fn set_id(&mut self, id: Option<String>);

    fn set_note(&mut self, note: Option<String>);
}

/// A product's `[[rule]]`: the kernel's fields ([`RuleFields`]) plus the
/// product's own conditions. The product owns the type, and with it the
/// file format and its schema; the kernel parses files of it, matches it,
/// explains it and edits files of it.
///
/// Conditions plug in through [`conditions`](Self::conditions): each key a
/// product supports (an environment, a connection, a tag) becomes a
/// [`Condition`] over [`Target`](Self::Target), which also describes it.
/// The keys are written back to files from the type's `Serialize`
/// ([`write_conditions`](Self::write_conditions)).
///
/// [`policy_rule!`](crate::policy_rule) declares the type with the kernel's
/// fields, so a product writes only its conditions:
///
/// ```
/// use std::sync::Arc;
/// use windlass_core::policy::{Condition, Rule, RuleError, RuleHead, Subject};
///
/// pub struct Note { pub tags: Vec<String> }
///
/// windlass_core::policy_rule! {
///     /// One `[[rule]]` of the notes policy.
///     pub struct NoteRule {
///         /// Any of these tags on the note.
///         #[serde(default, skip_serializing_if = "Option::is_none")]
///         pub tags: Option<Vec<String>>,
///     }
/// }
///
/// #[derive(Debug)]
/// struct Tags(Vec<String>);
///
/// impl Condition<Note> for Tags {
///     fn check(&self, s: &Subject<'_, Note>, _: &RuleHead<'_>) -> Result<(), String> {
///         let note = s.target.ok_or("the call names no note")?;
///         if note.tags.iter().any(|t| self.0.contains(t)) {
///             Ok(())
///         } else {
///             Err(format!("the note is not tagged {}", self.0.join(", ")))
///         }
///     }
///     fn describe(&self) -> String {
///         format!("tagged {}", self.0.join(", "))
///     }
/// }
///
/// impl Rule for NoteRule {
///     type Target = Note;
///     const USER_CLIENTS_REASON: &'static str = "your own commands act for you";
///     const LIST_HINT: &'static str = "";
///
///     fn conditions(&self) -> Result<Vec<Arc<dyn Condition<Note>>>, RuleError> {
///         Ok(self.tags.iter().map(|t| Arc::new(Tags(t.clone())) as _).collect())
///     }
/// }
/// ```
pub trait Rule:
    RuleFields
    + Clone
    + fmt::Debug
    + PartialEq
    + Eq
    + Serialize
    + DeserializeOwned
    + Send
    + Sync
    + 'static
{
    /// What the product's conditions match: its resolved target.
    type Target: ?Sized + 'static;

    /// The reason given when the user's own clients (the app, the CLI)
    /// run something: they act for the user, so no rule applies.
    const USER_CLIENTS_REASON: &'static str;

    /// Appended to "no rule with id ... in the policy file": how to see the
    /// ids, e.g. ` (`notes rules list` shows the ids)`.
    const LIST_HINT: &'static str;

    /// The product's conditions, validated, in the order they are checked.
    /// An invalid one is a [`RuleError::Condition`].
    fn conditions(&self) -> Result<Vec<Arc<dyn Condition<Self::Target>>>, RuleError>;

    /// The product's conditions in words, appended after the caller, the
    /// action and the effect (`tagged prod`). By default each condition's
    /// [`describe`](Condition::describe), in order (nothing for a rule whose
    /// conditions are invalid).
    fn describe_conditions(&self, parts: &mut Vec<String>) {
        if let Ok(conditions) = self.conditions() {
            parts.extend(conditions.iter().map(|c| c.describe()));
        }
    }

    /// Writes the product's keys into a new `[[rule]]` table, between
    /// `effect` and `decision`. By default every key the rule serializes
    /// to that isn't one of the kernel's, in field order.
    fn write_conditions(&self, table: &mut toml_edit::Table) {
        super::file::write_product_keys(self, table);
    }

    /// What a made-up id names before the action and the caller (`allow-<subject>`):
    /// the first value of the product's most telling condition, if any.
    fn id_subject(&self) -> Option<String> {
        None
    }
}

/// The conditions of `rule` in words, e.g. `note.delete, tagged prod`.
/// `any call` when there are none.
pub fn describe<R: Rule>(rule: &R) -> String {
    let mut parts = head_parts(&rule.head());
    rule.describe_conditions(&mut parts);
    join_parts(parts)
}

fn head_parts(head: &RuleHead<'_>) -> Vec<String> {
    let mut parts = Vec::new();
    if head.caller != "*" {
        parts.push(format!("caller {}", head.caller));
    }
    if head.action != "*" {
        parts.push(head.action.to_owned());
    }
    if let Some(effect) = head.effect {
        parts.push(format!("{} actions", effect.as_str()));
    }
    parts
}

fn join_parts(parts: Vec<String>) -> String {
    if parts.is_empty() {
        "any call".to_owned()
    } else {
        parts.join(", ")
    }
}

/// A validated rule, ready to match.
pub struct CompiledRule<R: Rule> {
    rule: R,
    source: RuleSource,
    /// The rule's id, or the default id.
    id: String,
    conditions: Vec<Arc<dyn Condition<R::Target>>>,
}

impl<R: Rule> Clone for CompiledRule<R> {
    fn clone(&self) -> Self {
        Self {
            rule: self.rule.clone(),
            source: self.source,
            id: self.id.clone(),
            conditions: self.conditions.clone(),
        }
    }
}

impl<R: Rule> fmt::Debug for CompiledRule<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompiledRule")
            .field("rule", &self.rule)
            .field("source", &self.source)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// Equal when the rule, its source and its id are (the conditions are
/// compiled from the rule).
impl<R: Rule> PartialEq for CompiledRule<R> {
    fn eq(&self, other: &Self) -> bool {
        self.rule == other.rule && self.source == other.source && self.id == other.id
    }
}

impl<R: Rule> Eq for CompiledRule<R> {}

impl<R: Rule> CompiledRule<R> {
    /// Validates `rule`: the caller pattern, the action pattern, the id,
    /// `allow_session`, then the product's conditions. `position` is
    /// 1-based (for the default id, `rule-<position>`).
    pub fn compile(rule: R, source: RuleSource, position: usize) -> Result<Self, RuleError> {
        let head = rule.head();
        if !valid_caller_pattern(head.caller) {
            return Err(RuleError::Caller(head.caller.to_owned()));
        }
        if head.action.is_empty() {
            return Err(RuleError::EmptyAction);
        }
        if let Some(id) = head.id
            && !valid_id(id)
        {
            return Err(RuleError::Id(id.to_owned()));
        }
        if !head.allow_session && head.decision != RuleDecision::Ask {
            return Err(RuleError::AllowSession);
        }
        let conditions = rule.conditions()?;
        let id = head
            .id
            .map_or_else(|| format!("rule-{position}"), str::to_owned);
        Ok(Self {
            rule,
            source,
            id,
            conditions,
        })
    }

    /// `<source>:<id>`, e.g. `user:prod-writes` or `builtin:reads`.
    pub fn reference(&self) -> String {
        format!("{}:{}", self.source.as_str(), self.id)
    }

    pub fn rule(&self) -> &R {
        &self.rule
    }

    pub fn source(&self) -> RuleSource {
        self.source
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn decision(&self) -> RuleDecision {
        self.rule.head().decision
    }

    /// `Ok(())` when every condition matches, else why not (for
    /// `policy.test`-style traces). The caller, the action and the effect
    /// first, then the product's conditions in order.
    pub fn check(&self, s: &Subject<'_, R::Target>) -> Result<(), String> {
        let head = self.rule.head();
        if !caller_matches(head.caller, s.caller) {
            return Err(format!(
                "caller is {}, not {}",
                caller_text(s.caller),
                head.caller
            ));
        }
        if !glob_matches(head.action, s.action) {
            return Err(format!("action is {}, not {}", s.action, head.action));
        }
        if let Some(effect) = head.effect
            && !effect.matches(s.effect)
        {
            return Err(format!("{} is not a {} action", s.action, effect.as_str()));
        }
        for condition in &self.conditions {
            condition.check(s, &head)?;
        }
        Ok(())
    }

    /// Why `s` matched, if one of the conditions explains it
    /// ([`Condition::explain`]). Call it after [`check`](Self::check)
    /// matched.
    pub fn explain(&self, s: &Subject<'_, R::Target>) -> Option<String> {
        let head = self.rule.head();
        self.conditions.iter().find_map(|c| c.explain(s, &head))
    }

    /// The rule's conditions in words ([`describe`]).
    pub fn describe(&self) -> String {
        describe(&self.rule)
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `*` anywhere in `pattern` matches any run of characters.
pub fn wildcard_matches(pattern: &str, text: &str) -> bool {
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
/// shell can be any of them (the app's MCP server over stdio makes it
/// `mcp:<any name>`), so rules that must hold for agents use this rather
/// than one kind or name.
pub const ANY_AGENT: &str = "any-agent";

/// Whether `pattern` is a valid caller pattern: `*`, `any-agent`, `agent`,
/// `mcp`, `agent-cli`, or one of the last three with `:<name>`.
pub fn valid_caller_pattern(pattern: &str) -> bool {
    match pattern.split_once(':') {
        None => matches!(pattern, "*" | ANY_AGENT | "agent" | "mcp" | AGENT_CLI),
        Some((kind, name)) => matches!(kind, "agent" | "mcp" | AGENT_CLI) && !name.is_empty(),
    }
}

/// Whether caller pattern `pattern` matches `caller`. Only agents and MCP
/// clients are matched; the user's own clients never reach the rules.
pub fn caller_matches(pattern: &str, caller: &Caller) -> bool {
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

/// `mcp:claude-code`, `agent:s1`, `ui:window`, `cli:notes`,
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
}
