//! [`Backend`]: the one interface clients program against, whether the
//! actions run in-process or in the daemon (ARCHITECTURE.md §2b).

use std::fmt;
use std::sync::Arc;

use dispatcher_core::action::{
    ActionError, ActionSpec, Invocation, Job, JobId, JobState, Registry, Spawner,
};
use dispatcher_core::events::Event;
use dispatcher_core::state::Workspaces;
use futures::future::{self, BoxFuture, FutureExt};
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::wire::Lagged;

/// A stream of events. An `Err(Lagged)` item means the subscriber fell
/// behind and events were dropped; the stream continues after it.
pub type EventStream = BoxStream<'static, Result<Event, Lagged>>;

/// Everything a client can ask of Dispatcher: list and invoke actions, run
/// and manage jobs, watch events.
///
/// Two kinds of implementation exist:
/// - in-process: [`RegistryBackend`] here, and the host's `Host` later;
/// - remote: [`Client`](crate::Client), which forwards each call to the
///   daemon over the socket.
///
/// The daemon's server ([`serve`](crate::serve)) is itself generic over a
/// `Backend`, so the wire protocol is exactly this trait.
///
/// # Why every method is async
///
/// In-process, `jobs()` or `spawn_job()` return at once. Over the socket each
/// is a round trip, and a sync signature would force the client to block a
/// thread (fatal on GPUI's foreground executor) or to cache stale state. So
/// every method returns a `'static` boxed future; in-process implementations
/// return ready futures. The `'static` bound lets callers spawn the futures
/// or hand them to another executor, matching `Host::invoke` (ARCHITECTURE.md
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
    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>>;

    /// Number of open workspaces, for `daemon.status`; `None` if unknown.
    fn open_workspaces(&self) -> Option<usize> {
        None
    }
}

/// Turns a broadcast receiver (such as `EventBus::subscribe`) into an
/// [`EventStream`], reporting lag as `Err(Lagged)` instead of ending.
pub fn event_stream(receiver: broadcast::Receiver<Event>) -> EventStream {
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
/// This is enough to serve the protocol from tests or a minimal daemon. The
/// host will provide its own `Backend` (its tokio runtime as the spawner,
/// plus whatever else it owns).
#[derive(Clone)]
pub struct RegistryBackend {
    registry: Arc<Registry>,
    spawner: Arc<dyn Spawner>,
}

impl fmt::Debug for RegistryBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryBackend")
            .field("registry", &self.registry)
            .finish_non_exhaustive()
    }
}

impl RegistryBackend {
    pub fn new(registry: Arc<Registry>, spawner: Arc<dyn Spawner>) -> Self {
        Self { registry, spawner }
    }

    /// Spawns jobs on the current tokio runtime.
    ///
    /// # Panics
    ///
    /// Outside a tokio runtime (`Handle::current`).
    pub fn tokio(registry: Arc<Registry>) -> Self {
        let handle = tokio::runtime::Handle::current();
        let spawner = move |job: BoxFuture<'static, ()>| {
            handle.spawn(job);
        };
        Self::new(registry, Arc::new(spawner))
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }
}

impl Backend for RegistryBackend {
    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        let specs = self.registry.specs();
        future::ready(Ok(specs)).boxed()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        let registry = Arc::clone(&self.registry);
        async move { registry.invoke(invocation).await }.boxed()
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        let id = self.registry.spawn_job(invocation, &*self.spawner);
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

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        // Subscribe now, not when the future is polled, so nothing emitted
        // after this call is missed.
        let stream = event_stream(self.registry.events().subscribe());
        future::ready(Ok(stream)).boxed()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.registry
            .services()
            .get::<Workspaces>()
            .map(|w| w.list().len())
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
