//! The event bus: a broadcast channel clients subscribe to so they can
//! refresh whatever an action changed.
//!
//! The kernel reports its own events ([`Event`]: actions, jobs, approvals).
//! A product adds its own by choosing the bus's item type: any
//! `Clone + Send + Sync` type that converts `From<Event>`, usually an enum
//! with the kernel's variants and the product's side by side, so clients
//! match one flat enum ([`Product::Event`](crate::Product::Event)). The
//! kernel's own type is the default.
//!
//! Kernel code that doesn't know the product's type emits through
//! [`EventSink`], which every [`EventBus`] implements.

use std::any::Any;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::action::{
    ApprovalContext, ApprovalOutcome, Caller, ErrorCode, InvocationId, JobId, JobStatus, LogLevel,
};

/// Capacity of the broadcast channel. A subscriber that falls this far behind
/// gets `RecvError::Lagged` and should resynchronize from the source of truth.
pub const EVENT_BUS_CAPACITY: usize = 1024;

/// Something the kernel did. Serialized as `{ "type": "action_completed",
/// ... }`. A product's event type repeats these variants with the same
/// serde attributes, so its clients see one wire format. Exhaustive on
/// purpose: a new kernel event fails to compile in every product's `From`
/// until the product adds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// An action ran to completion.
    ActionCompleted {
        id: String,
        caller: Caller,
        duration_ms: u64,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// An invocation failed at any stage (lookup, validation, policy, handler).
    ActionFailed {
        id: String,
        caller: Caller,
        code: ErrorCode,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// Runtime actions were added, removed or changed
    /// ([`Registry::register_runtime`](crate::action::Registry::register_runtime)
    /// and friends). Re-fetch the action list. A changed action is listed
    /// under both `removed` and `added`.
    ActionsChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// A background job began running.
    JobStarted {
        job_id: JobId,
        action: String,
        caller: Caller,
    },
    /// Progress reported by a job's handler.
    JobProgress {
        job_id: JobId,
        message: Option<String>,
        fraction: Option<f32>,
    },
    /// A log line from a job's handler.
    JobLog {
        job_id: JobId,
        level: LogLevel,
        message: String,
    },
    /// A job ended. Fetch its result with `JobManager::job`.
    JobFinished {
        job_id: JobId,
        status: JobStatus,
        /// Set when the job failed or was cancelled.
        error_code: Option<ErrorCode>,
    },
    /// An invocation is waiting for the user's approval.
    ApprovalRequested {
        approval_id: String,
        /// Who wants to run the action.
        caller: Caller,
        /// The action id.
        action: String,
        /// One line for the user, from the policy.
        summary: String,
        /// The input, with credentials masked.
        input: Value,
        /// Unix milliseconds.
        created_ms: u64,
        /// Unix milliseconds; denied as expired after this.
        expires_ms: u64,
        /// Whether `allow_session` is remembered (else it counts as
        /// `allow_once`).
        #[serde(default = "yes", skip_serializing_if = "is_true")]
        grantable: bool,
        /// What an `allow_session` grant covers besides caller and action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_scope: Option<String>,
        /// The deciding rule and the resolved target.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Box<ApprovalContext>>,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// A pending approval ended: answered, expired or cancelled.
    ApprovalResolved {
        approval_id: String,
        /// Who wanted to run the action.
        caller: Caller,
        action: String,
        decision: ApprovalOutcome,
        /// Who answered; `None` when it expired or was cancelled.
        by: Option<Caller>,
        /// The responder's reason, or why it ended without an answer.
        reason: Option<String>,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
}

/// Where kernel code reports its [`Event`]s without knowing the product's
/// event type. Every [`EventBus`] is one; it converts the event into its
/// item type. `Any` lets a product get its own bus back
/// ([`ActionContext::event_sink`](crate::action::ActionContext::event_sink)).
pub trait EventSink: Any + Send + Sync + fmt::Debug {
    /// Sends `event` to every current subscriber, if any.
    fn emit_event(&self, event: Event);
}

/// A cloneable handle to a broadcast channel of `E`. Clones share the
/// channel.
///
/// Works without a tokio runtime (it only uses `tokio::sync`).
pub struct EventBus<E = Event> {
    tx: broadcast::Sender<E>,
}

impl<E> fmt::Debug for EventBus<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventBus").field("tx", &self.tx).finish()
    }
}

impl<E> Clone for EventBus<E> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
        }
    }
}

