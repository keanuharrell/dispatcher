//! The approval rule engine: who may run what without asking.
//!
//! Rules match an invocation's caller (kind and name), its action (an id
//! or a `prefix*` glob), its side effect and, through conditions the
//! product plugs in ([`Rule`], [`Condition`]), its resolved target. Each
//! decides `allow`, `ask` or `deny`. Rules are checked in a fixed order
//! and **the first rule that matches decides**:
//!
//! 1. [`RuleSource::Fixed`]: the product's rules no file can change
//!    (approvals, secret writes and rule changes are the user's alone).
//! 2. [`RuleSource::User`]: the user's policy file, top to bottom.
//! 3. [`RuleSource::Builtin`]: the product's defaults, ending with a rule
//!    that matches everything.
//!
//! A workspace's committed policy file is evaluated on its own (first
//! match wins there too) and can only make the result stricter: the final
//! decision is the stricter of the two (`deny` > `ask` > `allow`).
//!
//! The user's own clients (the app's windows, its CLI) act for the user:
//! no rule applies to them.
//!
//! [`PolicyEngine`] holds the rules, reloads the files when they change,
//! and explains its decisions ([`PolicyEngine::explain`]: every rule
//! checked and why it didn't match). [`EnginePolicy`] makes it the
//! registry's [`ApprovalPolicy`](crate::action::ApprovalPolicy), with the
//! product's target resolution and its words ([`PolicyHooks`]), and
//! [`register_policy_actions`] adds `policy.rules` and `policy.test`.
//!
//! A product writes only its domain: the rule type
//! ([`policy_rule!`](crate::policy_rule) plus its [`Condition`]s), its
//! target and resolver, its rules as TOML, and the hooks it wants.

pub mod actions;
mod adapter;
mod file;
mod macros;
mod rule;

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub use actions::register_policy_actions;
pub use adapter::{Call, DefaultHooks, EnginePolicy, PolicyHooks, Verdict};
pub use file::{
    KERNEL_KEYS, PolicyFile, PolicyFileError, PolicySettings, RuleNotFound, add_rule, compile_all,
    parse_duration, remove_rule,
};
#[doc(hidden)]
pub use macros::serde_defaults;
pub use rule::{
    AGENT_CLI, ANY_AGENT, CompiledRule, Condition, EffectMatch, OneOrMany, Rule, RuleDecision,
    RuleError, RuleFields, RuleHead, RuleSource, Subject, caller_matches, caller_text, describe,
    valid_caller_pattern, wildcard_matches,
};

use crate::action::{Caller, SideEffect};

/// What the policy decided, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Evaluation {
    pub decision: RuleDecision,
    /// The deciding rule, `<source>:<id>` (e.g. `user:prod-writes`,
    /// `builtin:ask`).
    pub rule: String,
    pub source: RuleSource,
    /// Why, in words: the rule's `note`, or its conditions.
    pub reason: String,
    /// For `ask`: whether "Allow for session" is offered.
    pub allow_session: bool,
}

impl Evaluation {
    /// The evaluation `rule` makes when it decides.
    pub fn of<R: Rule>(rule: &CompiledRule<R>) -> Self {
        let head = rule.rule().head();
        let reason = match head.note {
            Some(note) => note.to_owned(),
            None => format!("{} → {}", describe(rule.rule()), head.decision),
        };
        Self {
            decision: head.decision,
            rule: rule.reference(),
            source: rule.source(),
            reason,
            allow_session: head.allow_session,
        }
    }
}

/// One rule considered by [`PolicyEngine::explain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
// The schema text predates the move into the kernel; published schemas keep it.
#[schemars(description = "One rule considered by [`PolicyService::explain`].")]
pub struct TraceStep {
    /// `<source>:<id>`.
    pub rule: String,
    pub decision: RuleDecision,
    pub matched: bool,
    /// Why it didn't match; empty when it did.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why_not: String,
}

/// [`Evaluation`] plus every rule that was checked, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Explanation {
    pub evaluation: Evaluation,
    pub trace: Vec<TraceStep>,
}

