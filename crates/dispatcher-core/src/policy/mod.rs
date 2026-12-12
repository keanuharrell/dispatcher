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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::SystemTime;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    RequestTarget, ResolvedSend, TargetCheck, resolve_request, resolve_send, sanitize, test_target,
};

use crate::action::{ActionSpec, Caller, SideEffect};
use crate::state::{CaptureStore, Workspaces};

/// The workspace policy file, relative to the workspace root: committed and
/// shared with the team, and only able to make decisions stricter.
pub const WORKSPACE_POLICY_FILE: &str = "dispatcher.policy.toml";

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

/// One rule considered by [`PolicyService::explain`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// A loaded file and how to tell it changed.
#[derive(Debug, Default)]
struct Loaded {
    /// Whether `stamp` was taken (a missing file has no stamp).
    checked: bool,
    stamp: Option<(SystemTime, u64)>,
    file: PolicyFile,
    error: Option<String>,
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The rules, from the user's file (reloaded when it changes), the fixed
/// and built-in rules, and workspace files. Install it as a registry service
/// (`Arc<PolicyService>`); [`InteractivePolicy`](crate::action::InteractivePolicy)
/// and the `policy.*` actions share it.
#[derive(Debug, Default)]
pub struct PolicyService {
    user_path: Option<PathBuf>,
    user: Mutex<Loaded>,
    workspace: Mutex<HashMap<PathBuf, Loaded>>,
    workspaces: OnceLock<Arc<Workspaces>>,
    known: OnceLock<Arc<KnownWorkspaces>>,
    captures: OnceLock<Arc<CaptureStore>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // Every critical section is a load or a lookup; nothing is left half-done.
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PolicyService {
    /// The fixed and built-in rules only.
    pub fn new() -> Self {
        Self::default()
    }

    /// `rules` (checked before the built-in ones), with no file.
    pub fn with_rules(rules: Vec<PolicyRule>) -> Result<Self, PolicyFileError> {
        let file = PolicyFile {
            settings: PolicySettings::default(),
            rules: compile_all(rules, RuleSource::User)?,
        };
        Ok(Self {
            user: Mutex::new(Loaded {
                file,
                ..Loaded::default()
            }),
            ..Self::default()
        })
    }

    /// The rules and settings of a policy file's text, with no file.
    pub fn from_toml(text: &str) -> Result<Self, PolicyFileError> {
        let file = PolicyFile::parse(text, RuleSource::User)?;
        Ok(Self {
            user: Mutex::new(Loaded {
                file,
                ..Loaded::default()
            }),
            ..Self::default()
        })
    }

    /// The user's policy file at `path`, read now and again whenever it
    /// changes. A missing file means no user rules. A file that doesn't
    /// parse keeps the last good rules (none at first) and reports the
    /// error in [`load_error`](Self::load_error).
    pub fn with_file(path: impl Into<PathBuf>) -> Self {
        let this = Self {
            user_path: Some(path.into()),
            ..Self::default()
        };
        this.refresh_user();
        this
    }

    /// Like [`with_file`](Self::with_file), but fails on a file that can't
    /// be read or parsed.
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, PolicyFileError> {
        let path = path.into();
        let file = PolicyFile::load(&path, RuleSource::User)?;
        Ok(Self {
            user: Mutex::new(Loaded {
                checked: true,
                stamp: stamp(&path),
                file,
                error: None,
            }),
            user_path: Some(path),
            ..Self::default()
        })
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
    pub fn user_rules(&self) -> Vec<CompiledRule> {
        self.refresh_user();
        lock(&self.user).file.rules.clone()
    }

    /// The rules checked before everything else.
    pub fn fixed_rules() -> &'static [CompiledRule] {
        &FIXED
    }

    /// The defaults, checked after the user's rules.
    pub fn builtin_rules() -> &'static [CompiledRule] {
        &BUILTIN
    }

