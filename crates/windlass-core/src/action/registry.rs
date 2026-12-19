//! [`Registry`], its builder and the invoke pipeline.

use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Instant;

use futures::future::{Either, select};
use jsonschema::Validator;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::approval::{ApprovalBroker, AskFor};
use super::approval_actions::is_approval_action;
use super::audit::{AuditOutcome, AuditRecord, AuditSink, NoopAudit};
use super::context::{ActionContext, Caller, CancellationToken, Services};
use super::error::{ActionError, RegistryError};
use super::invocation::InvocationId;
use super::jobs::{JobId, JobManager, Spawner};
use super::policy::{ApprovalPolicy, Ask, Decision, DefaultPolicy};
use super::resolve::{ResolveContext, TargetResolver};
use super::target::TargetCheck;
use super::{Action, ActionSpec, ErasedHandler, SideEffect, TypedHandler, now_ms};
use crate::Product;
use crate::events::{Event, EventBus, EventSink};
use crate::secrets::CallerSecretEnv;
use crate::text::sanitize;

/// One call to an action.
#[derive(Debug, Clone)]
pub struct Invocation {
    /// This call's id ([`InvocationId::generate`] by [`new`](Self::new)):
    /// its context, approval, events and audit record carry it.
    pub id: InvocationId,
    /// The action id (an [`ActionId`](super::ActionId) converts into it).
    /// Unknown or malformed ids yield `not_found`.
    pub action: String,
    pub input: Value,
    pub caller: Caller,
    /// Cancelling this token before or while the handler runs yields
    /// `cancelled`. A running handler's future is dropped at its next await
    /// point; handlers can also watch [`ActionContext::cancelled`].
    pub cancel: CancellationToken,
    /// The client's own secret variables, forwarded to the daemon; they
    /// replace the daemon's environment for this call
    /// ([`ActionContext::secret_store`], [`SecretStore::scoped_to_caller`](crate::secrets::SecretStore::scoped_to_caller)).
    /// Never logged or audited.
    pub secret_env: Option<CallerSecretEnv>,
    /// The directory the client works in (its workspace root, say), if it
    /// said: set once per daemon connection in the handshake, or by an
    /// in-process client. Handlers read it as
    /// [`ActionContext::client_root`], resolvers as
    /// [`ResolveContext::client_root`](super::ResolveContext::client_root).
    pub client_root: Option<PathBuf>,
}

impl Invocation {
    pub fn new(action: impl Into<String>, input: Value, caller: Caller) -> Self {
        Self {
            id: InvocationId::generate(),
            action: action.into(),
            input,
            caller,
            cancel: CancellationToken::new(),
            secret_env: None,
            client_root: None,
        }
    }

    /// Runs the call for a client working in `root`; see
    /// [`client_root`](Self::client_root).
    #[must_use]
    pub fn with_client_root(mut self, root: Option<PathBuf>) -> Self {
        self.client_root = root;
        self
    }

    /// Resolves secret variables from `env` instead of this process's
    /// environment.
    #[must_use]
    pub fn with_secret_env(mut self, env: Option<CallerSecretEnv>) -> Self {
        self.secret_env = env;
        self
    }

    /// Uses `id` instead of a fresh one, so the caller can link what the
    /// call produces to its own records.
    #[must_use]
    pub fn with_id(mut self, id: InvocationId) -> Self {
        self.id = id;
        self
    }

    /// Uses `cancel` instead of a fresh token, so the caller can cancel.
    #[must_use]
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
}

/// What the pipeline learned about a call, for its audit record.
#[derive(Debug, Default)]
struct CallMeta {
    /// The effective side effect, once the action is known.
    effect: Option<SideEffect>,
}

struct Entry {
    spec: ActionSpec,
    handler: Arc<dyn ErasedHandler>,
    input_validator: Validator,
    output_validator: Validator,
    /// `Some` for typed actions, so `invoke_typed` can check it is calling
    /// the action type it names.
    type_id: Option<TypeId>,
}

