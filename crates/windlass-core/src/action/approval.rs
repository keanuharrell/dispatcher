//! The approval broker.
//!
//! When the [`ApprovalPolicy`](super::ApprovalPolicy) answers
//! [`Decision::Ask`](super::Decision::Ask) and an [`ApprovalBroker`] is
//! installed as a service, the registry parks the invocation in
//! [`ApprovalBroker::ask`] until someone answers ([`ApprovalBroker::respond`],
//! which the product exposes as an action such as `approval.respond`), the
//! invocation is cancelled, or the approval expires. Without a broker the
//! registry keeps the non-blocking behaviour: an `approval_required` error.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::marker::PhantomData;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use futures::future::{BoxFuture, Either, select};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{self, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::context::{Caller, CancellationToken};
use super::error::ActionError;
use super::invocation::InvocationId;
use super::policy::Ask;
use super::target::{ApprovalTarget, Json};
use super::{ActionSpec, now_ms, time_ordered_id};
use crate::Product;
use crate::events::{Event, EventSink};

/// How long a pending approval waits before it is denied as expired.
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How long a pending approval waits when the [`ResponderProbe`] says
/// nobody can answer (no app window, no approvals console).
pub const DEFAULT_NO_RESPONDER_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether anyone can answer approvals right now (a daemon counts the app
/// windows and approvals consoles subscribed to approval events).
pub type ResponderProbe = Arc<dyn Fn() -> bool + Send + Sync>;

/// Why an approval asks, beyond its one-line prompt: the deciding rule and
/// the resolved target. Carried by [`PendingApproval`] and
/// [`Event::ApprovalRequested`].
///
/// Serialized as `{ "rule": ..., "reason": ..., "<key>": <target> }`, where
/// `<key>` is the target's own [`key`](ApprovalTarget::key). Read back, the
/// first other key is the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalContext {
    /// The rule that asked, `<source>:<id>` (e.g. `builtin:ask`).
    pub rule: String,
    /// Why, in words.
    pub reason: String,
    /// What the action will touch, when the policy resolved it.
    pub target: Option<ApprovalTarget>,
}

impl Serialize for ApprovalContext {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = 2 + usize::from(self.target.is_some());
        let mut map = serializer.serialize_map(Some(len))?;
        map.serialize_entry("rule", &self.rule)?;
        map.serialize_entry("reason", &self.reason)?;
        if let Some(target) = &self.target {
            map.serialize_entry(target.key(), target.json())?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ApprovalContext {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContextVisitor;

        impl<'de> Visitor<'de> for ContextVisitor {
            type Value = ApprovalContext;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an approval context")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<ApprovalContext, A::Error> {
                let (mut rule, mut reason, mut target) = (None, None, None);
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "rule" => rule = Some(map.next_value::<String>()?),
                        "reason" => reason = Some(map.next_value::<String>()?),
                        _ if target.is_none() => {
                            let json = map.next_value::<Json>()?;
                            target = Some(ApprovalTarget::from_parts(Cow::Owned(key), json));
                        }
                        _ => {
                            map.next_value::<de::IgnoredAny>()?;
                        }
                    }
                }
                Ok(ApprovalContext {
                    rule: rule.ok_or_else(|| de::Error::missing_field("rule"))?,
                    reason: reason.ok_or_else(|| de::Error::missing_field("reason"))?,
                    target,
                })
            }
        }

        deserializer.deserialize_map(ContextVisitor)
    }
}

impl JsonSchema for ApprovalContext {
    fn schema_name() -> Cow<'static, str> {
        "ApprovalContext".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "description": "Why an approval asks: the deciding rule and, under one more key, the resolved target.",
            "type": "object",
            "properties": {
                "rule": {
                    "description": "The rule that asked, `<source>:<id>` (e.g. `builtin:ask`).",
                    "type": "string"
                },
                "reason": { "description": "Why, in words.", "type": "string" }
            },
            "required": ["rule", "reason"]
        })
    }
}

