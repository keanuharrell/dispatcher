//! What a handler gets besides its input: [`ActionContext`], with the shared
//! [`Services`], the [`Caller`], the event bus and a [`CancellationToken`].

use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::error::ActionError;
use super::id::ActionId;
use super::invocation::InvocationId;
use super::jobs::{JobId, LogLevel, ProgressUpdate};
use super::target::TargetCheck;
use crate::events::{Event, EventSink};
use crate::secrets::{CallerSecretEnv, SecretStore};

/// Who is invoking an action. Recorded in events and the audit log, and the
/// main input of the approval policy.
///
/// Every variant carries the identity of the connected client, because one
/// long-lived daemon serves many GUI windows, CLI processes and MCP clients.
///
/// Serialized as `{ "kind": "agent", "session": "..." }`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    /// The desktop app (palette, keybinding, button); `client` identifies
    /// the window or app connection.
    Ui { client: String },
    /// The app's CLI; `client` identifies the CLI process/connection.
    Cli { client: String },
    /// The built-in agent, in a given chat session.
    Agent { session: String },
    /// An external MCP client, identified by its client name.
    Mcp { client: String },
    /// A coding agent running the app's CLI through its shell tool,
    /// detected by the CLI from the environment its harness sets
    /// (`CLAUDECODE`, `CODEX_SANDBOX`, `CURSOR_AGENT`, ...). `harness` names
    /// it (`claude-code`, `codex`, `cursor`, ...). Gets the same policy as
    /// an MCP client; one harness's CLI calls share session grants.
    /// Detection is best effort: this is a label, not authentication.
    AgentCli { harness: String },
}

impl Caller {
    /// Whether this is one of the user's own clients (the app, or the CLI
    /// run by the user), which the policy lets run anything. Everything
    /// else (the built-in agent, MCP clients, agent-driven CLI calls) goes
    /// through the rules.
    pub fn acts_for_user(&self) -> bool {
        matches!(self, Self::Ui { .. } | Self::Cli { .. })
    }

    /// The opposite of [`acts_for_user`](Self::acts_for_user): an agent,
    /// an MCP client or an agent-driven CLI call.
    pub fn is_agent(&self) -> bool {
        !self.acts_for_user()
    }
}

/// A type map of shared services (app state, secret store, ...), keyed by
/// the concrete type `T`.
///
/// Services are inserted while the registry is built and are immutable
/// afterwards; cloning is cheap (one `Arc`). To share a trait object, insert
/// the `Arc<dyn Trait>` itself (the key is then `Arc<dyn Trait>`) or wrap it in
/// a sized newtype:
///
/// ```
/// # use std::sync::Arc;
/// # use windlass_core::action::Services;
/// trait Clock: Send + Sync { fn now(&self) -> u64; }
/// struct Fixed;
/// impl Clock for Fixed { fn now(&self) -> u64 { 7 } }
///
/// let mut services = Services::new();
/// services.insert::<Arc<dyn Clock>>(Arc::new(Fixed));
/// let clock = services.get::<Arc<dyn Clock>>().unwrap();
/// assert_eq!(clock.now(), 7);
/// ```
#[derive(Clone, Default)]
pub struct Services {
    map: Arc<HashMap<TypeId, Entry>>,
}

#[derive(Clone)]
struct Entry {
    name: &'static str,
    value: Arc<dyn Any + Send + Sync>,
}

impl Services {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts `value`, replacing any previous service of the same type.
    pub fn insert<T: Any + Send + Sync>(&mut self, value: T) {
        self.insert_arc(Arc::new(value));
    }

    /// Inserts an already shared value.
    pub fn insert_arc<T: Any + Send + Sync>(&mut self, value: Arc<T>) {
        Arc::make_mut(&mut self.map).insert(
            TypeId::of::<T>(),
            Entry {
                name: type_name::<T>(),
                value,
            },
        );
    }

    /// The service of type `T`, if one was inserted.
    pub fn get<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.map
            .get(&TypeId::of::<T>())
            .and_then(|e| Arc::clone(&e.value).downcast::<T>().ok())
    }

    pub fn contains<T: Any + Send + Sync>(&self) -> bool {
        self.map.contains_key(&TypeId::of::<T>())
    }

    /// Adds every service of `other` whose type isn't here yet.
    pub fn extend_missing(&mut self, other: &Services) {
        if other.map.keys().all(|k| self.map.contains_key(k)) {
            return;
        }
        let map = Arc::make_mut(&mut self.map);
        for (key, entry) in other.map.iter() {
            map.entry(*key).or_insert_with(|| entry.clone());
        }
    }
}

impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<_> = self.map.values().map(|e| e.name).collect();
        names.sort_unstable();
        f.debug_struct("Services").field("types", &names).finish()
    }
}

/// A cooperative cancellation flag. Clones share the flag.
///
/// Built on `tokio::sync::watch`, so it works on any executor.
#[derive(Debug, Clone)]
pub struct CancellationToken {
    tx: Arc<watch::Sender<bool>>,
}

impl CancellationToken {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// Marks the token cancelled and wakes every [`cancelled`](Self::cancelled) waiter.
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once the token is cancelled. Race it against the handler's
    /// work (e.g. with `futures::future::select`) to stop early.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        // `wait_for` only errors if the sender is dropped, and we hold it.
        let _ = rx.wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

/// Passed to every handler invocation.
#[derive(Debug, Clone)]
pub struct ActionContext {
    action: ActionId,
    caller: Caller,
    services: Services,
    events: Arc<dyn EventSink>,
    cancel: CancellationToken,
    job: Option<JobId>,
    invocation: InvocationId,
    /// The target the approval policy decided on.
    policy_check: Arc<TargetCheck>,
    secret_env: Option<CallerSecretEnv>,
    client_root: Option<PathBuf>,
}

impl ActionContext {
    pub(crate) fn new(
        action: ActionId,
        caller: Caller,
        services: Services,
        events: Arc<dyn EventSink>,
        cancel: CancellationToken,
        job: Option<JobId>,
    ) -> Self {
        Self {
            action,
            caller,
            services,
            events,
            cancel,
            job,
            invocation: InvocationId::generate(),
            policy_check: Arc::new(TargetCheck::NotApplicable),
            secret_env: None,
            client_root: None,
        }
    }

    pub(crate) fn with_client_root(mut self, root: Option<PathBuf>) -> Self {
        self.client_root = root;
        self
    }

    /// The directory the client works in, if it said
    /// ([`Invocation::client_root`](super::Invocation::client_root)): a
    /// daemon serving many workspaces scopes the call to this one.
    pub fn client_root(&self) -> Option<&Path> {
        self.client_root.as_deref()
    }

    pub(crate) fn with_invocation(mut self, id: InvocationId) -> Self {
        self.invocation = id;
        self
    }

    /// This call's id: its approval, events and audit record carry it too.
    pub fn invocation_id(&self) -> InvocationId {
        self.invocation
    }

    pub(crate) fn with_policy_check(mut self, check: TargetCheck) -> Self {
        self.policy_check = Arc::new(check);
        self
    }

    /// What the approval policy found out about this invocation's target.
    pub fn policy_check(&self) -> &TargetCheck {
        &self.policy_check
    }

    /// The target the approval policy evaluated (and a human may have
    /// approved) for this invocation, as the product's type `T`. A handler
    /// compares it with what it is about to do.
    pub fn approved_target<T: Any>(&self) -> Option<&T> {
        self.policy_check.target()?.get::<T>()
    }

    pub(crate) fn with_secret_env(mut self, env: Option<CallerSecretEnv>) -> Self {
        self.secret_env = env;
        self
    }

    /// The secret store as this call sees it: the `Arc<dyn SecretStore>`
    /// service, with secret variables read from the caller's forwarded ones
    /// instead of this process's when the client sent them
    /// ([`SecretStore::scoped_to_caller`]). Actions that resolve secrets use
    /// this rather than the raw service.
    pub fn secret_store(&self) -> Result<Arc<dyn SecretStore>, ActionError> {
        let store = Arc::clone(&*self.service::<Arc<dyn SecretStore>>()?);
        Ok(match &self.secret_env {
            Some(env) => store.scoped_to_caller(env).unwrap_or(store),
            None => store,
        })
    }

    /// The secret variables the client forwarded with this call, already
    /// limited to the app's prefix
    /// ([`Product::SECRET_ENV_PREFIX`](crate::Product::SECRET_ENV_PREFIX)).
    /// Prefer [`secret_store`](Self::secret_store).
    pub fn caller_secret_env(&self) -> Option<&CallerSecretEnv> {
        self.secret_env.as_ref()
    }

    /// The shared service of type `T`, or an `internal` error naming the type
    /// if the app didn't install it.
    pub fn service<T: Any + Send + Sync>(&self) -> Result<Arc<T>, ActionError> {
        self.services.get::<T>().ok_or_else(|| {
            ActionError::internal(format!(
                "service {} is not available to action {}",
                type_name::<T>(),
                self.action
            ))
        })
    }

    /// All services.
    pub fn services(&self) -> &Services {
        &self.services
    }