impl Entry {
    /// Checks that the input root is an object schema and compiles both
    /// validators.
    fn compile(
        spec: ActionSpec,
        handler: Arc<dyn ErasedHandler>,
        type_id: Option<TypeId>,
    ) -> Result<Self, RegistryError> {
        let id = spec.id.as_str().to_owned();
        if spec.input_schema.get("type") != Some(&json!("object")) {
            return Err(RegistryError::InvalidSchema {
                id,
                which: "input",
                message: "the root must be an object schema (\"type\": \"object\")".into(),
            });
        }
        let compile = |which: &'static str, schema: &Value| {
            jsonschema::validator_for(schema).map_err(|e| RegistryError::InvalidSchema {
                id: id.clone(),
                which,
                message: e.to_string(),
            })
        };
        let input_validator = compile("input", &spec.input_schema)?;
        let output_validator = compile("output", &spec.output_schema)?;
        Ok(Self {
            spec,
            handler,
            input_validator,
            output_validator,
            type_id,
        })
    }
}

/// The specs of the actions a registry was built with (not its runtime
/// actions), as a service every handler can read
/// (`cx.service::<ActionCatalog>()`): for actions about other actions,
/// such as `policy.test`, which needs an action's title and side effect.
#[derive(Debug, Clone, Default)]
pub struct ActionCatalog {
    specs: BTreeMap<String, ActionSpec>,
}

impl ActionCatalog {
    /// The spec of the action `id`, if the registry was built with it.
    pub fn get(&self, id: &str) -> Option<&ActionSpec> {
        self.specs.get(id)
    }

    /// Every spec, sorted by id.
    pub fn specs(&self) -> impl Iterator<Item = &ActionSpec> {
        self.specs.values()
    }
}

/// Collects actions, services, the policy, the audit sink and the event bus,
/// then produces an immutable, shareable [`Registry`].
pub struct RegistryBuilder<P: Product> {
    entries: BTreeMap<String, Arc<Entry>>,
    services: Services,
    resolvers: BTreeMap<String, Arc<dyn TargetResolver>>,
    policy: Arc<dyn ApprovalPolicy>,
    audit: Arc<dyn AuditSink>,
    events: EventBus<P::Event>,
}

