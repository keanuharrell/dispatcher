//! The action registry (ARCHITECTURE.md §4).
//!
//! The registry, approvals, audit, jobs and their types are the Windlass
//! kernel's ([`windlass_core::action`], re-exported here). Dispatcher is the
//! kernel's [`Product`] ([`Dispatcher`]): [`Registry`], [`RegistryBuilder`]
//! and [`ApprovalBroker`] are the kernel's types for it. On top come
//! Dispatcher's own pieces: [`InteractivePolicy`], the approval texts,
//! [`redact_action_input`] with Dispatcher's free-text inputs, and
//! [`ActionContextExt`] for the event bus and the resolved request.

mod interactive;
mod redact;

use std::sync::{Arc, OnceLock};

use serde_json::Value;
use windlass_core::Product;
pub use windlass_core::action::*;

use crate::events::{Event, EventBus};
pub use crate::policy::{PolicyFileError, PolicyRule, RuleDecision};
use crate::policy::{PolicyService, RequestTarget};
pub use interactive::InteractivePolicy;
pub use redact::redact_action_input;
/// The kernel's [`Ask`], under its Dispatcher name.
pub use windlass_core::action::Ask as AskRequest;

/// Dispatcher, as the Windlass kernel's [`Product`]: its event type and the
/// words approvals show.
#[derive(Debug)]
pub enum Dispatcher {}

impl Product for Dispatcher {
    type Event = Event;
    const NO_RESPONDER_MESSAGE: &'static str = NO_RESPONDER_MESSAGE;
    const APPROVAL_HINT: &'static str = APPROVAL_HINT;
    const NO_RESPONDER_REASON: &'static str =
        "no Dispatcher window or `dispatch approvals watch` is connected";
    const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open the Dispatcher app or run \
`dispatch approvals watch` in a terminal, then retry.";
    const SECRET_ENV_PREFIX: &'static str = crate::secrets::EnvSecretStore::PREFIX;

    fn caller_label(caller: &Caller) -> String {
        crate::policy::caller_label(caller)
    }

    fn redact_input(action: &str, input: &Value) -> Value {
        redact_action_input(action, input)
    }
}

/// Dispatcher's action registry.
pub type Registry = windlass_core::action::Registry<Dispatcher>;
/// Builds a [`Registry`].
pub type RegistryBuilder = windlass_core::action::RegistryBuilder<Dispatcher>;
/// Dispatcher's approval broker.
pub type ApprovalBroker = windlass_core::action::ApprovalBroker<Dispatcher>;

/// The denial of [`BrokerMode::NoResponder`].
pub const NO_RESPONDER_MESSAGE: &str = "this action needs your approval, but nobody can answer \
approvals in embedded mode: approve it in the Dispatcher app or with `dispatch approvals` \
(both require the daemon: `dispatch daemon start`)";

/// Where to answer approvals, appended to the error of an approval that
/// expired unanswered, so an agent can tell its user.
pub const APPROVAL_HINT: &str = "answer approvals in the Dispatcher app, or from a terminal with \
`dispatch approvals watch` (`dispatch approvals` lists them)";

/// The `Ui` client prefix of the browser extension's popup
/// (`browser-extension:<extension id>`).
pub const BROWSER_EXTENSION_CLIENT: &str = "browser-extension:";

/// Dispatcher's view of an [`ActionContext`].
pub trait ActionContextExt {
    /// The event bus, for domain events such as `RequestChanged`.
    fn events(&self) -> &EventBus;

    /// The resolved request the approval policy evaluated (and a human may
    /// have approved) for this invocation, if it sends one. `request.send`
    /// compares it with what it is about to send.
    fn policy_target(&self) -> Option<&RequestTarget>;
}

impl ActionContextExt for ActionContext {
    fn events(&self) -> &EventBus {
        // Invariant: a handler's context is made only by the registry that
        // runs it (`ActionContext::new` is private to the kernel), and every
        // registry in Dispatcher is a `Registry<Dispatcher>`, whose bus is
        // an `EventBus` (`EventBus<Event>`). So the lookup can't fail. If it
        // ever does (a context from another product's registry), events
        // would go nowhere: fail debug builds and log loudly in release.
        static DETACHED: OnceLock<EventBus> = OnceLock::new();
        match self.event_bus::<Event>() {
            Some(bus) => bus,
            None => {
                debug_assert!(
                    false,
                    "action {} runs in a registry whose events aren't Dispatcher's",
                    self.action()
                );
                tracing::error!(
                    action = %self.action(),
                    "the registry's event bus is not Dispatcher's: this action's events are dropped"
                );
                DETACHED.get_or_init(EventBus::new)
            }
        }
    }

    fn policy_target(&self) -> Option<&RequestTarget> {
        self.approved_target::<RequestTarget>()
    }
}

/// Dispatcher's view of an [`ApprovalPolicy`].
pub trait ApprovalPolicyExt {
    /// The rules behind this policy, if it has a [`PolicyService`], so the
    /// host can share them with the `policy.*` actions.
    fn policy_service(&self) -> Option<Arc<PolicyService>>;
}

impl<T: ApprovalPolicy + ?Sized> ApprovalPolicyExt for T {
    fn policy_service(&self) -> Option<Arc<PolicyService>> {
        self.shared_services().get::<PolicyService>()
    }
}
