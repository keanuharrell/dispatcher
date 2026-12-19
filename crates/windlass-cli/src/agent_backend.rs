//! [`AgentCliBackend`]: the backend a coding agent's CLI call uses. It
//! prints a line on stderr while a call waits for the user's approval and
//! turns "nobody can answer" denials into an actionable message (and exit
//! code 3, [`approval_was_unanswerable`](crate::agent::approval_was_unanswerable)),
//! an in-process `approval_required` included ([`approval_required`]).

use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::Value;
use windlass_core::Product;
use windlass_core::action::{
    ActionError, ActionSpec, ApprovalOutcome, Caller, ErrorCode, Invocation, Job, JobId, JobState,
};
use windlass_core::events::Event;
use windlass_protocol::{Backend, EventStream, WireEvent, kernel_event};

use crate::CliApp;
use crate::agent::{is_unanswerable, mark_unanswerable};

/// The denial an agent gets when its call needed an approval nobody could
/// give: the policy's prompt, then how the user can answer. Marks the
/// process so it exits with code 3.
pub fn unanswerable(app: &CliApp, error: ActionError, embedded: bool) -> ActionError {
    mark_unanswerable();
    let prompt = error
        .details
        .as_ref()
        .and_then(|d| d.get("prompt"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let what = prompt.unwrap_or_else(|| "this call needs the user's approval".to_owned());
    let how = if embedded {
        &app.unanswerable_embedded
    } else {
        &app.unanswerable_daemon
    };
    let mut out = ActionError::denied(format!("{what}\nThe user must approve it, {how}."));
    out.details = error.details;
    out
}

/// An in-process registry without an approval broker fails an `ask` with
/// `approval_required`: nobody can answer it here either. The error keeps
/// its code (the audit log and `--json` output say `approval_required`),
/// gets the same advice as [`unanswerable`], and marks the process so it
/// exits with code 3.
pub fn approval_required(app: &CliApp, error: ActionError) -> ActionError {
    mark_unanswerable();
    with_advice(app, error)
}

fn with_advice(app: &CliApp, mut error: ActionError) -> ActionError {
    error.message = format!(
        "{}\nThe user must approve it, {}.",
        error.message, app.unanswerable_embedded
    );
    error
}

/// The backend an agent-driven CLI call uses (see the module docs).
pub struct AgentCliBackend<P: Product> {
    app: CliApp,
    inner: Arc<dyn Backend<Event = P::Event>>,
    caller: Caller,
    embedded: bool,
    product: PhantomData<fn() -> P>,
}

impl<P: Product> fmt::Debug for AgentCliBackend<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentCliBackend")
            .field("caller", &self.caller)
            .field("embedded", &self.embedded)
            .finish_non_exhaustive()
    }
}

impl<P> AgentCliBackend<P>
where
    P: Product,
    P::Event: WireEvent,
{
    /// Runs every call on `inner` as `caller`; `embedded` says whether
    /// `inner` is in-process (it denies at once instead of waiting).
    pub fn new(
        app: CliApp,
        inner: Arc<dyn Backend<Event = P::Event>>,
        caller: Caller,
        embedded: bool,
    ) -> Self {
        Self {
            app,
            inner,
            caller,
            embedded,
            product: PhantomData,
        }
    }

    fn map_error(app: &CliApp, embedded: bool, error: ActionError) -> ActionError {
        if is_unanswerable::<P>(&error) {
            unanswerable(app, error, embedded)
        } else if embedded && error.code == ErrorCode::ApprovalRequired {
            approval_required(app, error)
        } else {
            error
        }
    }

    /// A job whose approval nobody could answer gets the actionable
    /// message.
    fn map_job(app: &CliApp, mut job: Job, embedded: bool) -> Job {
        if let JobState::Failed(error) = &job.state
            && (is_unanswerable::<P>(error)
                || (embedded && error.code == ErrorCode::ApprovalRequired))
        {
            job.state = JobState::Failed(Self::map_error(app, embedded, error.clone()));
        }
        job
    }

    fn wrap<T: Send + 'static>(
        &self,
        action: String,
        call: BoxFuture<'static, Result<T, ActionError>>,
    ) -> BoxFuture<'static, Result<T, ActionError>> {
        let embedded = self.embedded;
        let app = self.app.clone();
        // An embedded host never waits (it denies at once), so only a
        // daemon's events are worth watching.
        let watch = (!embedded).then(|| (self.inner.subscribe(), self.caller.clone()));
        Box::pin(async move {
            let notice = match watch {
                Some((subscribe, caller)) => match subscribe.await {
                    Ok(stream) => Some(tokio::spawn(print_waits(
                        stream,
                        caller,
                        action,
                        app.waiting_notice.clone(),
                    ))),
                    Err(_) => None,
                },
                None => None,
            };
            let result = call.await;
            if let Some(task) = notice {
                task.abort();
            }
            result.map_err(|e| Self::map_error(&app, embedded, e))
        })
    }
}