    /// The rules of the workspace at `root` (`.dispatcher/policy.toml`).
    /// A file that doesn't parse becomes one rule asking for everything,
    /// since the workspace meant to tighten something.
    pub fn workspace_rules(&self, root: &Path) -> Vec<CompiledRule> {
        let path = root.join(WORKSPACE_POLICY_FILE);
        let now = stamp(&path);
        let mut cache = lock(&self.workspace);
        let entry = cache.entry(path.clone()).or_default();
        if !entry.checked || entry.stamp != now {
            *entry = match PolicyFile::load(&path, RuleSource::Workspace) {
                Ok(file) => Loaded {
                    checked: true,
                    stamp: now,
                    file,
                    error: None,
                },
                Err(e) => {
                    let mut rule = PolicyRule::new(RuleDecision::Ask);
                    rule.id = Some("invalid-file".into());
                    rule.note = Some(format!("the workspace policy file is invalid ({e})"));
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

    /// Why a workspace's policy file is refused, if it is.
    pub fn workspace_error(&self, root: &Path) -> Option<String> {
        self.workspace_rules(root);
        lock(&self.workspace)
            .get(&root.join(WORKSPACE_POLICY_FILE))
            .and_then(|l| l.error.clone())
    }

    /// Decides `subject`, with the workspace at `workspace_root`'s rules.
    pub fn evaluate(&self, subject: &Subject<'_>, workspace_root: Option<&Path>) -> Evaluation {
        self.explain(subject, workspace_root).evaluation
    }

    /// [`evaluate`](Self::evaluate), with every rule checked on the way.
    pub fn explain(&self, s: &Subject<'_>, workspace_root: Option<&Path>) -> Explanation {
        let mut trace = Vec::new();
        if matches!(s.caller, Caller::Ui { .. } | Caller::Cli { .. }) {
            return Explanation {
                evaluation: Evaluation {
                    decision: RuleDecision::Allow,
                    rule: "fixed:your-clients".into(),
                    source: RuleSource::Fixed,
                    reason: "the Dispatcher app and the CLI act for you".into(),
                    allow_session: true,
                },
                trace,
            };
        }
        let first_match = |rules: &mut dyn Iterator<Item = &CompiledRule>,
                           trace: &mut Vec<TraceStep>|
         -> Option<Evaluation> {
            for rule in rules {
                let check = rule.check(s);
                trace.push(TraceStep {
                    rule: rule.reference(),
                    decision: rule.rule.decision,
                    matched: check.is_ok(),
                    why_not: check.clone().err().unwrap_or_default(),
                });
                if check.is_ok() {
                    return Some(evaluation_of(rule));
                }
            }
            None
        };
        if let Some(evaluation) = first_match(&mut FIXED.iter(), &mut trace) {
            return Explanation { evaluation, trace };
        }
        let user = self.user_rules();
        let mut chain = user.iter().chain(BUILTIN.iter());
        let user_eval = first_match(&mut chain, &mut trace).unwrap_or_else(|| {
            // Unreachable: builtin:ask matches everything.
            evaluation_of(&BUILTIN[BUILTIN.len() - 1])
        });
        let ws_eval = workspace_root.and_then(|root| {
            let rules = self.workspace_rules(root);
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
        if matches!(caller, Caller::Ui { .. } | Caller::Cli { .. }) {
            let s = Subject {
                caller,
                action: spec.id.as_str(),
                effect: spec.side_effect,
                request: None,
            };
            return (self.evaluate(&s, None), None);
        }
        let resolved = self.resolve(spec, input);
        let s = Subject {
            caller,
            action: spec.id.as_str(),
            effect: spec.side_effect,
            request: resolved.target.as_ref(),
        };
        let evaluation = self.evaluate(&s, resolved.workspace_root.as_deref());
        (evaluation, resolved.target)
    }

    /// Adds a rule to the user's file (see [`add_rule`]).
    pub fn add_rule(&self, rule: PolicyRule, first: bool) -> Result<PolicyRule, PolicyFileError> {
        let path = self.user_path.as_deref().ok_or(PolicyFileError::NoFile)?;
        let rule = add_rule(path, rule, first)?;
        self.force_reload();
        Ok(rule)
    }

    /// Removes a rule from the user's file (see [`remove_rule`]).
    pub fn remove_rule(&self, id: &str) -> Result<PolicyRule, PolicyFileError> {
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

fn evaluation_of(rule: &CompiledRule) -> Evaluation {
    let reason = match &rule.rule.note {
        Some(note) => note.clone(),
        None => format!("{} → {}", rule.rule.conditions(), rule.rule.decision),
    };
    Evaluation {
        decision: rule.rule.decision,
        rule: rule.reference(),
        source: rule.source,
        reason,
        allow_session: rule.rule.allow_session,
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

/// The side effect's word, for prompts.
pub fn effect_word(effect: SideEffect) -> &'static str {
    match effect {
        SideEffect::Read => "read",
        SideEffect::Write => "write",
        SideEffect::External => "external",
    }
}
