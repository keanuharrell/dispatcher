//! [`WithWorkspace`]: fills in a call's `workspace` from the client's
//! current directory. One daemon serves every workspace of the user, so a
//! daemon call must name its own; the CLI and `notes mcp` pass the one
//! they were started in.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::Value;
use windlass_core::action::{ActionError, ActionSpec, Invocation, Job, JobId};
use windlass_protocol::{Backend, EventStream};

use crate::Event;

pub type DynBackend = Arc<dyn Backend<Event = Event>>;

/// The field every `note.*` input has.
pub const WORKSPACE_FIELD: &str = "workspace";

#[derive(Clone)]
pub struct WithWorkspace {
    inner: DynBackend,
    root: Option<String>,
}

impl std::fmt::Debug for WithWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithWorkspace")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl WithWorkspace {
    pub fn new(inner: DynBackend, root: Option<String>) -> Self {
        Self { inner, root }
    }

    fn fill(&self, mut invocation: Invocation) -> Invocation {
        if let Some(root) = &self.root
            && invocation.action.starts_with("note.")
            && let Value::Object(input) = &mut invocation.input
        {
            input
                .entry(WORKSPACE_FIELD)
                .or_insert_with(|| Value::String(root.clone()));
        }
        invocation
    }
}

impl Backend for WithWorkspace {
    type Event = Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        self.inner.invoke(self.fill(invocation))
    }

    fn spawn_job(&self, invocation: Invocation) -> BoxFuture<'static, Result<JobId, ActionError>> {
        self.inner.spawn_job(self.fill(invocation))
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

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Event>, ActionError>> {
        self.inner.subscribe()
    }
}