/// A loaded file and how to tell it changed.
struct Loaded<R: Rule> {
    /// Whether `stamp` was taken (a missing file has no stamp).
    checked: bool,
    stamp: Option<(SystemTime, u64)>,
    file: PolicyFile<R>,
    error: Option<String>,
}

impl<R: Rule> Default for Loaded<R> {
    fn default() -> Self {
        Self {
            checked: false,
            stamp: None,
            file: PolicyFile::default(),
            error: None,
        }
    }
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section is a load or a lookup; nothing is left half-done.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The rules: the product's fixed and built-in ones, the user's file
/// (reloaded when it changes) and workspace files (each reloaded when it
/// changes). Share it (`Arc<PolicyEngine<R>>`) between the policy and the
/// actions that list, test and edit the rules.
pub struct PolicyEngine<R: Rule> {
    fixed: Arc<[CompiledRule<R>]>,
    builtin: Arc<[CompiledRule<R>]>,
    user_path: Option<PathBuf>,
    user: Mutex<Loaded<R>>,
    workspace: Mutex<HashMap<PathBuf, Loaded<R>>>,
}

impl<R: Rule> fmt::Debug for PolicyEngine<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PolicyEngine")
            .field("user_path", &self.user_path)
            .field("fixed", &self.fixed.len())
            .field("builtin", &self.builtin.len())
            .finish_non_exhaustive()
    }
}

impl<R: Rule> PolicyEngine<R> {
    /// The product's `fixed` rules (checked first) and `builtin` defaults
    /// (checked after the user's rules; end them with a rule that matches
    /// everything), and no user rules.
    pub fn new(
        fixed: impl Into<Arc<[CompiledRule<R>]>>,
        builtin: impl Into<Arc<[CompiledRule<R>]>>,
    ) -> Self {
        Self {
            fixed: fixed.into(),
            builtin: builtin.into(),
            user_path: None,
            user: Mutex::new(Loaded::default()),
            workspace: Mutex::new(HashMap::new()),
        }
    }

    /// The product's fixed and built-in rules from the TOML texts it ships
    /// (`include_str!("fixed.toml")`). A text that doesn't parse gives no
    /// rules of its tier, so the product's tests should parse both
    /// ([`PolicyFile::parse`]): with no built-in rules, agents' calls ask.
    pub fn from_rule_files(fixed: &str, builtin: &str) -> Self {
        let rules = |text: &str, source| {
            PolicyFile::<R>::parse(text, source)
                .map(|f| f.rules)
                .unwrap_or_default()
        };
        Self::new(
            rules(fixed, RuleSource::Fixed),
            rules(builtin, RuleSource::Builtin),
        )
    }

    fn with_user(mut self, loaded: Loaded<R>, path: Option<PathBuf>) -> Self {
        self.user = Mutex::new(loaded);
        self.user_path = path;
        self
    }

    /// `rules` as the user's (checked before the built-in ones), with no
    /// file.
    pub fn with_rules(self, rules: Vec<R>) -> Result<Self, PolicyFileError> {
        let file = PolicyFile {
            settings: PolicySettings::default(),
            rules: compile_all(rules, RuleSource::User)?,
        };
        Ok(self.with_user(
            Loaded {
                file,
                ..Loaded::default()
            },
            None,
        ))
    }

    /// The rules and settings of a policy file's text, with no file.
    pub fn with_toml(self, text: &str) -> Result<Self, PolicyFileError> {
        let file = PolicyFile::parse(text, RuleSource::User)?;
        Ok(self.with_user(
            Loaded {
                file,
                ..Loaded::default()
            },
            None,
        ))
    }

    /// The user's policy file at `path`, read now and again whenever it
    /// changes. A missing file means no user rules. A file that doesn't
    /// parse keeps the last good rules (none at first) and reports the
    /// error in [`load_error`](Self::load_error).
    pub fn with_file(self, path: impl Into<PathBuf>) -> Self {
        let this = self.with_user(Loaded::default(), Some(path.into()));
        this.refresh_user();
        this
    }

