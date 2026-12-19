//! [`Backend`]: the one interface clients program against, whether the
//! actions run in-process or in the daemon (ARCHITECTURE.md §2b).

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::{self, BoxFuture, FutureExt};
use futures::stream::{self, BoxStream, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::broadcast;
use windlass_core::Product;
use windlass_core::action::{
    ActionError, ActionSpec, Invocation, Job, JobId, JobState, Registry, Spawner,
};

use crate::wire::Lagged;

/// What a [`Backend`]'s events must be to cross the wire: a product's event
/// type ([`Product::Event`]), serialized as `{ "type": "...", ... }`.
/// Implemented for every type that fits.
pub trait WireEvent:
    Serialize + DeserializeOwned + Clone + Send + Sync + fmt::Debug + 'static
{
}

impl<T> WireEvent for T where
    T: Serialize + DeserializeOwned + Clone + Send + Sync + fmt::Debug + 'static
{
}

/// `event` as one of the kernel's own events
/// ([`windlass_core::events::Event`]: actions, jobs, approvals), or `None`
/// for a product event. A product's event type repeats the kernel's
/// variants with the same wire format, so the JSON decides.
pub fn kernel_event(event: &impl Serialize) -> Option<windlass_core::events::Event> {
    serde_json::to_value(event)
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
}

/// A stream of events. An `Err(Lagged)` item means the subscriber fell
/// behind and events were dropped; the stream continues after it.
pub type EventStream<E> = BoxStream<'static, Result<E, Lagged>>;

/// Everything a client can ask of the daemon: list and invoke actions, run
/// and manage jobs, watch events.
///
/// Two kinds of implementation exist:
/// - in-process: [`RegistryBackend`] here, or a product's own host;
/// - remote: [`Client`](crate::Client), which forwards each call to the
///   daemon over the socket.
///
/// The daemon's server ([`serve_with_config`](crate::serve_with_config)) is
/// itself generic over a `Backend`, so the wire protocol is exactly this
/// trait.
///
/// # Why every method is async
///
/// In-process, `jobs()` or `spawn_job()` return at once. Over the socket each
/// is a round trip, and a sync signature would force the client to block a
/// thread (fatal on GPUI's foreground executor) or to cache stale state. So
/// every method returns a `'static` boxed future; in-process implementations
/// return ready futures. The `'static` bound lets callers spawn the futures
/// or hand them to another executor, matching a host's `invoke` (ARCHITECTURE.md
/// §3).
///
/// Every method can fail with an [`ActionError`]: in-process only actions
/// fail, but a remote backend also fails when the daemon is unreachable
/// (code `transport`).
///
/// # Callers
///
/// In-process, [`Invocation::caller`] is used as given. Remotely, the
/// connection's caller, fixed by `initialize`, always wins: a client can't
/// claim to be someone else.
pub trait Backend: Send + Sync + 'static {
    /// The events [`subscribe`](Self::subscribe) delivers: the product's
    /// event type.
    type Event: WireEvent;

    /// Every action's spec, sorted by id.
    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>>;

    /// Runs an action and waits for its output. Cancelling
    /// [`Invocation::cancel`] ends it with a `cancelled` error.
    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>>;

    /// Starts an action as a background job and returns its id once the job
    /// exists. Pipeline failures (unknown action, bad input, denied) end the
    /// job as `failed` rather than failing this call.
    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>>;

    /// Every known job, oldest first.
    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>>;

    /// One job, or `None` if the id is unknown (or was cleaned up).
    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>>;

    /// Requests cancellation; `false` if the job is unknown or finished.
    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>>;

    /// Every event emitted from now on.
    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Self::Event>, ActionError>>;

    /// Number of open workspaces, for `daemon.status`; `None` if unknown.
    fn open_workspaces(&self) -> Option<usize> {
        None
    }
}