impl<P: Product> RegistryBuilder<P> {
    fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            services: Services::new(),
            resolvers: BTreeMap::new(),
            policy: Arc::new(DefaultPolicy),
            audit: Arc::new(NoopAudit),
            events: EventBus::new(),
        }
    }

    /// Adds a shared service, available to handlers via
    /// [`ActionContext::service`].
    #[must_use]
    pub fn service<T: Any + Send + Sync>(mut self, value: T) -> Self {
        self.services.insert(value);
        self
    }

    /// `&mut` form of [`service`](Self::service), for module registration
    /// functions.
    pub fn insert_service<T: Any + Send + Sync>(&mut self, value: T) -> &mut Self {
        self.services.insert(value);
        self
    }

    /// [`insert_service`](Self::insert_service) for a value that is already
    /// shared (the app keeps a handle to it).
    pub fn insert_service_arc<T: Any + Send + Sync>(&mut self, value: Arc<T>) -> &mut Self {
        self.services.insert_arc(value);
        self
    }

    /// The service of type `T` inserted so far, if any. Module registration
    /// functions use it to share a service another module or the app
    /// already installed, e.g. to add to a shared collection.
    pub fn get_service<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.services.get::<T>()
    }

    /// Replaces the approval policy (default: [`DefaultPolicy`]). The
    /// policy's [shared services](ApprovalPolicy::shared_services) (its
    /// rules, say) are installed too, each unless one of its type is
    /// installed already, so actions see them; so are its
    /// [resolvers](ApprovalPolicy::resolvers), each unless its action has
    /// one already.
    #[must_use]
    pub fn policy(self, policy: impl ApprovalPolicy + 'static) -> Self {
        self.shared_policy(Arc::new(policy))
    }

    /// [`policy`](Self::policy) for a policy the caller keeps a handle to
    /// (to share it with another registry or wrap it later).
    #[must_use]
    pub fn shared_policy(mut self, policy: Arc<dyn ApprovalPolicy>) -> Self {
        self.services.extend_missing(&policy.shared_services());
        for (action, resolver) in policy.resolvers() {
            self.resolvers.entry(action).or_insert(resolver);
        }
        self.policy = policy;
        self
    }

    /// Resolves `action`'s target before the policy decides on a call
    /// ([`TargetResolver`]), replacing any resolver it had.
    pub fn resolver(
        &mut self,
        action: impl Into<String>,
        resolver: impl TargetResolver + 'static,
    ) -> &mut Self {
        self.resolvers.insert(action.into(), Arc::new(resolver));
        self
    }

    /// Replaces the audit sink (default: [`NoopAudit`]).
    #[must_use]
    pub fn audit(self, audit: impl AuditSink + 'static) -> Self {
        self.shared_audit(Arc::new(audit))
    }

    /// [`audit`](Self::audit) for a sink the caller keeps a handle to (to
    /// flush it, or to record into it from elsewhere too).
    #[must_use]
    pub fn shared_audit(mut self, audit: Arc<dyn AuditSink>) -> Self {
        self.audit = audit;
        self
    }

    /// Installs `broker` as the [`ApprovalBroker`] service, so
    /// [`Decision::Ask`] waits for an answer instead of failing with
    /// `approval_required`.
    #[must_use]
    pub fn approvals(mut self, broker: ApprovalBroker<P>) -> Self {
        self.services.insert(broker);
        self
    }

    /// Uses an existing event bus (default: a new one).
    #[must_use]
    pub fn events(mut self, events: EventBus<P::Event>) -> Self {
        self.events = events;
        self
    }

    /// Registers a typed action. Fails on a bad id, a duplicate id or a
    /// schema that doesn't compile (or whose input root isn't an object).
    pub fn register<A: Action>(&mut self, action: A) -> Result<&mut Self, RegistryError> {
        let spec = ActionSpec::of::<A>()?;
        let handler = Arc::new(TypedHandler(Arc::new(action)));
        self.insert(spec, handler, Some(TypeId::of::<A>()))
    }

    /// [`register`](Self::register), with the spec passed through `adjust`
    /// first: for an action shared between products whose schema texts
    /// name something product-specific (a path, say). The checks run on
    /// the adjusted spec.
    pub fn register_adjusted<A: Action>(
        &mut self,
        action: A,
        adjust: impl FnOnce(&mut ActionSpec),
    ) -> Result<&mut Self, RegistryError> {
        let mut spec = ActionSpec::of::<A>()?;
        adjust(&mut spec);
        let handler = Arc::new(TypedHandler(Arc::new(action)));
        self.insert(spec, handler, Some(TypeId::of::<A>()))
    }

    /// Registers an action whose schemas are only known at runtime (MCP
    /// client tools, WASM plugins). Same checks as [`register`](Self::register).
    pub fn register_dynamic(
        &mut self,
        spec: ActionSpec,
        handler: Arc<dyn ErasedHandler>,
    ) -> Result<&mut Self, RegistryError> {
        self.insert(spec, handler, None)
    }

    fn insert(
        &mut self,
        spec: ActionSpec,
        handler: Arc<dyn ErasedHandler>,
        type_id: Option<TypeId>,
    ) -> Result<&mut Self, RegistryError> {
        let id = spec.id.as_str().to_owned();
        if self.entries.contains_key(&id) {
            return Err(RegistryError::Duplicate(id));
        }
        let entry = Entry::compile(spec, handler, type_id)?;
        self.entries.insert(id, Arc::new(entry));
        Ok(self)
    }

    /// Freezes the registry. `invoke` takes `&self`, so share the result
    /// across threads and tasks freely. Installs the [`ActionCatalog`]
    /// service.
    pub fn build(self) -> Arc<Registry<P>> {
        let events = Arc::new(self.events);
        let mut services = self.services;
        services.insert(ActionCatalog {
            specs: self
                .entries
                .iter()
                .map(|(id, entry)| (id.clone(), entry.spec.clone()))
                .collect(),
        });
        Arc::new(Registry {
            entries: self.entries,
            runtime: RwLock::default(),
            services,
            resolvers: self.resolvers,
            policy: self.policy,
            audit: self.audit,
            jobs: JobManager::new(events.clone()),
            events,
            product: PhantomData,
        })
    }
}

