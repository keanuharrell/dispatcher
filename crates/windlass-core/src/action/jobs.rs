//! Background jobs: invocations that run detached from the caller and report
//! progress through the event bus.
//!
//! Any action can run as a job via [`Registry::spawn_job`](super::Registry::spawn_job);
//! [`ActionSpec::long_running`](super::ActionSpec::long_running) is a hint to
//! clients that they should. The kernel stays runtime-agnostic: the caller
//! passes a [`Spawner`], which the app implements with its runtime.

use std::collections::BTreeMap;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::context::{Caller, CancellationToken};
use super::error::{ActionError, ErrorCode};
use crate::events::{Event, EventSink};

/// Runs a detached future. The app implements this with
/// `tokio::runtime::Handle::spawn`; tests can use a thread per future.
/// Closures `Fn(BoxFuture<'static, ()>)` implement it too.
pub trait Spawner: Send + Sync {
    fn spawn(&self, future: BoxFuture<'static, ()>);
}

impl<F> Spawner for F
where
    F: Fn(BoxFuture<'static, ()>) + Send + Sync,
{
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        self(future);
    }
}

/// A unique, time-ordered, ULID-like id: 36 lowercase hex digits made of 12
/// digits of Unix milliseconds, 8 of a process-wide counter, then 64 random
/// bits (so ids from different daemon runs don't collide). Ids sort by
/// creation time: within a process strictly, across restarts by millisecond.
/// Job ids and approval ids use it; so can the app's own records.
pub fn time_ordered_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let random = RandomState::new().hash_one(n);
    format!(
        "{:012x}{:08x}{:016x}",
        super::now_ms(),
        n & 0xffff_ffff,
        random
    )
}

/// Opaque, unique job id. Ids sort by creation time.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(String);

impl JobId {
    /// Time-ordered; see [`time_ordered_id`].
    fn generate() -> Self {
        Self(time_ordered_id())
    }

    /// Wraps an id received from a client. Unknown ids simply match no job.
    pub fn from_string(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A progress report from a running action. Both fields are optional.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProgressUpdate {
    pub message: Option<String>,
    /// Completion between 0.0 and 1.0, if known.
    pub fraction: Option<f32>,
}

impl ProgressUpdate {
    pub fn message(message: impl Into<String>) -> Self {
        Self {
            message: Some(message.into()),
            fraction: None,
        }
    }
    pub fn fraction(fraction: f32) -> Self {
        Self {
            message: None,
            fraction: Some(fraction),
        }
    }
}

/// Severity of a [`JobLog`](crate::events::Event::JobLog) line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

/// Where a job is, with its result once finished. Serialized as
/// `{ "state": "succeeded", "result": ... }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", content = "result", rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Running,
    Succeeded(Value),
    Failed(ActionError),
    Cancelled,
}

impl JobState {
    pub fn status(&self) -> JobStatus {
        match self {
            Self::Queued => JobStatus::Queued,
            Self::Running => JobStatus::Running,
            Self::Succeeded(_) => JobStatus::Succeeded,
            Self::Failed(_) => JobStatus::Failed,
            Self::Cancelled => JobStatus::Cancelled,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.status().is_finished()
    }
}

/// [`JobState`] without its payload, for events and listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// A snapshot of one job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: JobId,
    pub action: String,
    pub caller: Caller,
    #[serde(flatten)]
    pub state: JobState,
    /// Unix milliseconds.
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
}

struct Slot {
    job: Job,
    cancel: CancellationToken,
}

/// The table of jobs, owned by the [`Registry`](super::Registry). Cheap to
/// clone (clones share the table).
#[derive(Clone)]
pub struct JobManager {
    slots: Arc<Mutex<BTreeMap<JobId, Slot>>>,
    events: Arc<dyn EventSink>,
}

impl fmt::Debug for JobManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobManager")
            .field("jobs", &self.lock().len())
            .finish_non_exhaustive()
    }
}