/// A shared backend is a backend, so an `Arc<dyn Backend<Event = E>>` can
/// be wrapped again (behind a product's own `dyn` trait, say).
impl<B: Backend + ?Sized> Backend for Arc<B> {
    type Event = B::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        (**self).specs()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        (**self).invoke(invocation)
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        (**self).spawn_job(invocation)
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        (**self).jobs()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        (**self).job(id)
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        (**self).cancel_job(id)
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Self::Event>, ActionError>> {
        (**self).subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        (**self).open_workspaces()
    }
}

/// Turns a broadcast receiver (such as `EventBus::subscribe`) into an
/// [`EventStream`], reporting lag as `Err(Lagged)` instead of ending.
pub fn event_stream<E: Clone + Send + 'static>(receiver: broadcast::Receiver<E>) -> EventStream<E> {
    stream::unfold(receiver, |mut rx| async move {
        match rx.recv().await {
            Ok(event) => Some((Ok(event), rx)),
            Err(broadcast::error::RecvError::Lagged(missed)) => Some((Err(Lagged { missed }), rx)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    })
    .boxed()
}

/// An in-process [`Backend`] over a [`Registry`], running jobs on a
/// [`Spawner`].
///
/// This is enough to serve the protocol from tests or a minimal daemon. A
/// product's host usually provides its own `Backend` (its tokio runtime as
/// the spawner, plus whatever else it owns, such as
/// [`open_workspaces`](Backend::open_workspaces)).
pub struct RegistryBackend<P: Product> {
    registry: Arc<Registry<P>>,
    spawner: Arc<dyn Spawner>,
    /// The client root of invocations that carry none.
    client_root: Option<PathBuf>,
}

impl<P: Product> Clone for RegistryBackend<P> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            spawner: Arc::clone(&self.spawner),
            client_root: self.client_root.clone(),
        }
    }
}

impl<P: Product> fmt::Debug for RegistryBackend<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryBackend")
            .field("registry", &self.registry)
            .field("client_root", &self.client_root)
            .finish_non_exhaustive()
    }
}

/// [`RegistryBackend::try_tokio`] was called outside a tokio runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "no tokio runtime is running here: build the backend inside the runtime that will run its \
     jobs (in `Runtime::block_on` or a task)"
)]
pub struct NoRuntime;

impl<P: Product> RegistryBackend<P> {
    pub fn new(registry: Arc<Registry<P>>, spawner: Arc<dyn Spawner>) -> Self {
        Self {
            registry,
            spawner,
            client_root: None,
        }
    }

    /// Spawns jobs on the current tokio runtime, or fails with [`NoRuntime`]
    /// outside one.
    pub fn try_tokio(registry: Arc<Registry<P>>) -> Result<Self, NoRuntime> {
        let handle = tokio::runtime::Handle::try_current().map_err(|_| NoRuntime)?;
        let spawner = move |job: BoxFuture<'static, ()>| {
            handle.spawn(job);
        };
        Ok(Self::new(registry, Arc::new(spawner)))
    }

    /// Spawns jobs on the current tokio runtime. Never panics: built outside
    /// a runtime, it spawns each job on the runtime current when the job is
    /// started (and, with none at all, on a thread of its own). Prefer
    /// [`try_tokio`](Self::try_tokio), which says when the runtime is missing.
    pub fn tokio(registry: Arc<Registry<P>>) -> Self {
        let handle = tokio::runtime::Handle::try_current().ok();
        let spawner = move |job: BoxFuture<'static, ()>| match handle
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
        {
            Some(handle) => drop(handle.spawn(job)),
            None => spawn_on_own_thread(job),
        };
        Self::new(registry, Arc::new(spawner))
    }

    /// Gives invocations that name no client root this one (the in-process
    /// counterpart of a daemon connection's root, `ClientInfo::root`).
    #[must_use]
    pub fn with_client_root(mut self, root: Option<PathBuf>) -> Self {
        self.client_root = root;
        self
    }

    pub fn registry(&self) -> &Arc<Registry<P>> {
        &self.registry
    }

    fn rooted(&self, mut invocation: Invocation) -> Invocation {
        if invocation.client_root.is_none() {
            invocation.client_root.clone_from(&self.client_root);
        }
        invocation
    }
}