/// The [`ApprovalContext::rule`] of a change only the user may make, asked
/// through [`ApprovalBroker::ask_patiently`] (a consent that arrived from
/// outside the app, say). Clients show these as confirmations ("Confirm" /
/// "Decline", no session grant).
pub const CONSENT_RULE: &str = "builtin:consent";

/// Sleeps without tying the kernel to a runtime. The app implements it with
/// tokio's timer; closures `Fn(Duration) -> BoxFuture<'static, ()>` implement
/// it too.
pub trait Timer: Send + Sync {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()>;
}

impl<F> Timer for F
where
    F: Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync,
{
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        self(duration)
    }
}

/// A [`Timer`] that parks a thread per sleep. The fallback when no runtime
/// timer is supplied; fine for tests and the rare pending approval.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadTimer;

impl Timer for ThreadTimer {
    fn sleep(&self, duration: Duration) -> BoxFuture<'static, ()> {
        let (tx, rx) = oneshot::channel::<()>();
        std::thread::spawn(move || {
            std::thread::sleep(duration);
            let _ = tx.send(());
        });
        Box::pin(async move {
            let _ = rx.await;
        })
    }
}

/// How the broker answers an [`Ask`](super::Decision::Ask).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BrokerMode {
    /// Park the invocation and wait for `approval.respond` (the daemon).
    #[default]
    Interactive,
    /// Deny at once with [`Product::NO_RESPONDER_MESSAGE`] (embedded mode,
    /// where no UI can answer). Session grants still apply.
    NoResponder,
}

/// An answer to a pending approval, as given to `approval.respond`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Run this one invocation.
    AllowOnce,
    /// Run it, and allow the same caller to run the same action without
    /// asking until the daemon restarts (or the grant is revoked).
    AllowSession,
    /// Refuse; the invocation fails with `denied`.
    Deny,
}

/// How a pending approval ended, as reported by [`Event::ApprovalResolved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    AllowOnce,
    AllowSession,
    Deny,
    /// Nobody answered in time; the invocation was denied.
    Expired,
    /// The invocation was cancelled while waiting.
    Cancelled,
}

impl From<ApprovalDecision> for ApprovalOutcome {
    fn from(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::AllowOnce => Self::AllowOnce,
            ApprovalDecision::AllowSession => Self::AllowSession,
            ApprovalDecision::Deny => Self::Deny,
        }
    }
}

/// What an `allow_session` answer remembers (see
/// [`Decision::AskScoped`](super::Decision::AskScoped)).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GrantScope {
    /// The caller may run the action again without asking (`Ask`).
    Action,
    /// Only calls with the same key (one target, say) skip the prompt.
    Key(String),
    /// Nothing: `allow_session` counts as `allow_once`.
    Never,
}

impl GrantScope {
    /// From `AskScoped`'s `scope`.
    pub fn from_scope(scope: Option<String>) -> Self {
        match scope {
            Some(key) => Self::Key(key),
            None => Self::Never,
        }
    }

    fn key(&self) -> Option<String> {
        match self {
            Self::Key(key) => Some(key.clone()),
            Self::Action | Self::Never => None,
        }
    }
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

/// An invocation waiting for a human. What `approval.list` returns and
/// [`Event::ApprovalRequested`] carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PendingApproval {
    /// Pass this to `approval.respond`.
    pub approval_id: String,
    /// Who wants to run the action.
    pub caller: Caller,
    /// The action id.
    pub action: String,
    /// The policy's prompt, a one-line description for the user.
    pub summary: String,
    /// The invocation input, with credentials masked
    /// ([`redact_action_input`](super::redact_action_input)).
    pub input: Value,
    /// Unix milliseconds.
    pub created_ms: u64,
    /// Unix milliseconds; the approval is denied as expired after this.
    pub expires_ms: u64,
    /// Whether `allow_session` is remembered; when `false` it counts as
    /// `allow_once` (the action asks every time).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub grantable: bool,
    /// What an `allow_session` grant covers besides the caller and the
    /// action, e.g. one target; `None`: every call of the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_scope: Option<String>,
    /// The deciding rule and the resolved target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Box<ApprovalContext>>,
    /// The invocation waiting for the answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<InvocationId>,
}