    /// The id of the action being run.
    pub fn action(&self) -> &ActionId {
        &self.action
    }

    pub fn caller(&self) -> &Caller {
        &self.caller
    }

    /// Where kernel events go. The product gets its own bus back with
    /// [`event_bus`](Self::event_bus).
    pub fn event_sink(&self) -> &dyn EventSink {
        &*self.events
    }

    /// The registry's event bus, if its item type is `E`: for the product's
    /// own events.
    pub fn event_bus<E: 'static>(&self) -> Option<&crate::events::EventBus<E>> {
        let sink: &dyn Any = &*self.events;
        sink.downcast_ref()
    }

    /// The job this invocation runs as, if it was started with
    /// [`Registry::spawn_job`](super::Registry::spawn_job).
    pub fn job_id(&self) -> Option<&JobId> {
        self.job.as_ref()
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Resolves once the invocation is cancelled. The registry also drops
    /// the handler future on cancellation, so this is only needed to clean up
    /// or to stop work running outside that future.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// Reports progress. Emits [`Event::JobProgress`] when running as a job;
    /// a no-op otherwise.
    pub fn progress(&self, update: ProgressUpdate) {
        if let Some(job_id) = &self.job {
            self.events.emit_event(Event::JobProgress {
                job_id: job_id.clone(),
                message: update.message,
                fraction: update.fraction,
            });
        }
    }

    /// Logs a line for the job's viewers. Emits [`Event::JobLog`] when running
    /// as a job; a no-op otherwise.
    pub fn log(&self, level: LogLevel, message: impl Into<String>) {
        if let Some(job_id) = &self.job {
            self.events.emit_event(Event::JobLog {
                job_id: job_id.clone(),
                level,
                message: message.into(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn services_type_map() {
        let mut s = Services::new();
        s.insert(5u32);
        s.insert(String::from("x"));
        let clone = s.clone();
        s.insert(6u32);
        assert_eq!(*s.get::<u32>().unwrap(), 6);
        assert_eq!(*clone.get::<u32>().unwrap(), 5, "clones are snapshots");
        assert_eq!(*s.get::<String>().unwrap(), "x");
        assert!(s.get::<i64>().is_none());
        assert!(format!("{s:?}").contains("u32"));
    }

    #[test]
    fn cancellation_wakes_waiters() {
        let token = CancellationToken::new();
        let clone = token.clone();
        assert!(!token.is_cancelled());
        clone.cancel();
        assert!(token.is_cancelled());
        futures::executor::block_on(token.cancelled());
    }

    #[test]
    fn caller_serializes_tagged() {
        assert_eq!(
            serde_json::to_value(Caller::Ui {
                client: "w1".into()
            })
            .unwrap(),
            json!({"kind": "ui", "client": "w1"})
        );
        assert_eq!(
            serde_json::to_value(Caller::Mcp { client: "c".into() }).unwrap(),
            json!({"kind": "mcp", "client": "c"})
        );
    }

    #[test]
    fn progress_and_log_only_emit_for_jobs() {
        let bus = crate::events::EventBus::<Event>::new();
        let mut rx = bus.subscribe();
        let cx = |job: Option<JobId>| {
            ActionContext::new(
                ActionId::new("test.x").unwrap(),
                Caller::Cli { client: "c".into() },
                Services::new(),
                Arc::new(bus.clone()),
                CancellationToken::new(),
                job,
            )
        };
        let plain = cx(None);
        plain.progress(ProgressUpdate::fraction(0.5));
        plain.log(LogLevel::Info, "hi");
        assert!(rx.try_recv().is_err());

        let job = cx(Some(JobId::from_string("j1")));
        job.progress(ProgressUpdate::message("half"));
        job.log(LogLevel::Warn, "careful");
        assert_eq!(
            rx.try_recv().unwrap(),
            Event::JobProgress {
                job_id: JobId::from_string("j1"),
                message: Some("half".into()),
                fraction: None
            }
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            Event::JobLog {
                level: LogLevel::Warn,
                ..
            }
        ));
        assert!(job.event_bus::<Event>().is_some());
        assert!(job.event_bus::<String>().is_none());
    }

    #[test]
    fn extend_missing_keeps_what_is_there() {
        let mut a = Services::new();
        a.insert(1u32);
        let mut b = Services::new();
        b.insert(2u32);
        b.insert(String::from("b"));
        a.extend_missing(&b);
        assert_eq!(*a.get::<u32>().unwrap(), 1);
        assert_eq!(*a.get::<String>().unwrap(), "b");
    }
}