/// Runs `job` on a current-thread runtime of its own thread: a job started
/// where no runtime exists.
fn spawn_on_own_thread(job: BoxFuture<'static, ()>) {
    let started = std::thread::Builder::new()
        .name("windlass-job".into())
        .spawn(move || {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(job),
                Err(e) => eprintln!("windlass: cannot start a runtime for a job: {e}"),
            }
        });
    if let Err(e) = started {
        eprintln!("windlass: cannot start a thread for a job: {e}");
    }
}

impl<P: Product> Backend for RegistryBackend<P>
where
    P::Event: WireEvent,
{
    type Event = P::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        let specs = self.registry.specs();
        future::ready(Ok(specs)).boxed()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        let registry = Arc::clone(&self.registry);
        let invocation = self.rooted(invocation);
        async move { registry.invoke(invocation).await }.boxed()
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        let id = self
            .registry
            .spawn_job(self.rooted(invocation), &*self.spawner);
        future::ready(Ok(id)).boxed()
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        future::ready(Ok(self.registry.job_manager().jobs())).boxed()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        future::ready(Ok(self.registry.job_manager().job(&id))).boxed()
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        future::ready(Ok(self.registry.job_manager().cancel(&id))).boxed()
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<P::Event>, ActionError>> {
        // Subscribe now, not when the future is polled, so nothing emitted
        // after this call is missed.
        let stream = event_stream(self.registry.events().subscribe());
        future::ready(Ok(stream)).boxed()
    }
}

/// Whether a job is queued or running.
pub(crate) fn is_live(job: &Job) -> bool {
    matches!(job.state, JobState::Queued | JobState::Running)
}

/// Whether a job is in the `running` state.
pub(crate) fn is_running(job: &Job) -> bool {
    matches!(job.state, JobState::Running)
}

/// Changes each invocation before a [`MapInvocation`] passes it on.
/// Implemented for every `Fn(Invocation) -> Invocation`; implement it on a
/// named type when the wrapper's type must be nameable.
pub trait InvocationMap: Send + Sync + 'static {
    fn map(&self, invocation: Invocation) -> Invocation;
}

impl<F> InvocationMap for F
where
    F: Fn(Invocation) -> Invocation + Send + Sync + 'static,
{
    fn map(&self, invocation: Invocation) -> Invocation {
        self(invocation)
    }
}

/// A backend that changes every invocation (of
/// [`invoke`](Backend::invoke) and [`spawn_job`](Backend::spawn_job)) with
/// `M` and forwards everything else to `inner` unchanged: a wrapper that
/// fills in a default or attaches something writes only the change.
///
/// ```
/// # use windlass_core::action::Invocation;
/// # use windlass_protocol::{Backend, MapInvocation};
/// # fn wrap<B: Backend>(inner: B) -> impl Backend {
/// MapInvocation::wrap(inner, |mut invocation: Invocation| {
///     if let Some(input) = invocation.input.as_object_mut() {
///         input.entry("limit").or_insert(100.into());
///     }
///     invocation
/// })
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct MapInvocation<B, M> {
    inner: B,
    map: M,
}

impl<B, M> MapInvocation<B, M> {
    /// `inner`, with every invocation changed by `map` first.
    pub fn wrap(inner: B, map: M) -> Self {
        Self { inner, map }
    }

    /// The wrapped backend.
    pub fn inner(&self) -> &B {
        &self.inner
    }

    /// What changes the invocations.
    pub fn map(&self) -> &M {
        &self.map
    }
}

impl<B: Backend, M: InvocationMap> Backend for MapInvocation<B, M> {
    type Event = B::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.inner.invoke(self.map.map(invocation))
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        self.inner.spawn_job(self.map.map(invocation))
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        self.inner.jobs()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        self.inner.job(id)
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        self.inner.cancel_job(id)
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Self::Event>, ActionError>> {
        self.inner.subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.inner.open_workspaces()
    }
}
