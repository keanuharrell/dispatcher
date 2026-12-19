//! The approval policy's rules (ARCHITECTURE.md §8b, "Policy file").
//!
//! Who may run what without asking: rules match an invocation's caller,
//! action and, for `request.send`, the resolved request (host, environment,
//! method), and decide `allow`, `ask` or `deny`. Rules are checked in a
//! fixed order and **the first rule that matches decides**:
//!
//! 1. [`RuleSource::Fixed`]: `approval.*`, `secret.*` writes (`secret.set`,
//!    `secret.delete`), `policy.add` and `policy.remove` are denied to
//!    agents and MCP clients. No file can change this.
//! 2. [`RuleSource::User`]: the user's `policy.toml`, top to bottom.
//! 3. [`RuleSource::Builtin`]: sends to loopback, private and `*.local` /
//!    `*.test` hosts and in the `local`, `dev` and `test` environments are
//!    allowed; read-only actions are allowed; everything else asks.
//!
//! A workspace's `.dispatcher/policy.toml` is evaluated on its own (first
//! match wins there too) and can only make the result stricter: the final
//! decision is the stricter of the two (`deny` > `ask` > `allow`).
//!
//! The engine (rule files, first match wins, sources, stricter-of merging,
//! explanations) is the kernel's ([`windlass_core::policy`]); Dispatcher
//! supplies the rule format ([`PolicyRule`] with its `host`, `env` and
//! `method` conditions over a [`RequestTarget`]), the fixed and built-in
//! rules, and target resolution.
//!
//! [`PolicyService`] holds the rules, reloads the files when they change,
//! and is what [`InteractivePolicy`](crate::action::InteractivePolicy), the
//! `policy.*` actions and (later) agent-driven CLI calls evaluate against:
//! [`PolicyService::evaluate`] takes a caller, an action and a resolved
//! [`RequestTarget`] and returns an [`Evaluation`] (decision, rule, reason).

mod file;
mod host;
mod known;
mod rule;
mod target;

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};

use serde_json::Value;
use windlass_core::policy::PolicyEngine;

pub use file::{
    PolicyFile, PolicyFileError, PolicySettings, add_rule, compile_all, parse_duration, remove_rule,
};
pub use host::{HostPattern, HostPatternError, normalize_host};
pub use known::KnownWorkspaces;
pub use rule::{
    AGENT_CLI, CompiledRule, EffectMatch, OneOrMany, PolicyRule, RuleDecision, RuleError,
    RuleSource, Subject, caller_label, caller_text, harness_name, is_read_method,
};
pub use target::{
    REQUEST_TARGET_KEY, RequestTarget, ResolvedSend, TargetCheck, TargetCheckExt, resolve_request,
    resolve_send, sanitize, test_target,
};
pub use windlass_core::policy::{Evaluation, Explanation, TraceStep};

use crate::action::{ActionSpec, Caller};
use crate::state::{CaptureStore, Workspaces};

/// The workspace policy file, relative to the workspace root: committed and
/// shared with the team, and only able to make decisions stricter.
pub const WORKSPACE_POLICY_FILE: &str = "dispatcher.policy.toml";

fn fixed(id: &str, action: &str, note: &str) -> CompiledRule {
    let mut rule = PolicyRule::new(RuleDecision::Deny);
    rule.id = Some(id.to_owned());
    rule.action = action.to_owned();
    rule.note = Some(note.to_owned());
    // Invariant: the literal rules above are valid.
    #[allow(clippy::expect_used)]
    CompiledRule::compile(rule, RuleSource::Fixed, 0).expect("fixed rules are valid")
}

/// A fixed deny for `secret.*` actions with `effect`.
fn secret_writes(id: &str, effect: EffectMatch, note: &str) -> CompiledRule {
    let mut rule = PolicyRule::new(RuleDecision::Deny);
    rule.id = Some(id.to_owned());
    rule.action = "secret.*".to_owned();
    rule.effect = Some(effect);
    rule.note = Some(note.to_owned());
    // Invariant: the literal rules below are valid.
    #[allow(clippy::expect_used)]
    CompiledRule::compile(rule, RuleSource::Fixed, 0).expect("fixed rules are valid")
}

