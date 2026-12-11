//! What a handler gets besides its input: [`ActionContext`], with the shared
//! [`Services`], the [`Caller`], the event bus and a [`CancellationToken`].

use std::any::{Any, TypeId, type_name};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::error::ActionError;
use super::id::ActionId;
use crate::events::EventBus;

/// Who is invoking an action. Recorded in events and the audit log, and the
/// main input of the approval policy.
///
/// Serialized as `{ "kind": "agent", "session": "..." }`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Caller {
    /// The desktop app (palette, keybinding, button).
    Ui,
    /// The `dispatch` CLI.
    Cli,
    /// The built-in agent, in a given chat session.
    Agent { session: String },
    /// An external MCP client, identified by its client name.
    Mcp { client: String },
}

/// A type map of shared services (workspace state, transports, secret store,
/// ...), keyed by the concrete type `T`.
///
/// Services are inserted while the registry is built and are immutable
/// afterwards; cloning is cheap (one `Arc`). To share a trait object, insert
/// the `Arc<dyn Trait>` itself (the key is then `Arc<dyn Trait>`) or wrap it in
/// a sized newtype:
///
/// ```
/// # use std::sync::Arc;
/// # use dispatcher_core::action::Services;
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
    events: EventBus,
    cancel: CancellationToken,
}

impl ActionContext {
    pub(crate) fn new(
        action: ActionId,
        caller: Caller,
        services: Services,
        events: EventBus,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            action,
            caller,
            services,
            events,
            cancel,
        }
    }

    /// The shared service of type `T`, or an `internal` error naming the type
    /// if the host didn't install it.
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

    /// The event bus, for domain events such as `RequestChanged`.
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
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
            serde_json::to_value(Caller::Ui).unwrap(),
            json!({"kind": "ui"})
        );
        assert_eq!(
            serde_json::to_value(Caller::Mcp { client: "c".into() }).unwrap(),
            json!({"kind": "mcp", "client": "c"})
        );
    }
}