impl<P: Product> fmt::Debug for RegistryBuilder<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryBuilder")
            .field("actions", &self.entries.keys().collect::<Vec<_>>())
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

/// The set of registered actions plus everything the pipeline needs.
///
/// The actions registered on the [`RegistryBuilder`] are fixed once
/// [`build`](RegistryBuilder::build) returns. A second, small table holds
/// **runtime actions**, added and removed after the build by modules whose
/// actions come and go (MCP client tools): see
/// [`register_runtime`](Self::register_runtime),
/// [`unregister_runtime`](Self::unregister_runtime) and
/// [`replace_runtime`](Self::replace_runtime). Lookups check the built table
/// first, and a runtime action can't take a built action's id. Every change
/// emits [`Event::ActionsChanged`].
///
/// `P` is the app it serves: its event type and the words it shows.
pub struct Registry<P: Product> {
    entries: BTreeMap<String, Arc<Entry>>,
    /// Runtime actions. Lock held only for map operations, never across an
    /// await.
    runtime: RwLock<BTreeMap<String, Arc<Entry>>>,
    services: Services,
    resolvers: BTreeMap<String, Arc<dyn TargetResolver>>,
    policy: Arc<dyn ApprovalPolicy>,
    audit: Arc<dyn AuditSink>,
    events: Arc<EventBus<P::Event>>,
    jobs: JobManager,
    product: PhantomData<fn() -> P>,
}

impl<P: Product> fmt::Debug for Registry<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("actions", &self.entries.keys().collect::<Vec<_>>())
            .field("runtime_actions", &self.runtime_ids())
            .field("services", &self.services)
            .finish_non_exhaustive()
    }
}

impl<P: Product> Registry<P> {
    pub fn builder() -> RegistryBuilder<P> {
        RegistryBuilder::new()
    }

    /// Every spec, built and runtime, sorted by id. Owned, because runtime
    /// actions may change while the caller holds the list.
    pub fn specs(&self) -> Vec<ActionSpec> {
        let runtime = self.read_runtime();
        let mut specs: Vec<ActionSpec> = self
            .entries
            .values()
            .chain(runtime.values())
            .map(|e| e.spec.clone())
            .collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
    }

    /// One action's spec, built or runtime.
    pub fn spec(&self, id: &str) -> Option<ActionSpec> {
        self.entry(id).map(|e| e.spec.clone())
    }

    /// Adds a runtime action (see the type docs). The checks of
    /// [`RegistryBuilder::register_dynamic`] apply, and an id already taken
    /// by a built or runtime action is a [`RegistryError::Duplicate`].
    /// Emits [`Event::ActionsChanged`].
    pub fn register_runtime(
        &self,
        spec: ActionSpec,
        handler: Arc<dyn ErasedHandler>,
    ) -> Result<(), RegistryError> {
        let id = spec.id.as_str().to_owned();
        let entry = Arc::new(Entry::compile(spec, handler, None)?);
        {
            let mut runtime = self.write_runtime();
            if self.entries.contains_key(&id) || runtime.contains_key(&id) {
                return Err(RegistryError::Duplicate(id));
            }
            runtime.insert(id.clone(), entry);
        }
        self.actions_changed(vec![id], Vec::new());
        Ok(())
    }

    /// Removes a runtime action and returns whether it existed. Built
    /// actions can't be removed. Invocations already running finish
    /// normally. Emits [`Event::ActionsChanged`] when something was removed.
    pub fn unregister_runtime(&self, id: &str) -> bool {
        let removed = self.write_runtime().remove(id).is_some();
        if removed {
            self.actions_changed(Vec::new(), vec![id.to_owned()]);
        }
        removed
    }