impl PendingApproval {
    /// Whether this asks the user to confirm a consent change
    /// ([`CONSENT_RULE`]).
    pub fn is_consent(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|c| c.rule == CONSENT_RULE)
    }
}

/// The call an approval is about: who wants to run which action with
/// which input, and its invocation when the registry asks.
#[derive(Debug, Clone, Copy)]
pub struct AskFor<'a> {
    pub caller: &'a Caller,
    /// The action id.
    pub action: &'a str,
    pub input: &'a Value,
    pub invocation: Option<&'a InvocationId>,
}

/// A remembered `allow_session` answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionGrant {
    /// Pass this to `approval.revoke`.
    pub grant_id: String,
    /// The caller the grant applies to (exactly: one agent session or one
    /// MCP client).
    pub caller: Caller,
    /// The action id the grant applies to.
    pub action: String,
    /// Only calls with this key (e.g. one target) are covered; `None`:
    /// every call of the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Who answered `allow_session`.
    pub granted_by: Caller,
    /// Unix milliseconds.
    pub granted_ms: u64,
}

/// What the waiting invocation is told.
#[derive(Debug)]
struct Answer {
    decision: ApprovalDecision,
    reason: Option<String>,
}

struct Pending {
    info: PendingApproval,
    tx: oneshot::Sender<Answer>,
}

#[derive(Default)]
struct State {
    pending: BTreeMap<String, Pending>,
    grants: HashMap<(Caller, String, Option<String>), SessionGrant>,
}

struct Inner {
    mode: BrokerMode,
    timeout: Duration,
    /// Milliseconds; settable on a shared broker
    /// ([`ApprovalBroker::set_no_responder_timeout`]).
    no_responder_timeout_ms: AtomicU64,
    timer: Arc<dyn Timer>,
    responders: OnceLock<ResponderProbe>,
    state: Mutex<State>,
}

/// `d` in whole milliseconds, saturating.
fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Parks invocations the policy wants confirmed and resolves them from
/// [`respond`](Self::respond). Install it as a registry service
/// ([`RegistryBuilder::approvals`](super::RegistryBuilder::approvals)).
/// Cheap to clone; clones share state. `P` supplies the words it shows and
/// how it masks inputs.
///
/// Session grants live in memory, so they last until the broker is dropped
/// (a daemon restart).
pub struct ApprovalBroker<P> {
    inner: Arc<Inner>,
    product: PhantomData<fn() -> P>,
}

impl<P> Clone for ApprovalBroker<P> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            product: PhantomData,
        }
    }
}

impl<P> fmt::Debug for ApprovalBroker<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.state();
        f.debug_struct("ApprovalBroker")
            .field("mode", &self.inner.mode)
            .field("timeout", &self.inner.timeout)
            .field("pending", &state.pending.len())
            .field("grants", &state.grants.len())
            .finish_non_exhaustive()
    }
}

impl<P: Product> Default for ApprovalBroker<P> {
    fn default() -> Self {
        Self::new(BrokerMode::Interactive)
    }
}