    /// Like [`with_file`](Self::with_file), but fails on a file that can't
    /// be read or parsed.
    pub fn with_loaded_file(self, path: impl Into<PathBuf>) -> Result<Self, PolicyFileError> {
        let path = path.into();
        let file = PolicyFile::load(&path, RuleSource::User)?;
        let loaded = Loaded {
            checked: true,
            stamp: stamp(&path),
            file,
            error: None,
        };
        Ok(self.with_user(loaded, Some(path)))
    }

    /// The user's policy file, if this engine has one.
    pub fn path(&self) -> Option<&Path> {
        self.user_path.as_deref()
    }

    fn refresh_user(&self) {
        let Some(path) = &self.user_path else {
            return;
        };
        let now = stamp(path);
        let mut user = lock(&self.user);
        if user.checked && user.stamp == now {
            return;
        }
        user.checked = true;
        match PolicyFile::load(path, RuleSource::User) {
            Ok(file) => {
                user.file = file;
                user.error = None;
            }
            Err(e) => user.error = Some(e.to_string()),
        }
        user.stamp = now;
    }

    /// Why the user's file was last refused, if it was (its previous rules
    /// still apply).
    pub fn load_error(&self) -> Option<String> {
        self.refresh_user();
        lock(&self.user).error.clone()
    }

    /// `[approvals]` of the user's file.
    pub fn settings(&self) -> PolicySettings {
        self.refresh_user();
        lock(&self.user).file.settings
    }

    /// The user's rules, in order.
    pub fn user_rules(&self) -> Vec<CompiledRule<R>> {
        self.refresh_user();
        lock(&self.user).file.rules.clone()
    }

    /// The rules checked before everything else.
    pub fn fixed_rules(&self) -> &[CompiledRule<R>] {
        &self.fixed
    }

    /// The defaults, checked after the user's rules.
    pub fn builtin_rules(&self) -> &[CompiledRule<R>] {
        &self.builtin
    }

    /// The rules of the workspace policy file at `path`. A file that
    /// doesn't parse becomes one rule asking for everything, since the
    /// workspace meant to tighten something.
    pub fn workspace_rules(&self, path: &Path) -> Vec<CompiledRule<R>> {
        let now = stamp(path);
        let mut cache = lock(&self.workspace);
        let entry = cache.entry(path.to_owned()).or_default();
        if !entry.checked || entry.stamp != now {
            *entry = match PolicyFile::load(path, RuleSource::Workspace) {
                Ok(file) => Loaded {
                    checked: true,
                    stamp: now,
                    file,
                    error: None,
                },
                Err(e) => {
                    let rule = file::catch_all::<R>(
                        "invalid-file",
                        format!("the workspace policy file is invalid ({e})"),
                        RuleDecision::Ask,
                    );
                    let rules = CompiledRule::compile(rule, RuleSource::Workspace, 1)
                        .map(|r| vec![r])
                        .unwrap_or_default();
                    Loaded {
                        checked: true,
                        stamp: now,
                        file: PolicyFile {
                            settings: PolicySettings::default(),
                            rules,
                        },
                        error: Some(e.to_string()),
                    }
                }
            };
        }
        entry.file.rules.clone()
    }

    /// Why the workspace policy file at `path` is refused, if it is.
    pub fn workspace_error(&self, path: &Path) -> Option<String> {
        self.workspace_rules(path);
        lock(&self.workspace)
            .get(path)
            .and_then(|l| l.error.clone())
    }

    /// Decides `subject`, with the rules of the workspace policy file at
    /// `workspace_file`.
    pub fn evaluate(
        &self,
        subject: &Subject<'_, R::Target>,
        workspace_file: Option<&Path>,
    ) -> Evaluation {
        self.explain(subject, workspace_file).evaluation
    }