impl JobManager {
    pub(crate) fn new(events: Arc<dyn EventSink>) -> Self {
        Self {
            slots: Arc::default(),
            events,
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<JobId, Slot>> {
        // The table stays consistent even if a holder panicked: every
        // mutation is a single assignment.
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A snapshot of one job.
    pub fn job(&self, id: &JobId) -> Option<Job> {
        self.lock().get(id).map(|s| s.job.clone())
    }

    /// Snapshots of every known job, oldest first.
    pub fn jobs(&self) -> Vec<Job> {
        self.lock().values().map(|s| s.job.clone()).collect()
    }

    /// Asks for cancellation. A queued job is cancelled at once; a running
    /// job's handler future is dropped at its next await point. Returns
    /// `false` if the job is unknown or already finished.
    pub fn cancel(&self, id: &JobId) -> bool {
        let finished = {
            let mut slots = self.lock();
            let Some(slot) = slots.get_mut(id) else {
                return false;
            };
            match slot.job.state {
                JobState::Queued => {
                    slot.cancel.cancel();
                    slot.job.state = JobState::Cancelled;
                    slot.job.finished_ms = Some(super::now_ms());
                    true
                }
                JobState::Running => {
                    slot.cancel.cancel();
                    false
                }
                _ => return false,
            }
        };
        if finished {
            self.events.emit_event(Event::JobFinished {
                job_id: id.clone(),
                status: JobStatus::Cancelled,
                error_code: Some(ErrorCode::Cancelled),
            });
        }
        true
    }

    /// Forgets every finished job; returns how many were removed. A daemon
    /// should call this periodically, or after clients fetched results.
    pub fn remove_finished(&self) -> usize {
        let mut slots = self.lock();
        let before = slots.len();
        slots.retain(|_, s| !s.job.state.is_finished());
        before - slots.len()
    }

    /// Forgets every job that finished before `cutoff_ms` (Unix
    /// milliseconds); returns how many were removed. The daemon calls this
    /// periodically to keep finished jobs around for a retention period.
    pub fn remove_finished_before(&self, cutoff_ms: u64) -> usize {
        let mut slots = self.lock();
        let before = slots.len();
        slots.retain(|_, s| {
            !(s.job.state.is_finished() && s.job.finished_ms.is_some_and(|t| t < cutoff_ms))
        });
        before - slots.len()
    }

    pub(crate) fn create(&self, action: &str, caller: &Caller, cancel: CancellationToken) -> JobId {
        let id = JobId::generate();
        let job = Job {
            id: id.clone(),
            action: action.to_owned(),
            caller: caller.clone(),
            state: JobState::Queued,
            created_ms: super::now_ms(),
            started_ms: None,
            finished_ms: None,
        };
        self.lock().insert(id.clone(), Slot { job, cancel });
        id
    }

    /// Queued -> Running. Returns `false` if the job was cancelled (or
    /// removed) while queued, in which case it must not run.
    pub(crate) fn start(&self, id: &JobId) -> bool {
        let (action, caller) = {
            let mut slots = self.lock();
            let Some(slot) = slots.get_mut(id) else {
                return false;
            };
            if slot.job.state != JobState::Queued {
                return false;
            }
            slot.job.state = JobState::Running;
            slot.job.started_ms = Some(super::now_ms());
            (slot.job.action.clone(), slot.job.caller.clone())
        };
        self.events.emit_event(Event::JobStarted {
            job_id: id.clone(),
            action,
            caller,
        });
        true
    }

    pub(crate) fn finish(&self, id: &JobId, result: Result<Value, ActionError>) {
        let state = match result {
            Ok(value) => JobState::Succeeded(value),
            Err(e) if e.code == ErrorCode::Cancelled => JobState::Cancelled,
            Err(e) => JobState::Failed(e),
        };
        let status = state.status();
        let error_code = match &state {
            JobState::Failed(e) => Some(e.code),
            JobState::Cancelled => Some(ErrorCode::Cancelled),
            _ => None,
        };
        {
            let mut slots = self.lock();
            if let Some(slot) = slots.get_mut(id) {
                slot.job.state = state;
                slot.job.finished_ms = Some(super::now_ms());
            }
        }
        self.events.emit_event(Event::JobFinished {
            job_id: id.clone(),
            status,
            error_code,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ids_are_unique_and_ordered() {
        let a = JobId::generate();
        let b = JobId::generate();
        assert_ne!(a, b);
        assert!(a < b);
        assert_eq!(a.as_str().len(), 36);
    }

    #[test]
    fn job_serializes_flat() {
        let job = Job {
            id: JobId::from_string("j"),
            action: "test.echo".into(),
            caller: Caller::Cli { client: "c".into() },
            state: JobState::Succeeded(json!({"ok": true})),
            created_ms: 1,
            started_ms: Some(2),
            finished_ms: Some(3),
        };
        let v = serde_json::to_value(&job).unwrap();
        assert_eq!(v["state"], "succeeded");
        assert_eq!(v["result"], json!({"ok": true}));
        assert_eq!(v["id"], "j");
        // Daemon clients read jobs back off the wire.
        assert_eq!(serde_json::from_value::<Job>(v).unwrap(), job);
        let queued = Job {
            state: JobState::Queued,
            started_ms: None,
            finished_ms: None,
            ..job
        };
        let v = serde_json::to_value(&queued).unwrap();
        assert_eq!(serde_json::from_value::<Job>(v).unwrap(), queued);
    }

    #[test]
    fn cancel_queued_job() {
        let bus = crate::events::EventBus::<Event>::new();
        let mut rx = bus.subscribe();
        let jobs = JobManager::new(Arc::new(bus));
        let id = jobs.create(
            "test.x",
            &Caller::Cli { client: "c".into() },
            CancellationToken::new(),
        );
        assert!(jobs.cancel(&id));
        assert!(!jobs.cancel(&id), "already finished");
        assert!(!jobs.start(&id), "cancelled jobs never start");
        assert_eq!(jobs.job(&id).unwrap().state, JobState::Cancelled);
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::JobFinished {
                status: JobStatus::Cancelled,
                ..
            }
        ));
        assert_eq!(jobs.remove_finished(), 1);
        assert!(jobs.jobs().is_empty());
    }

    #[test]
    fn remove_finished_before_keeps_recent_and_running_jobs() {
        let jobs = JobManager::new(Arc::new(crate::events::EventBus::<Event>::new()));
        let caller = Caller::Cli { client: "c".into() };
        let old = jobs.create("test.x", &caller, CancellationToken::new());
        let recent = jobs.create("test.x", &caller, CancellationToken::new());
        let running = jobs.create("test.x", &caller, CancellationToken::new());
        assert!(jobs.start(&running));
        jobs.finish(&old, Ok(Value::Null));
        jobs.finish(&recent, Ok(Value::Null));
        jobs.lock().get_mut(&old).unwrap().job.finished_ms = Some(1_000);
        jobs.lock().get_mut(&recent).unwrap().job.finished_ms = Some(5_000);
        assert_eq!(jobs.remove_finished_before(2_000), 1);
        assert!(jobs.job(&old).is_none());
        assert!(jobs.job(&recent).is_some());
        assert!(jobs.job(&running).is_some());
    }
}