impl<P> ApprovalBroker<P> {
    fn state(&self) -> MutexGuard<'_, State> {
        // The state stays consistent between statements, so a panic while
        // holding the lock leaves nothing half-done.
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl<P: Product> ApprovalBroker<P> {
    /// A broker with [`DEFAULT_APPROVAL_TIMEOUT`] and a [`ThreadTimer`].
    pub fn new(mode: BrokerMode) -> Self {
        Self {
            inner: Arc::new(Inner {
                mode,
                timeout: DEFAULT_APPROVAL_TIMEOUT,
                no_responder_timeout_ms: AtomicU64::new(millis(DEFAULT_NO_RESPONDER_TIMEOUT)),
                timer: Arc::new(ThreadTimer),
                responders: OnceLock::new(),
                state: Mutex::new(State::default()),
            }),
            product: PhantomData,
        }
    }

    /// An interactive broker.
    pub fn interactive() -> Self {
        Self::new(BrokerMode::Interactive)
    }

    /// A broker that denies every prompt at once with
    /// [`Product::NO_RESPONDER_MESSAGE`].
    pub fn no_responder() -> Self {
        Self::new(BrokerMode::NoResponder)
    }

    /// Sets how long a pending approval waits. Call before sharing the
    /// broker (clones made earlier keep the old setting).
    #[must_use]
    pub fn with_timeout(self, timeout: Duration) -> Self {
        self.rebuild(|inner| inner.timeout = timeout)
    }

    /// Sets the timer used for expiry. Call before sharing the broker.
    #[must_use]
    pub fn with_timer(self, timer: Arc<dyn Timer>) -> Self {
        self.rebuild(|inner| inner.timer = timer)
    }

    /// Sets how long a pending approval waits while the
    /// [`ResponderProbe`] says nobody can answer. Call before sharing the
    /// broker.
    #[must_use]
    pub fn with_no_responder_timeout(self, timeout: Duration) -> Self {
        self.rebuild(|inner| inner.no_responder_timeout_ms = AtomicU64::new(millis(timeout)))
    }

    /// [`with_no_responder_timeout`](Self::with_no_responder_timeout) on a
    /// broker that is already shared (a daemon's, from its settings or a
    /// test override): every clone sees the new value, for approvals
    /// raised from now on.
    pub fn set_no_responder_timeout(&self, timeout: Duration) {
        self.inner
            .no_responder_timeout_ms
            .store(millis(timeout), AtomicOrdering::SeqCst);
    }

    /// Tells the broker how to check that someone can answer. Without a
    /// probe it assumes someone can (an in-process UI). With one, an
    /// approval raised while nobody can answer is denied after the
    /// no-responder timeout (5 seconds by default) with a message saying how
    /// to answer, unless a responder connects in the meantime. Set once;
    /// later calls are ignored.
    pub fn set_responder_probe(&self, probe: ResponderProbe) {
        let _ = self.inner.responders.set(probe);
    }

    /// Whether someone can answer approvals now (`true` without a probe).
    pub fn has_responder(&self) -> bool {
        self.inner.responders.get().is_none_or(|probe| probe())
    }

    pub fn no_responder_timeout(&self) -> Duration {
        Duration::from_millis(
            self.inner
                .no_responder_timeout_ms
                .load(AtomicOrdering::SeqCst),
        )
    }

    fn rebuild(self, change: impl FnOnce(&mut Inner)) -> Self {
        let responders = OnceLock::new();
        if let Some(probe) = self.inner.responders.get() {
            let _ = responders.set(Arc::clone(probe));
        }
        let mut inner = Inner {
            mode: self.inner.mode,
            timeout: self.inner.timeout,
            no_responder_timeout_ms: AtomicU64::new(millis(self.no_responder_timeout())),
            timer: Arc::clone(&self.inner.timer),
            responders,
            state: Mutex::new(State::default()),
        };
        change(&mut inner);
        Self {
            inner: Arc::new(inner),
            product: PhantomData,
        }
    }

    pub fn mode(&self) -> BrokerMode {
        self.inner.mode
    }

    pub fn timeout(&self) -> Duration {
        self.inner.timeout
    }

    /// Every pending approval, oldest first.
    pub fn pending(&self) -> Vec<PendingApproval> {
        let mut list: Vec<_> = self
            .state()
            .pending
            .values()
            .map(|p| p.info.clone())
            .collect();
        list.sort_by(|a, b| a.approval_id.cmp(&b.approval_id));
        list
    }

    /// Every session grant, oldest first.
    pub fn grants(&self) -> Vec<SessionGrant> {
        let mut list: Vec<_> = self.state().grants.values().cloned().collect();
        list.sort_by(|a, b| a.grant_id.cmp(&b.grant_id));
        list
    }

    /// Whether `caller` holds a session grant for every call of `action`.
    pub fn is_granted(&self, caller: &Caller, action: &str) -> bool {
        self.is_granted_scoped(caller, action, &GrantScope::Action)
    }

    /// Whether `caller` holds a session grant for `action` within `scope`.
    /// Never for [`GrantScope::Never`].
    pub fn is_granted_scoped(&self, caller: &Caller, action: &str, scope: &GrantScope) -> bool {
        if *scope == GrantScope::Never {
            return false;
        }
        self.state()
            .grants
            .contains_key(&(caller.clone(), action.to_owned(), scope.key()))
    }

    /// Removes a session grant. Returns it, or `None` if no grant has that
    /// id.
    pub fn revoke(&self, grant_id: &str) -> Option<SessionGrant> {
        let mut state = self.state();
        let key = state
            .grants
            .iter()
            .find(|(_, g)| g.grant_id == grant_id)
            .map(|(k, _)| k.clone())?;
        state.grants.remove(&key)
    }

    /// Asks a human whether `caller` may run `spec` with `input`, with
    /// [`Ask::new`]`(prompt)`: a wrapper of [`ask_for`](Self::ask_for)
    /// without an invocation id. Resolves `Ok(())` when allowed (by a session grant or
    /// an answer), `denied` when refused or expired, `cancelled` when
    /// `cancel` fires first. Emits [`Event::ApprovalRequested`] and
    /// [`Event::ApprovalResolved`] on `events`.
    pub async fn ask(
        &self,
        events: &dyn EventSink,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        prompt: String,
        cancel: &CancellationToken,
    ) -> Result<(), ActionError> {
        self.ask_scoped(
            events,
            caller,
            spec,
            input,
            prompt,
            GrantScope::Action,
            cancel,
        )
        .await
    }

    /// [`ask`](Self::ask) with what `allow_session` remembers (a wrapper of
    /// [`ask_for`](Self::ask_for)).
    #[allow(clippy::too_many_arguments)]
    pub async fn ask_scoped(
        &self,
        events: &dyn EventSink,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        prompt: String,
        scope: GrantScope,
        cancel: &CancellationToken,
    ) -> Result<(), ActionError> {
        let ask = Ask::new(prompt).with_scope(scope);
        self.ask_with(events, caller, spec, input, ask, cancel)
            .await
    }

    /// [`ask`](Self::ask) with a full [`Ask`]: the prompt, what
    /// `allow_session` remembers and the context shown with it (a wrapper
    /// of [`ask_for`](Self::ask_for)).
    pub async fn ask_with(
        &self,
        events: &dyn EventSink,
        caller: &Caller,
        spec: &ActionSpec,
        input: &Value,
        ask: Ask,
        cancel: &CancellationToken,
    ) -> Result<(), ActionError> {
        let call = AskFor {
            caller,
            action: spec.id.as_str(),
            input,
            invocation: None,
        };
        self.ask_for(events, call, ask, cancel).await
    }

    /// Asks a human whether `call` may run, as [`Ask`] describes: the one
    /// way the registry asks, which [`ask`](Self::ask),
    /// [`ask_scoped`](Self::ask_scoped) and [`ask_with`](Self::ask_with)
    /// wrap. Resolves `Ok(())` when allowed (by a session grant or an
    /// answer), `denied` when refused or expired, `cancelled` when `cancel`
    /// fires first. Emits [`Event::ApprovalRequested`] and
    /// [`Event::ApprovalResolved`] on `events`, with the call's invocation
    /// id.
    pub async fn ask_for(
        &self,
        events: &dyn EventSink,
        call: AskFor<'_>,
        ask: Ask,
        cancel: &CancellationToken,
    ) -> Result<(), ActionError> {
        let AskFor {
            caller,
            action,
            input,
            invocation,
        } = call;
        if self.is_granted_scoped(caller, action, &ask.scope) {
            return Ok(());
        }
        if self.inner.mode == BrokerMode::NoResponder {
            return Err(ActionError::denied(P::NO_RESPONDER_MESSAGE)
                .with_details(json!({ "prompt": ask.prompt, "action": action })));
        }
        if cancel.is_cancelled() {
            return Err(cancelled(action));
        }
        // Nobody to answer: a short wait (someone may be opening the app),
        // then a denial that says what to do.
        let first_wait = if self.has_responder() {
            self.inner.timeout
        } else {
            self.no_responder_timeout().min(self.inner.timeout)
        };
        let (info, rx) = self.enqueue(events, caller, action, input, invocation, ask, first_wait);
        self.wait(events, info, rx, first_wait, false, cancel).await
    }

    /// Asks the user to confirm a change only they may make (a consent that
    /// arrived from outside the app). Unlike [`ask_with`](Self::ask_with)
    /// it never uses a session grant (pass [`GrantScope::Never`]) and waits
    /// the full timeout whether or not anyone can answer right now: the
    /// user may open the app later.
    ///
    /// Returns the pending approval at once (it is already listed and
    /// announced) and a future that resolves like `ask_with`'s. The future
    /// owns what it needs; drop it to withdraw the approval. `events` is
    /// cloned into the future.
    pub fn ask_patiently<E>(
        &self,
        events: &E,
        caller: &Caller,
        action: &str,
        input: &Value,
        ask: Ask,
        cancel: CancellationToken,
    ) -> Result<(PendingApproval, BoxFuture<'static, Result<(), ActionError>>), ActionError>
    where
        E: EventSink + Clone,
    {
        if self.inner.mode == BrokerMode::NoResponder {
            return Err(ActionError::denied(P::NO_RESPONDER_MESSAGE)
                .with_details(json!({ "prompt": ask.prompt, "action": action })));
        }
        let wait = self.inner.timeout;
        let (info, rx) = self.enqueue(events, caller, action, input, None, ask, wait);
        let broker = self.clone();
        let events = events.clone();
        let pending = info.clone();
        let future =
            Box::pin(async move { broker.wait(&events, pending, rx, wait, true, &cancel).await });
        Ok((info, future))
    }

    /// Stores a pending approval and announces it.
    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        events: &dyn EventSink,
        caller: &Caller,
        action: &str,
        input: &Value,
        invocation: Option<&InvocationId>,
        ask: Ask,
        first_wait: Duration,
    ) -> (PendingApproval, oneshot::Receiver<Answer>) {
        let Ask {
            prompt,
            scope,
            context,
        } = ask;
        let created_ms = now_ms();
        let wait_ms = u64::try_from(first_wait.as_millis()).unwrap_or(u64::MAX);
        let info = PendingApproval {
            approval_id: time_ordered_id(),
            caller: caller.clone(),
            action: action.to_owned(),
            summary: prompt,
            input: P::redact_input(action, input),
            created_ms,
            expires_ms: created_ms.saturating_add(wait_ms),
            grantable: scope != GrantScope::Never,
            grant_scope: scope.key(),
            context: context.map(Box::new),
            invocation_id: invocation.cloned(),
        };
        let (tx, rx) = oneshot::channel();
        self.state().pending.insert(
            info.approval_id.clone(),
            Pending {
                info: info.clone(),
                tx,
            },
        );
        events.emit_event(Event::ApprovalRequested {
            approval_id: info.approval_id.clone(),
            caller: info.caller.clone(),
            action: info.action.clone(),
            summary: info.summary.clone(),
            input: info.input.clone(),
            created_ms: info.created_ms,
            expires_ms: info.expires_ms,
            grantable: info.grantable,
            grant_scope: info.grant_scope.clone(),
            context: info.context.clone(),
            invocation_id: info.invocation_id,
        });
        (info, rx)
    }

    /// Waits for the answer to an enqueued approval, its cancellation or
    /// its expiry. `patient`: the first wait is the whole timeout, and a
    /// missing responder doesn't change the message.
    async fn wait(
        &self,
        events: &dyn EventSink,
        info: PendingApproval,
        rx: oneshot::Receiver<Answer>,
        first_wait: Duration,
        patient: bool,
        cancel: &CancellationToken,
    ) -> Result<(), ActionError> {
        let id = info.approval_id.clone();
        let action = info.action.as_str();
        let caller = &info.caller;
        // Removes the pending entry if this future is dropped while waiting
        // (e.g. the app shut down).
        let _guard = PendingGuard {
            broker: self,
            id: &id,
        };
        let mut rx = rx;
        let mut waited = Duration::ZERO;
        let mut wait = first_wait;
        let (answer, ended) = loop {
            let sleep = self.inner.timer.sleep(wait);
            let cancelled_fut = pin!(cancel.cancelled());
            let stop = select(cancelled_fut, sleep);
            match select(rx, stop).await {
                Either::Left((answer, _)) => break (answer.ok(), None),
                Either::Right((Either::Left(((), _)), rest)) => {
                    break self
                        .finish_unanswered(&id, rest, ApprovalOutcome::Cancelled)
                        .await;
                }
                Either::Right((Either::Right(((), _)), rest)) => {
                    waited += wait;
                    // A responder showed up while we waited: give it the
                    // rest of the normal timeout.
                    if waited < self.inner.timeout && self.has_responder() {
                        wait = self.inner.timeout - waited;
                        rx = rest;
                        continue;
                    }
                    break self
                        .finish_unanswered(&id, rest, ApprovalOutcome::Expired)
                        .await;
                }
            }
        };
        if let Some(outcome) = ended {
            let no_responder =
                !patient && outcome == ApprovalOutcome::Expired && !self.has_responder();
            let reason = match outcome {
                ApprovalOutcome::Expired if no_responder => format!(
                    "nobody answered the approval to run {action} within {}: {}",
                    human_duration(waited),
                    P::NO_RESPONDER_REASON
                ),
                ApprovalOutcome::Expired => format!(
                    "the approval to run {action} expired after {} without an answer",
                    human_duration(waited)
                ),
                _ => format!("{action} was cancelled while waiting for approval"),
            };
            events.emit_event(Event::ApprovalResolved {
                approval_id: id.clone(),
                caller: caller.clone(),
                action: action.to_owned(),
                decision: outcome,
                by: None,
                reason: Some(reason.clone()),
                invocation_id: info.invocation_id,
            });
            return Err(match outcome {
                ApprovalOutcome::Cancelled => ActionError::cancelled(reason),
                // No rule suggestion here: the caller is an agent or MCP
                // client, and how to loosen the policy is the user's call.
                _ if no_responder => ActionError::denied(format!(
                    "{}\n{reason}. {}",
                    info.summary,
                    P::NO_RESPONDER_ADVICE
                ))
                .with_details(json!({
                    "approval_id": id,
                    "no_responder": true,
                    "prompt": info.summary,
                    "outcome": "expired",
                })),
                _ => ActionError::denied(format!("{reason}; {}", P::APPROVAL_HINT))
                    .with_details(json!({ "approval_id": id, "outcome": "expired" })),
            });
        }
        match answer {
            Some(Answer {
                decision: ApprovalDecision::AllowOnce | ApprovalDecision::AllowSession,
                ..
            }) => Ok(()),
            Some(Answer {
                decision: ApprovalDecision::Deny,
                reason,
            }) => {
                let message = match reason {
                    Some(reason) => format!("the user denied {action}: {reason}"),
                    None => format!("the user denied {action}"),
                };
                Err(ActionError::denied(message)
                    .with_details(json!({ "approval_id": id, "outcome": "deny" })))
            }
            // The sender is only dropped with its entry, which only `respond`
            // (which sends first) or our own guard removes.
            None => Err(ActionError::internal(format!(
                "approval {id} disappeared without an answer"
            ))),
        }
    }

    /// The wait ended without an answer. If `respond` took the entry in the
    /// meantime, its answer is (or is about to be) in `rx`, and it wins.
    async fn finish_unanswered(
        &self,
        id: &str,
        rx: oneshot::Receiver<Answer>,
        outcome: ApprovalOutcome,
    ) -> (Option<Answer>, Option<ApprovalOutcome>) {
        let ours = self.state().pending.remove(id).is_some();
        if ours {
            (None, Some(outcome))
        } else {
            (rx.await.ok(), None)
        }
    }

    /// Answers pending approval `approval_id` on behalf of `by`. Emits
    /// [`Event::ApprovalResolved`]. `allow_session` also stores a
    /// [`SessionGrant`] for the waiting caller and action. Fails with
    /// `not_found` if no approval with that id is pending. On an approval
    /// that isn't `grantable`, `allow_session` is taken as `allow_once`.
    pub fn respond(
        &self,
        events: &dyn EventSink,
        approval_id: &str,
        mut decision: ApprovalDecision,
        reason: Option<String>,
        by: &Caller,
    ) -> Result<PendingApproval, ActionError> {
        let pending = {
            let mut state = self.state();
            let pending = state.pending.remove(approval_id).ok_or_else(|| {
                ActionError::not_found(format!(
                    "no pending approval {approval_id:?}; it may have been answered, expired or cancelled"
                ))
            })?;
            if decision == ApprovalDecision::AllowSession && !pending.info.grantable {
                decision = ApprovalDecision::AllowOnce;
            }
            if decision == ApprovalDecision::AllowSession {
                let key = (
                    pending.info.caller.clone(),
                    pending.info.action.clone(),
                    pending.info.grant_scope.clone(),
                );
                state.grants.entry(key).or_insert_with(|| SessionGrant {
                    grant_id: time_ordered_id(),
                    caller: pending.info.caller.clone(),
                    action: pending.info.action.clone(),
                    scope: pending.info.grant_scope.clone(),
                    granted_by: by.clone(),
                    granted_ms: now_ms(),
                });
            }
            pending
        };
        events.emit_event(Event::ApprovalResolved {
            approval_id: approval_id.to_owned(),
            caller: pending.info.caller.clone(),
            action: pending.info.action.clone(),
            decision: decision.into(),
            by: Some(by.clone()),
            reason: reason.clone(),
            invocation_id: pending.info.invocation_id,
        });
        // The invocation may have just been dropped; nothing to do then.
        let _ = pending.tx.send(Answer { decision, reason });
        Ok(pending.info)
    }
}

fn cancelled(action: &str) -> ActionError {
    ActionError::cancelled(format!("{action} was cancelled"))
}

fn human_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 60 && secs.is_multiple_of(60) {
        let mins = secs / 60;
        format!("{mins} minute{}", if mins == 1 { "" } else { "s" })
    } else if secs >= 1 {
        format!("{secs} second{}", if secs == 1 { "" } else { "s" })
    } else {
        format!("{} ms", d.as_millis())
    }
}

/// Drops the pending entry when the waiting invocation goes away.
struct PendingGuard<'a, P> {
    broker: &'a ApprovalBroker<P>,
    id: &'a str,
}

impl<P> Drop for PendingGuard<'_, P> {
    fn drop(&mut self) {
        self.broker.state().pending.remove(self.id);
    }
}