    /// [`evaluate`](Self::evaluate), with every rule checked on the way.
    pub fn explain(
        &self,
        s: &Subject<'_, R::Target>,
        workspace_file: Option<&Path>,
    ) -> Explanation {
        let mut trace = Vec::new();
        if matches!(s.caller, Caller::Ui { .. } | Caller::Cli { .. }) {
            return Explanation {
                evaluation: Evaluation {
                    decision: RuleDecision::Allow,
                    rule: "fixed:your-clients".into(),
                    source: RuleSource::Fixed,
                    reason: R::USER_CLIENTS_REASON.into(),
                    allow_session: true,
                },
                trace,
            };
        }
        let first_match = |rules: &mut dyn Iterator<Item = &CompiledRule<R>>,
                           trace: &mut Vec<TraceStep>|
         -> Option<Evaluation> {
            for rule in rules {
                let check = rule.check(s);
                trace.push(TraceStep {
                    rule: rule.reference(),
                    decision: rule.decision(),
                    matched: check.is_ok(),
                    why_not: check.clone().err().unwrap_or_default(),
                });
                if check.is_ok() {
                    let mut evaluation = Evaluation::of(rule);
                    if let Some(why) = rule.explain(s) {
                        evaluation.reason = why;
                    }
                    return Some(evaluation);
                }
            }
            None
        };
        if let Some(evaluation) = first_match(&mut self.fixed.iter(), &mut trace) {
            return Explanation { evaluation, trace };
        }
        let user = self.user_rules();
        let mut chain = user.iter().chain(self.builtin.iter());
        let user_eval = first_match(&mut chain, &mut trace).unwrap_or_else(|| {
            // The built-in rules end with one matching everything; without
            // it, nothing allows the call, so it asks.
            match self.builtin.last() {
                Some(last) => Evaluation::of(last),
                None => Evaluation {
                    decision: RuleDecision::Ask,
                    rule: "builtin:ask".into(),
                    source: RuleSource::Builtin,
                    reason: "no rule allows it".into(),
                    allow_session: true,
                },
            }
        });
        let ws_eval = workspace_file.and_then(|path| {
            let rules = self.workspace_rules(path);
            first_match(&mut rules.iter(), &mut trace)
        });
        let evaluation = match ws_eval {
            Some(ws) if ws.decision > user_eval.decision => ws,
            // Equally strict: the stricter session permission wins too (the
            // workspace rule that forbids "Allow for session" decides).
            Some(ws) if ws.decision == user_eval.decision && !ws.allow_session => ws,
            _ => user_eval,
        };
        Explanation { evaluation, trace }
    }

    /// Whether the rules let `caller` run `action` (with `effect`) on
    /// `target` without being denied: an `ask` counts as allowed.
    pub fn allows(
        &self,
        caller: &Caller,
        action: &str,
        effect: SideEffect,
        target: Option<&R::Target>,
    ) -> bool {
        let subject = Subject {
            caller,
            action,
            effect,
            target,
        };
        self.evaluate(&subject, None).decision != RuleDecision::Deny
    }

    /// The `items` `caller` may see: those the rules wouldn't deny it
    /// `action` on (the action that reads one item, `note.get` say), each
    /// seen as `target(item)`. Actions that list or search many items
    /// filter their results with it, so what a rule hides from the read
    /// action stays hidden from the listing. The user's own clients see
    /// everything.
    pub fn visible<I>(
        &self,
        caller: &Caller,
        action: &str,
        effect: SideEffect,
        items: impl IntoIterator<Item = I>,
        target: impl Fn(&I) -> R::Target,
    ) -> Vec<I>
    where
        R::Target: Sized,
    {
        items
            .into_iter()
            .filter(|item| self.allows(caller, action, effect, Some(&target(item))))
            .collect()
    }

    /// Adds a rule to the user's file (see [`add_rule`]).
    pub fn add_rule(&self, rule: R, first: bool) -> Result<R, PolicyFileError> {
        let path = self.user_path.as_deref().ok_or(PolicyFileError::NoFile)?;
        let rule = add_rule(path, rule, first)?;
        self.force_reload();
        Ok(rule)
    }

    /// Removes a rule from the user's file (see [`remove_rule`]).
    pub fn remove_rule(&self, id: &str) -> Result<R, PolicyFileError> {
        let path = self.user_path.as_deref().ok_or(PolicyFileError::NoFile)?;
        let rule = remove_rule(path, id)?;
        self.force_reload();
        Ok(rule)
    }

    fn force_reload(&self) {
        lock(&self.user).checked = false;
        self.refresh_user();
    }
}

#[cfg(test)]
mod tests;