static FIXED: LazyLock<Vec<CompiledRule>> = LazyLock::new(|| {
    let policy_note = "only you can change approval rules, with `dispatch approvals rules` or in \
                       the Dispatcher app's settings";
    vec![
        fixed(
            "approvals",
            "approval.*",
            "only you can answer approvals, in the Dispatcher app or with `dispatch approvals`",
        ),
        // Writes only: `secret.list` returns names and where values come
        // from, never values, so agents may see which secrets are set.
        secret_writes(
            "secrets",
            EffectMatch::Write,
            "only you can change stored secrets, in the Dispatcher app or with `dispatch secret set`",
        ),
        secret_writes(
            "secrets-external",
            EffectMatch::External,
            "only you can change stored secrets, in the Dispatcher app or with `dispatch secret set`",
        ),
        fixed("policy-add", "policy.add", policy_note),
        fixed("policy-remove", "policy.remove", policy_note),
    ]
});

static BUILTIN: LazyLock<Vec<CompiledRule>> = LazyLock::new(|| {
    let rule = |id: &str, note: &str, decision, edit: &dyn Fn(&mut PolicyRule)| {
        let mut rule = PolicyRule::new(decision);
        rule.id = Some(id.to_owned());
        rule.note = Some(note.to_owned());
        edit(&mut rule);
        // Invariant: the literal rules below are valid.
        #[allow(clippy::expect_used)]
        CompiledRule::compile(rule, RuleSource::Builtin, 0).expect("builtin rules are valid")
    };
    let many = |items: &[&str]| {
        Some(OneOrMany::Many(
            items.iter().map(|s| (*s).to_owned()).collect(),
        ))
    };
    vec![
        rule(
            "loopback",
            "requests to this machine are allowed",
            RuleDecision::Allow,
            &|r| {
                r.action = "request.send".into();
                r.host = Some(OneOrMany::One("loopback".into()));
            },
        ),
        rule(
            "local-network-reads",
            "reads from private networks, *.local and *.test hosts are allowed",
            RuleDecision::Allow,
            &|r| {
                r.action = "request.send".into();
                r.host = many(&["private", "*.local", "*.test"]);
                r.method = Some(OneOrMany::One("read".into()));
            },
        ),
        rule(
            "dev-environment-reads",
            "reads in development environments, from hosts they define, are allowed",
            RuleDecision::Allow,
            &|r| {
                r.action = "request.send".into();
                r.env = many(&["local", "dev", "test"]);
                r.method = Some(OneOrMany::One("read".into()));
            },
        ),
        rule(
            "reads",
            "actions that only read are allowed",
            RuleDecision::Allow,
            &|r| r.effect = Some(EffectMatch::Read),
        ),
        rule("ask", "no rule allows it", RuleDecision::Ask, &|_| {}),
    ]
});

/// The rules, from the user's file (reloaded when it changes), the fixed
/// and built-in rules, and workspace files: the kernel's
/// [`PolicyEngine`] for [`PolicyRule`]s, plus what resolves Dispatcher's
/// targets (open workspaces, a run's captures, known workspace roots).
/// Install it as a registry service (`Arc<PolicyService>`);
/// [`InteractivePolicy`](crate::action::InteractivePolicy) and the
/// `policy.*` actions share it.
#[derive(Debug)]
pub struct PolicyService {
    engine: PolicyEngine<PolicyRule>,
    workspaces: OnceLock<Arc<Workspaces>>,
    known: OnceLock<Arc<KnownWorkspaces>>,
    captures: OnceLock<Arc<CaptureStore>>,
}

impl Default for PolicyService {
    fn default() -> Self {
        Self::of(engine())
    }
}

/// An engine with the fixed and built-in rules only.
fn engine() -> PolicyEngine<PolicyRule> {
    PolicyEngine::new(FIXED.as_slice(), BUILTIN.as_slice())
}

impl PolicyService {
    fn of(engine: PolicyEngine<PolicyRule>) -> Self {
        Self {
            engine,
            workspaces: OnceLock::new(),
            known: OnceLock::new(),
            captures: OnceLock::new(),
        }
    }

    /// The fixed and built-in rules only.
    pub fn new() -> Self {
        Self::default()
    }

    /// `rules` (checked before the built-in ones), with no file.
    pub fn with_rules(rules: Vec<PolicyRule>) -> Result<Self, PolicyFileError> {
        Ok(Self::of(engine().with_rules(rules)?))
    }

    /// The rules and settings of a policy file's text, with no file.
    pub fn from_toml(text: &str) -> Result<Self, PolicyFileError> {
        Ok(Self::of(engine().with_toml(text)?))
    }