impl<E: Clone> EventBus<E> {
    /// A bus with [`EVENT_BUS_CAPACITY`].
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(EVENT_BUS_CAPACITY);
        Self { tx }
    }

    /// A new receiver that sees every event emitted after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<E> {
        self.tx.subscribe()
    }

    /// Sends `event` to every current subscriber. Having no subscriber is not
    /// an error: the event is dropped.
    pub fn emit(&self, event: E) {
        let _ = self.tx.send(event);
    }

    /// Number of live subscribers.
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl<E: Clone> Default for EventBus<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> EventSink for EventBus<E>
where
    E: From<Event> + Clone + Send + Sync + 'static,
{
    fn emit_event(&self, event: Event) {
        self.emit(E::from(event));
    }
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emit_without_subscribers_is_fine() {
        EventBus::<Event>::new().emit(Event::ActionsChanged {
            added: vec![],
            removed: vec![],
        });
    }

    #[test]
    fn subscribers_receive_events() {
        let bus = EventBus::<Event>::new();
        let mut rx = bus.subscribe();
        let clone = bus.clone();
        let changed = Event::ActionsChanged {
            added: vec!["note.create".into()],
            removed: vec![],
        };
        clone.emit(changed.clone());
        assert_eq!(rx.try_recv().unwrap(), changed);
    }

    #[derive(Debug, Clone, PartialEq)]
    enum AppEvent {
        Kernel(Box<Event>),
        Saved,
    }

    impl From<Event> for AppEvent {
        fn from(event: Event) -> Self {
            Self::Kernel(Box::new(event))
        }
    }

    #[test]
    fn a_product_bus_receives_kernel_events_through_the_sink() {
        let bus = EventBus::<AppEvent>::new();
        let mut rx = bus.subscribe();
        let sink: &dyn EventSink = &bus;
        sink.emit_event(Event::ActionsChanged {
            added: vec![],
            removed: vec!["x.y".into()],
        });
        bus.emit(AppEvent::Saved);
        assert!(matches!(
            rx.try_recv().unwrap(),
            AppEvent::Kernel(e) if matches!(*e, Event::ActionsChanged { .. })
        ));
        assert_eq!(rx.try_recv().unwrap(), AppEvent::Saved);
        let any: &dyn Any = sink;
        assert!(any.downcast_ref::<EventBus<AppEvent>>().is_some());
    }

    #[test]
    fn serializes_tagged() {
        let event = Event::ActionFailed {
            id: "test.echo".into(),
            caller: Caller::Agent {
                session: "s1".into(),
            },
            code: ErrorCode::Denied,
            invocation_id: None,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "type": "action_failed",
                "id": "test.echo",
                "caller": {"kind": "agent", "session": "s1"},
                "code": "denied"
            })
        );
        let back: Event = serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn approval_events_round_trip() {
        let requested = Event::ApprovalRequested {
            approval_id: "a1".into(),
            caller: Caller::Mcp {
                client: "claude".into(),
            },
            action: "note.delete".into(),
            summary: "MCP client wants to delete".into(),
            input: json!({"id": "n1", "token": "••••"}),
            created_ms: 1,
            expires_ms: 2,
            grantable: true,
            grant_scope: None,
            context: None,
            invocation_id: None,
        };
        let value = serde_json::to_value(&requested).unwrap();
        assert_eq!(value["type"], "approval_requested");
        assert_eq!(value["caller"], json!({"kind": "mcp", "client": "claude"}));
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, requested);

        let resolved = Event::ApprovalResolved {
            approval_id: "a1".into(),
            caller: Caller::Mcp {
                client: "claude".into(),
            },
            action: "note.delete".into(),
            decision: ApprovalOutcome::AllowSession,
            by: Some(Caller::Ui { client: "w".into() }),
            reason: None,
            invocation_id: None,
        };
        let value = serde_json::to_value(&resolved).unwrap();
        assert_eq!(value["type"], "approval_resolved");
        assert_eq!(value["decision"], "allow_session");
        assert_eq!(value["by"], json!({"kind": "ui", "client": "w"}));
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, resolved);
    }
}