    /// Atomically replaces every runtime action whose id starts with
    /// `prefix` with `actions`, so a module can swap a whole group (one MCP
    /// server's tools after a re-list or a reconnect). An empty `actions`
    /// removes the group.
    ///
    /// Every new action is checked first, and on an error nothing changes.
    /// An id outside the group that is already taken is a `Duplicate`.
    /// Handlers are always replaced. [`Event::ActionsChanged`] is emitted
    /// only if some spec was added, removed or changed; a changed id is
    /// listed under both `removed` and `added`.
    pub fn replace_runtime(
        &self,
        prefix: &str,
        actions: Vec<(ActionSpec, Arc<dyn ErasedHandler>)>,
    ) -> Result<(), RegistryError> {
        let mut new: BTreeMap<String, Arc<Entry>> = BTreeMap::new();
        for (spec, handler) in actions {
            let id = spec.id.as_str().to_owned();
            if self.entries.contains_key(&id) || new.contains_key(&id) {
                return Err(RegistryError::Duplicate(id));
            }
            new.insert(id, Arc::new(Entry::compile(spec, handler, None)?));
        }
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        {
            let mut runtime = self.write_runtime();
            if let Some(id) = new
                .keys()
                .find(|id| !id.starts_with(prefix) && runtime.contains_key(*id))
            {
                return Err(RegistryError::Duplicate(id.clone()));
            }
            let old: Vec<String> = runtime
                .keys()
                .filter(|id| id.starts_with(prefix))
                .cloned()
                .collect();
            for id in &old {
                let Some(before) = runtime.remove(id) else {
                    continue;
                };
                match new.get(id) {
                    None => removed.push(id.clone()),
                    Some(after) if after.spec != before.spec => {
                        removed.push(id.clone());
                        added.push(id.clone());
                    }
                    Some(_) => {}
                }
            }
            for (id, entry) in new {
                if !old.contains(&id) {
                    added.push(id.clone());
                }
                runtime.insert(id, entry);
            }
        }
        if !added.is_empty() || !removed.is_empty() {
            added.sort();
            removed.sort();
            self.actions_changed(added, removed);
        }
        Ok(())
    }

    /// The runtime actions' ids, sorted.
    pub fn runtime_ids(&self) -> Vec<String> {
        self.read_runtime().keys().cloned().collect()
    }

    fn entry(&self, id: &str) -> Option<Arc<Entry>> {
        match self.entries.get(id) {
            Some(entry) => Some(Arc::clone(entry)),
            None => self.read_runtime().get(id).cloned(),
        }
    }

    fn read_runtime(&self) -> RwLockReadGuard<'_, BTreeMap<String, Arc<Entry>>> {
        self.runtime.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_runtime(&self) -> RwLockWriteGuard<'_, BTreeMap<String, Arc<Entry>>> {
        self.runtime.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn actions_changed(&self, added: Vec<String>, removed: Vec<String>) {
        self.events
            .emit_event(Event::ActionsChanged { added, removed });
    }

    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn events(&self) -> &EventBus<P::Event> {
        &self.events
    }

    /// The background jobs table: `job(id)`, `jobs()`, `cancel(id)`.
    pub fn job_manager(&self) -> &JobManager {
        &self.jobs
    }

    /// Runs the pipeline: lookup, input validation, approval policy (waiting
    /// on the [`ApprovalBroker`] service for an `Ask`, if one is installed), handler,
    /// (debug builds) output validation, event, audit record.
    ///
    /// The returned future borrows `self`; with an `Arc<Registry>`, clone the
    /// `Arc` into an `async move` block to get a `'static` future.
    pub async fn invoke(&self, invocation: Invocation) -> Result<Value, ActionError> {
        self.invoke_inner(invocation, None, None).await
    }

    /// Starts `invocation` as a background job on `spawner` and returns its
    /// id at once. The job runs the same pipeline as [`invoke`](Self::invoke)
    /// (a lookup, validation or policy failure ends it as `Failed`), and its
    /// handler can report through [`ActionContext::progress`] and
    /// [`ActionContext::log`]. Emits `JobStarted` when it begins running and
    /// `JobFinished` when it ends; fetch the result with
    /// [`JobManager::job`]. The invocation's cancel token becomes the job's.
    pub fn spawn_job(self: &Arc<Self>, invocation: Invocation, spawner: &dyn Spawner) -> JobId {
        let id = self.jobs.create(
            &invocation.action,
            &invocation.caller,
            invocation.cancel.clone(),
        );
        let registry = Arc::clone(self);
        let job = id.clone();
        spawner.spawn(Box::pin(async move {
            if !registry.jobs.start(&job) {
                return;
            }
            let result = registry
                .invoke_inner(invocation, None, Some(job.clone()))
                .await;
            registry.jobs.finish(&job, result);
        }));
        id
    }