    /// The user's policy file at `path`, read now and again whenever it
    /// changes. A missing file means no user rules. A file that doesn't
    /// parse keeps the last good rules (none at first) and reports the
    /// error in [`load_error`](Self::load_error).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        Self::of(engine().with_file(path))
    }

    /// Like [`with_file`](Self::with_file), but fails on a file that can't
    /// be read or parsed.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, PolicyFileError> {
        Ok(Self::of(engine().with_loaded_file(path)?))
    }

    /// The kernel engine holding the rules.
    pub fn engine(&self) -> &PolicyEngine<PolicyRule> {
        &self.engine
    }

    /// Lets the policy look up saved requests and workspace policy files.
    pub fn bind_workspaces(&self, workspaces: Arc<Workspaces>) {
        let _ = self.workspaces.set(workspaces);
    }

    /// Lets the policy resolve `{{variables}}` captured earlier in a run,
    /// as the send will (ARCHITECTURE.md §8b).
    pub fn bind_captures(&self, captures: Arc<CaptureStore>) {
        let _ = self.captures.set(captures);
    }

    /// Lets the policy check which workspace roots the user has opened.
    pub fn bind_known(&self, known: Arc<KnownWorkspaces>) {
        let _ = self.known.set(known);
    }

    /// For an agent's or MCP client's `workspace.open`: `None` when the root
    /// is one the user opened (or approved) before with the same id;
    /// `Deny` when another known or open root has its id (a copy would read
    /// that workspace's secrets); otherwise `Ask`. Also `None` when the path
    /// isn't a readable workspace (the handler says why).
    pub fn workspace_open_check(&self, input: &Value) -> Option<(RuleDecision, String)> {
        let path = input.get("path").and_then(Value::as_str)?;
        let root = crate::workspace::find_root(&std::fs::canonicalize(path).ok()?)?;
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let text = std::fs::read_to_string(root.join(crate::workspace::MANIFEST_FILE)).ok()?;
        let manifest: toml::Table = toml::from_str(&text).ok()?;
        let id = manifest.get("id")?.as_str()?.to_owned();
        let shown = sanitize(&root.display().to_string(), 200);
        let known = self.known.get();
        if known.is_some_and(|k| k.is_known(&root, &id)) {
            return None;
        }
        let open_elsewhere = self.workspaces().and_then(|w| {
            w.list()
                .into_iter()
                .find(|h| h.id() == id && h.root() != root)
                .map(|h| h.root().to_owned())
        });
        if let Some(other) =
            open_elsewhere.or_else(|| known.and_then(|k| k.other_root_with(&root, &id)))
        {
            return Some((
                RuleDecision::Deny,
                format!(
                    "the workspace at {shown} has the same id as the one at {} (secrets are \
                     stored per workspace id, so it would read that workspace's secrets); only \
                     the user can open it, in the Dispatcher app or with the CLI",
                    sanitize(&other.display().to_string(), 200)
                ),
            ));
        }
        Some((
            RuleDecision::Ask,
            format!("the workspace at {shown} hasn't been opened in Dispatcher before"),
        ))
    }

    pub fn workspaces(&self) -> Option<&Workspaces> {
        self.workspaces.get().map(|w| &**w)
    }

    /// The user's policy file, if this policy has one.
    pub fn path(&self) -> Option<&Path> {
        self.engine.path()
    }

    /// Why the user's file was last refused, if it was (its previous rules
    /// still apply).
    pub fn load_error(&self) -> Option<String> {
        self.engine.load_error()
    }

    /// `[approvals]` of the user's file.
    pub fn settings(&self) -> PolicySettings {
        self.engine.settings()
    }

    /// The user's rules, in order.
    pub fn user_rules(&self) -> Vec<CompiledRule> {
        self.engine.user_rules()
    }

    /// The rules checked before everything else.
    pub fn fixed_rules() -> &'static [CompiledRule] {
        &FIXED
    }

    /// The defaults, checked after the user's rules.
    pub fn builtin_rules() -> &'static [CompiledRule] {
        &BUILTIN
    }

    /// The rules of the workspace at `root` (`dispatcher.policy.toml`).
    /// A file that doesn't parse becomes one rule asking for everything,
    /// since the workspace meant to tighten something.
    pub fn workspace_rules(&self, root: &Path) -> Vec<CompiledRule> {
        self.engine
            .workspace_rules(&root.join(WORKSPACE_POLICY_FILE))
    }

    /// Why a workspace's policy file is refused, if it is.
    pub fn workspace_error(&self, root: &Path) -> Option<String> {
        self.engine
            .workspace_error(&root.join(WORKSPACE_POLICY_FILE))
    }

    /// Decides `subject`, with the workspace at `workspace_root`'s rules.
    pub fn evaluate(&self, subject: &Subject<'_>, workspace_root: Option<&Path>) -> Evaluation {
        self.explain(subject, workspace_root).evaluation
    }

    /// [`evaluate`](Self::evaluate), with every rule checked on the way.
    pub fn explain(&self, s: &Subject<'_>, workspace_root: Option<&Path>) -> Explanation {
        let file = workspace_root.map(|root| root.join(WORKSPACE_POLICY_FILE));
        self.engine.explain(s, file.as_deref())
    }

    /// What `spec` with `input` targets: the resolved request for
    /// `request.send`, and the workspace whose policy applies.
    pub fn resolve(&self, spec: &ActionSpec, input: &Value) -> ResolvedSend {
        if spec.id.as_str() == "request.send" {
            return resolve_send(self.workspaces(), self.captures.get().map(|c| &**c), input);
        }
        let selector = input.get("workspace").and_then(Value::as_str);
        let root = self
            .workspaces()
            .and_then(|w| w.resolve(selector).ok())
            .map(|h| h.root().to_owned());
        ResolvedSend {
            target: None,
            workspace_root: root,
        }
    }

    /// Resolves and evaluates one invocation.
    pub fn check(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
    ) -> (Evaluation, Option<RequestTarget>) {
        let target = self.resolve_target(caller, spec, input);
        let request = target.request().cloned();
        (
            self.evaluate_call(caller, spec, input, request.as_ref()),
            request,
        )
    }

    /// What the `request.send` resolver hands the policy: the resolved
    /// request of an agent's or MCP client's send (`Unresolved` when it
    /// couldn't be worked out), re-reading the workspace files it uses.
    /// `NotApplicable` for the user's own clients (nothing to check) and
    /// other actions.
    pub fn resolve_target(&self, caller: &Caller, spec: &ActionSpec, input: &Value) -> TargetCheck {
        if caller.acts_for_user() || spec.id.as_str() != "request.send" {
            return TargetCheck::NotApplicable;
        }
        match self.resolve(spec, input).target {
            Some(target) => TargetCheck::Resolved(target.into()),
            None => TargetCheck::Unresolved,
        }
    }

    /// The root of the workspace whose policy file applies to `spec` with
    /// `input`: for `request.send`, the workspace its saved request or its
    /// `workspace` names; for other actions, the `workspace` input (default:
    /// the only open workspace).
    pub fn workspace_root(&self, spec: &ActionSpec, input: &Value) -> Option<PathBuf> {
        let workspaces = self.workspaces()?;
        if spec.id.as_str() == "request.send" {
            return target::send_workspace_root(workspaces, input);
        }
        let selector = input.get("workspace").and_then(Value::as_str);
        workspaces
            .resolve(selector)
            .ok()
            .map(|h| h.root().to_owned())
    }

    /// Evaluates one invocation whose request (for `request.send`) was
    /// resolved already, with its workspace's rules.
    pub fn evaluate_call(
        &self,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        request: Option<&RequestTarget>,
    ) -> Evaluation {
        let s = Subject {
            caller,
            action: spec.id.as_str(),
            effect: spec.side_effect,
            target: request,
        };
        if caller.acts_for_user() {
            return self.evaluate(&s, None);
        }
        self.evaluate(&s, self.workspace_root(spec, input).as_deref())
    }

    /// Adds a rule to the user's file (see [`add_rule`]).
    pub fn add_rule(&self, rule: PolicyRule, first: bool) -> Result<PolicyRule, PolicyFileError> {
        self.engine.add_rule(rule, first)
    }

    /// Removes a rule from the user's file (see [`remove_rule`]).
    pub fn remove_rule(&self, id: &str) -> Result<PolicyRule, PolicyFileError> {
        self.engine.remove_rule(id)
    }
}

/// A `dispatch approvals rules add` command that would allow what was
/// asked, scoped to the host when there is one. For the user only (`rules
/// test`, the app), never for agents: it's how to loosen the policy.
pub fn suggest_rule(action: &str, request: Option<&RequestTarget>) -> String {
    let mut cmd = "dispatch approvals rules add allow".to_owned();
    match request.and_then(|r| r.host.as_deref().map(|h| (r, h))) {
        Some((r, host)) => {
            cmd.push_str(&format!(" --host {host}"));
            if let Some(env) = r.environment.as_deref() {
                cmd.push_str(&format!(" --env {env}"));
            }
            cmd.push_str(&format!(" --method {}", r.method_class()));
        }
        None => cmd.push_str(&format!(" --action {action}")),
    }
    cmd
}

pub use windlass_core::text::effect_word;