/// Prints `notice` once per approval `caller` raises for `action`.
async fn print_waits<E: WireEvent>(
    mut stream: EventStream<E>,
    caller: Caller,
    action: String,
    notice: String,
) {
    let mut seen = HashSet::new();
    while let Some(event) = stream.next().await {
        let Ok(event) = event else { continue };
        match kernel_event(&event) {
            Some(Event::ApprovalRequested {
                approval_id,
                caller: who,
                action: what,
                context,
                ..
            }) if who == caller && what == action && seen.insert(approval_id.clone()) => {
                let rule = context
                    .map(|c| format!(" (asked by {}: {})", c.rule, c.reason))
                    .unwrap_or_default();
                eprintln!("{notice}{rule}");
            }
            Some(Event::ApprovalResolved {
                caller: who,
                decision,
                ..
            }) if who == caller && decision == ApprovalOutcome::AllowSession => {
                eprintln!("approved for this session");
            }
            _ => {}
        }
    }
}

impl<P> Backend for AgentCliBackend<P>
where
    P: Product,
    P::Event: WireEvent,
{
    type Event = P::Event;

    fn specs(&self) -> BoxFuture<'static, Result<Vec<ActionSpec>, ActionError>> {
        self.inner.specs()
    }

    fn invoke(&self, mut invocation: Invocation) -> BoxFuture<'static, Result<Value, ActionError>> {
        // In-process the invocation's caller is what the policy sees; make
        // sure it is ours whatever the command built.
        invocation.caller = self.caller.clone();
        let action = invocation.action.clone();
        let call = self.inner.invoke(invocation);
        self.wrap(action, call)
    }

    /// Like [`invoke`](Backend::invoke): the waiting line is printed for as
    /// long as this process follows the job, and [`job`](Backend::job)
    /// rewrites an unanswerable approval in its result.
    fn spawn_job(
        &self,
        mut invocation: Invocation,
    ) -> BoxFuture<'static, Result<JobId, ActionError>> {
        invocation.caller = self.caller.clone();
        let action = invocation.action.clone();
        let watch = (!self.embedded).then(|| (self.inner.subscribe(), self.caller.clone()));
        let notice = self.app.waiting_notice.clone();
        let spawn = self.inner.spawn_job(invocation);
        Box::pin(async move {
            if let Some((subscribe, caller)) = watch
                && let Ok(stream) = subscribe.await
            {
                // Detached: it ends with the process.
                drop(tokio::spawn(print_waits(stream, caller, action, notice)));
            }
            spawn.await
        })
    }

    fn jobs(&self) -> BoxFuture<'static, Result<Vec<Job>, ActionError>> {
        let embedded = self.embedded;
        let app = self.app.clone();
        let jobs = self.inner.jobs();
        Box::pin(async move {
            Ok(jobs
                .await?
                .into_iter()
                .map(|j| Self::map_job(&app, j, embedded))
                .collect())
        })
    }

    fn job(&self, id: JobId) -> BoxFuture<'static, Result<Option<Job>, ActionError>> {
        let embedded = self.embedded;
        let app = self.app.clone();
        let job = self.inner.job(id);
        Box::pin(async move { Ok(job.await?.map(|j| Self::map_job(&app, j, embedded))) })
    }

    /// Only jobs this harness started: an agent must not stop the user's
    /// (or another client's) work.
    fn cancel_job(&self, id: JobId) -> BoxFuture<'static, Result<bool, ActionError>> {
        let job = self.inner.job(id.clone());
        let cancel = self.inner.cancel_job(id.clone());
        let caller = self.caller.clone();
        let program = self.app.program;
        Box::pin(async move {
            match job.await? {
                Some(job) if job.caller == caller => cancel.await,
                Some(_) => Err(ActionError::denied(format!(
                    "job {id} wasn't started by {}; only the user can cancel it (ask them \
                     to run `{program} jobs cancel {id}`)",
                    P::caller_label(&caller)
                ))),
                None => Ok(false),
            }
        })
    }

    fn subscribe(&self) -> BoxFuture<'static, Result<EventStream<Self::Event>, ActionError>> {
        self.inner.subscribe()
    }

    fn open_workspaces(&self) -> Option<usize> {
        self.inner.open_workspaces()
    }
}

#[cfg(test)]
mod tests {
    use windlass_protocol::AppIdentity;

    use super::*;

    /// In-process, `approval_required` keeps its code (the audit log and
    /// `--json` say so) and gets the advice.
    #[test]
    fn in_process_approval_required_is_unanswerable() {
        let app = CliApp::new(
            AppIdentity::new("notes", "Notes", "NOTES", "0.1.0"),
            "notes",
            "0.1.0",
        );
        let error = with_advice(
            &app,
            ActionError::new(ErrorCode::ApprovalRequired, "approval required"),
        );
        assert_eq!(error.code, ErrorCode::ApprovalRequired);
        assert!(
            error
                .message
                .starts_with("approval required\nThe user must approve it, but no Notes daemon"),
            "{}",
            error.message
        );
    }
}
