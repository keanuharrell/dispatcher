//! [`WeakRegistryBackend`]: the registry as a [`Backend`], held weakly.

use std::fmt;
use std::sync::{Arc, Weak};

use dispatcher_core::action::{ActionError, ActionSpec, Invocation, Job, JobId, Registry, Spawner};
use dispatcher_protocol::{EventStream, event_stream};
use futures::future::{self, BoxFuture, FutureExt};
use serde_json::Value;

/// A [`Backend`] over a registry that doesn't keep it alive. Used by the
/// `agent.run` action, which lives inside the same registry: a strong
/// handle would be a reference cycle.
#[derive(Clone)]
pub struct WeakRegistryBackend {
    registry: Weak<Registry>,
    spawner: Arc<dyn Spawner>,
}

impl fmt::Debug for WeakRegistryBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WeakRegistryBackend")
            .field("alive", &(self.registry.strong_count() > 0))
            .finish_non_exhaustive()
    }
}

impl WeakRegistryBackend {
    pub fn new(registry: &Arc<Registry>, spawner: Arc<dyn Spawner>) -> Self {
        Self {
            registry: Arc::downgrade(registry),
            spawner,
        }
    }

    fn get(&self) -> Result<Arc<Registry>, ActionError> {
        self.registry
            .upgrade()
            .ok_or_else(|| ActionError::cancelled("the host shut down"))
    }
}

impl windlass_protocol::Backend for WeakRegistryBackend {
    type Event = dispatcher_core::events::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        let specs = self.get().map(|r| r.specs());
        future::ready(specs).boxed()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        let registry = self.get();
        async move { registry?.invoke(invocation).await }.boxed()
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        let id = self.get().map(|r| r.spawn_job(invocation, &*self.spawner));
        future::ready(id).boxed()
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        future::ready(self.get().map(|r| r.job_manager().jobs())).boxed()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        future::ready(self.get().map(|r| r.job_manager().job(&id))).boxed()
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        future::ready(self.get().map(|r| r.job_manager().cancel(&id))).boxed()
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        future::ready(self.get().map(|r| event_stream(r.events().subscribe()))).boxed()
    }
}
