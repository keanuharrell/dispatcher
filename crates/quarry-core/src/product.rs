//! Quarry as a Windlass [`Product`]: its event type and the words the
//! kernel shows its users.

use serde::{Deserialize, Serialize};
use windlass_core::Product;
use windlass_core::action::{ActionContext, Caller};
use windlass_core::events::Event as KernelEvent;

use crate::classify::StatementKind;

/// The product marker.
#[derive(Debug)]
pub enum Quarry {}

impl Product for Quarry {
    type Event = QuarryEvent;
    const NO_RESPONDER_MESSAGE: &'static str = "this action needs your approval, but nobody can \
        answer approvals here: run `quarry daemon start` and `quarry approvals watch`, or run the \
        command yourself";
    const APPROVAL_HINT: &'static str = "answer it with `quarry approvals watch` (or `quarry \
        approvals allow <id>`) in your own terminal";
    const NO_RESPONDER_REASON: &'static str = "no `quarry approvals watch` is connected";
    const NO_RESPONDER_ADVICE: &'static str = "Ask the user to run `quarry approvals watch` in a \
        terminal of their own, then retry.";
    const SECRET_ENV_PREFIX: &'static str = "QUARRY_SECRET_";
    const NO_BROKER_MESSAGE: &'static str = "approvals live in the daemon (`quarry daemon \
        start`); here an action that needs approval fails with approval_required";

    fn caller_label(caller: &Caller) -> String {
        windlass_core::text::caller_label(caller)
    }
}

/// Quarry's action registry.
pub type Registry = windlass_core::action::Registry<Quarry>;
/// Builds a [`Registry`].
pub type RegistryBuilder = windlass_core::action::RegistryBuilder<Quarry>;
/// Quarry's approval broker.
pub type ApprovalBroker = windlass_core::action::ApprovalBroker<Quarry>;
/// Quarry's event bus.
pub type EventBus = windlass_core::events::EventBus<QuarryEvent>;

/// What Quarry's event bus carries: the kernel's events, unchanged on the
/// wire, and Quarry's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum QuarryEvent {
    Kernel(KernelEvent),
    Quarry(DomainEvent),
}

impl From<KernelEvent> for QuarryEvent {
    fn from(event: KernelEvent) -> Self {
        Self::Kernel(event)
    }
}

/// Quarry's own events, tagged like the kernel's (`{"type": "..."}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DomainEvent {
    /// `query.run` finished: a results grid or history refreshes from it.
    QueryFinished {
        connection: String,
        kind: StatementKind,
        row_count: u64,
        rows_affected: u64,
        truncated: bool,
    },
}

/// Emits a Quarry event on the registry's bus (a no-op in a registry that
/// isn't Quarry's).
pub fn emit(cx: &ActionContext, event: DomainEvent) {
    if let Some(bus) = cx.event_bus::<QuarryEvent>() {
        bus.emit(QuarryEvent::Quarry(event));
    }
}
