//! [`Host`] as a protocol [`Backend`]: embedded mode and the daemon's server
//! both talk to the host through this impl (ARCHITECTURE.md §2b).

use dispatcher_core::action::{ActionError, ActionSpec, Invocation, Job, JobId};
use dispatcher_core::state::Workspaces;
use dispatcher_protocol::{EventStream, event_stream};
use futures::future::{self, BoxFuture, FutureExt};
use serde_json::Value;

use crate::Host;

impl windlass_protocol::Backend for Host {
    type Event = dispatcher_core::events::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        future::ready(Ok(Host::specs(self))).boxed()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        Host::invoke(self, invocation).boxed()
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        future::ready(Ok(Host::spawn_job(self, invocation))).boxed()
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        future::ready(Ok(Host::jobs(self))).boxed()
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        future::ready(Ok(Host::job(self, &id))).boxed()
    }

    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        future::ready(Ok(Host::cancel_job(self, &id))).boxed()
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream, ActionError>> {
        future::ready(Ok(event_stream(Host::subscribe(self)))).boxed()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.registry()
            .services()
            .get::<Workspaces>()
            .map(|w| w.list().len())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dispatcher_core::action::Caller;
    use serde_json::json;

    use super::*;

    #[test]
    fn host_works_through_the_backend_trait() {
        let host = Host::builder()
            .memory_secrets()
            .build()
            .expect("host builds");
        let backend: Arc<dyn dispatcher_protocol::Backend> = Arc::new(host);
        let specs = futures::executor::block_on(backend.specs()).expect("specs");
        assert!(specs.iter().any(|s| s.id.as_str() == "request.send"));
        let listed = futures::executor::block_on(backend.invoke(Invocation::new(
            "workspace.list",
            json!({}),
            Caller::Cli {
                client: "test".into(),
            },
        )))
        .expect("workspace.list");
        assert_eq!(listed["workspaces"], json!([]));
        assert_eq!(backend.open_workspaces(), Some(0));
    }
}