    /// Typed convenience over [`invoke`](Self::invoke): serializes the input,
    /// runs the same pipeline (validation, policy, events, audit) and
    /// deserializes the output.
    pub async fn invoke_typed<A>(
        &self,
        input: A::Input,
        caller: Caller,
    ) -> Result<A::Output, ActionError>
    where
        A: Action,
        A::Input: Serialize,
        A::Output: DeserializeOwned,
    {
        let input = serde_json::to_value(input).map_err(|e| {
            ActionError::invalid_input(format!("cannot serialize input of {}: {e}", A::ID))
        })?;
        let invocation = Invocation::new(A::ID, input, caller);
        let output = self
            .invoke_inner(invocation, Some(TypeId::of::<A>()), None)
            .await?;
        serde_json::from_value(output).map_err(|e| {
            ActionError::internal(format!("cannot deserialize output of {}: {e}", A::ID))
        })
    }

    async fn invoke_inner(
        &self,
        invocation: Invocation,
        expected_type: Option<TypeId>,
        job: Option<JobId>,
    ) -> Result<Value, ActionError> {
        let ts = now_ms();
        let started = Instant::now();
        let mut meta = CallMeta::default();
        let result = self.run(&invocation, expected_type, job, &mut meta).await;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let Invocation {
            id: invocation_id,
            action,
            input,
            caller,
            ..
        } = invocation;
        let outcome = match &result {
            Ok(_) => {
                self.events.emit_event(Event::ActionCompleted {
                    id: action.clone(),
                    caller: caller.clone(),
                    duration_ms,
                    invocation_id: Some(invocation_id),
                });
                AuditOutcome::Completed
            }
            Err(e) => {
                self.events.emit_event(Event::ActionFailed {
                    id: action.clone(),
                    caller: caller.clone(),
                    code: e.code,
                    invocation_id: Some(invocation_id),
                });
                AuditOutcome::Failed {
                    code: e.code,
                    message: e.message.clone(),
                }
            }
        };
        self.audit.record(&AuditRecord {
            ts,
            caller,
            action,
            input,
            outcome,
            duration_ms,
            effect: meta.effect,
            invocation_id: Some(invocation_id),
        });
        result
    }

    async fn run(
        &self,
        inv: &Invocation,
        expected_type: Option<TypeId>,
        job: Option<JobId>,
        meta: &mut CallMeta,
    ) -> Result<Value, ActionError> {
        // 1. Lookup.
        let entry = self
            .entry(&inv.action)
            .ok_or_else(|| ActionError::not_found(format!("no action named {:?}", inv.action)))?;
        if let Some(expected) = expected_type
            && entry.type_id != Some(expected)
        {
            return Err(ActionError::internal(format!(
                "action {} is registered with a different handler type",
                inv.action
            )));
        }

        // 2. Validate input.
        let errors: Vec<Value> = entry
            .input_validator
            .iter_errors(&inv.input)
            .map(|e| json!({ "path": e.instance_path().as_str(), "message": e.to_string() }))
            .collect();
        if !errors.is_empty() {
            return Err(ActionError::invalid_input(format!(
                "input for {} does not match its schema ({} error{})",
                inv.action,
                errors.len(),
                if errors.len() == 1 { "" } else { "s" }
            ))
            .with_details(Value::Array(errors)));
        }

        // 3. The action's target, then the approval policy, then the
        // action's own hook: a sensitive change by an agent or MCP client is
        // asked every time. A deny always wins.
        let target = match self.resolvers.get(entry.spec.id.as_str()) {
            Some(resolver) => {
                let rcx = ResolveContext::new(&inv.caller, &entry.spec, &self.services, &inv.id)
                    .with_client_root(inv.client_root.as_deref());
                let resolve = resolver.resolve(&rcx, &inv.input);
                match select(resolve, pin!(inv.cancel.cancelled())).await {
                    Either::Left((result, _)) => result?,
                    Either::Right(((), _)) => {
                        return Err(ActionError::cancelled(format!(
                            "{} was cancelled",
                            inv.action
                        )));
                    }
                }
            }
            None => TargetCheck::NotApplicable,
        };
        // The policy sees the call's effective side effect: the stronger
        // of the declared one and the resolved target's.
        let declared = entry.spec.side_effect;
        let effective = target.effective(declared);
        let spec: Cow<'_, ActionSpec> = if effective == declared {
            Cow::Borrowed(&entry.spec)
        } else {
            let mut spec = entry.spec.clone();
            spec.side_effect = effective;
            Cow::Owned(spec)
        };
        let (mut decision, policy_check) =
            self.policy.decide(&inv.caller, &spec, &inv.input, target);
        // Whatever the policy says, only the user answers approvals, or an
        // agent could approve its own call.
        if inv.caller.is_agent()
            && is_approval_action(&inv.action)
            && !matches!(decision, Decision::Deny(_))
        {
            decision = Decision::Deny(format!(
                "{} cannot run {}: approvals are answered by the user only",
                P::caller_label(&inv.caller),
                inv.action
            ));
        }
        meta.effect = Some(policy_check.effective(effective));
        if !matches!(decision, Decision::Deny(_))
            && inv.caller.is_agent()
            && let Some(what) = entry.handler.always_ask(&inv.input)
        {
            let base = decision.prompt().map_or_else(
                || {
                    format!(
                        "{} wants to run {} ({})",
                        P::caller_label(&inv.caller),
                        inv.action,
                        entry.spec.title
                    )
                },
                str::to_owned,
            );
            // Asked every time: nothing is remembered.
            decision = Ask::scoped(sanitize(&format!("{base}: {what}"), 1200), None).into();
        }
        let ask = match decision {
            Decision::Deny(reason) => return Err(ActionError::denied(reason)),
            decision => decision.into_ask(),
        };
        if let Some(ask) = ask {
            match self.services.get::<ApprovalBroker<P>>() {
                Some(broker) => {
                    let call = AskFor {
                        caller: &inv.caller,
                        action: spec.id.as_str(),
                        input: &inv.input,
                        invocation: Some(&inv.id),
                    };
                    broker
                        .ask_for(&*self.events, call, ask, &inv.cancel)
                        .await?;
                }
                None => {
                    let prompt = ask.prompt;
                    return Err(ActionError::approval_required(prompt.clone())
                        .with_details(json!({ "prompt": prompt })));
                }
            }
        }

        // 4. Handler, raced against cancellation.
        let cancelled = || ActionError::cancelled(format!("{} was cancelled", inv.action));
        if inv.cancel.is_cancelled() {
            return Err(cancelled());
        }
        let cx = ActionContext::new(
            entry.spec.id.clone(),
            inv.caller.clone(),
            self.services.clone(),
            Arc::clone(&self.events) as Arc<dyn EventSink>,
            inv.cancel.clone(),
            job,
        )
        .with_invocation(inv.id)
        .with_client_root(inv.client_root.clone())
        .with_policy_check(policy_check)
        .with_secret_env(inv.secret_env.clone().map(|mut env| {
            // Whatever the client sent, only the app's own secret variables
            // reach the handler.
            env.retain_prefix(P::SECRET_ENV_PREFIX);
            env
        }));
        let handler = entry.handler.call(cx, inv.input.clone());
        let output = match select(handler, pin!(inv.cancel.cancelled())).await {
            Either::Left((result, _)) => result?,
            Either::Right(((), _)) => return Err(cancelled()),
        };

        if cfg!(debug_assertions) {
            let errors: Vec<Value> = entry
                .output_validator
                .iter_errors(&output)
                .map(|e| json!({ "path": e.instance_path().as_str(), "message": e.to_string() }))
                .collect();
            if !errors.is_empty() {
                return Err(ActionError::internal(format!(
                    "output of {} does not match its output schema",
                    inv.action
                ))
                .with_details(Value::Array(errors)));
            }
        }
        Ok(output)
    }
}
