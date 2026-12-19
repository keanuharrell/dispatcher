//! Windlass: the kernel shared by agent-ready local apps.
//!
//! What every such app needs, whatever it does:
//!
//! - [`action`]: a registry of typed, schema'd actions that people, the
//!   CLI, coding agents and MCP clients all call through the same pipeline
//!   (validation, approval policy, approvals, audit, jobs);
//! - [`events`]: the event bus clients refresh from;
//! - [`policy`]: the approval rule engine (rule files, first match wins,
//!   explanations), with conditions the product plugs in;
//! - [`secrets`]: secret values and the stores that hold them;
//! - [`file_audit`]: the JSON Lines audit log, with rotation;
//! - [`known_roots`]: the roots (workspaces) the user approved for agents;
//! - [`toml_merge`]: comment-preserving TOML writes;
//! - [`entitlements`]: the open-core seam.
//!
//! No UI, no network client, no async runtime (only `tokio::sync`). What
//! differs between apps comes in through a [`Product`].

// `policy_rule!` names the kernel as `windlass_core` in serde attributes,
// which must also resolve inside the kernel (its tests and doc examples).
extern crate self as windlass_core;

pub mod action;
pub mod entitlements;
pub mod events;
pub mod file_audit;
pub mod known_roots;
pub mod policy;
pub mod secrets;
pub mod text;
pub mod toml_merge;

use serde_json::Value;

use crate::action::Caller;

/// The app a kernel instance serves, as a type: its event type and the
/// words the kernel shows its users. [`Registry`](action::Registry) and
/// [`ApprovalBroker`](action::ApprovalBroker) take it as a parameter; a
/// product usually names them through type aliases
/// (`type Registry = windlass_core::action::Registry<MyApp>;`).
///
/// Implement it on an uninhabited marker type:
///
/// ```
/// use windlass_core::Product;
///
/// enum Notes {}
///
/// impl Product for Notes {
///     type Event = windlass_core::events::Event;
///     const NO_RESPONDER_MESSAGE: &'static str =
///         "this action needs your approval, but nobody can answer approvals here";
///     const APPROVAL_HINT: &'static str = "answer approvals in the Notes app";
///     const NO_RESPONDER_REASON: &'static str = "no Notes window is open";
///     const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open the Notes app, then retry.";
///     const SECRET_ENV_PREFIX: &'static str = "NOTES_SECRET_";
/// }
/// ```
pub trait Product: Send + Sync + 'static {
    /// What the app's event bus carries: the kernel's [`events::Event`]s
    /// and the app's own.
    type Event: From<events::Event> + Clone + Send + Sync + std::fmt::Debug + 'static;

    /// The denial when an approval is needed and the broker has nobody to
    /// ask at all ([`BrokerMode::NoResponder`](action::BrokerMode::NoResponder)).
    const NO_RESPONDER_MESSAGE: &'static str;

    /// Where to answer approvals, appended to the error of an approval that
    /// expired unanswered, so an agent can tell its user.
    const APPROVAL_HINT: &'static str;

    /// Why an approval expired while nobody could answer, after "nobody
    /// answered the approval to run `<action>` within `<time>`: ".
    const NO_RESPONDER_REASON: &'static str;

    /// What an agent should ask its user to do when nobody could answer,
    /// one sentence.
    const NO_RESPONDER_ADVICE: &'static str;

    /// The prefix of the app's secret variables (`NOTES_SECRET_`, say).
    /// Of the variables a client forwards with a call
    /// ([`CallerSecretEnv`](secrets::CallerSecretEnv)), only these reach a
    /// handler: the registry drops the rest.
    const SECRET_ENV_PREFIX: &'static str;

    /// The error of the `approval.*` actions in a registry without an
    /// [`ApprovalBroker`](action::ApprovalBroker) service.
    const NO_BROKER_MESSAGE: &'static str = "approvals are disabled in this host: actions that need approval fail with approval_required";

    /// How prompts name `caller` ([`text::caller_label`] by default).
    fn caller_label(caller: &Caller) -> String {
        text::caller_label(caller)
    }

    /// `input` of `action` with credentials masked, as approvals show it
    /// ([`action::redact_action_input`] by default). Override it to mask
    /// free text the key rules can't see.
    fn redact_input(action: &str, input: &Value) -> Value {
        action::redact_action_input(action, input)
    }
}

/// The [`Product`] texts of an app whose approvals are answered from its
/// CLI (`<program> daemon start`, `<program> approvals watch`), derived
/// from the program name and the environment prefix as `windlass-cli`'s
/// `CliApp` derives its own. Use it inside the `impl Product` block:
///
/// ```
/// use windlass_core::Product;
///
/// enum Notes {}
///
/// impl Product for Notes {
///     type Event = windlass_core::events::Event;
///     windlass_core::cli_product_texts!(program: "notes", env_prefix: "NOTES");
/// }
///
/// assert_eq!(Notes::NO_RESPONDER_REASON, "no `notes approvals watch` is connected");
/// assert_eq!(Notes::SECRET_ENV_PREFIX, "NOTES_SECRET_");
/// ```
#[macro_export]
macro_rules! cli_product_texts {
    (program: $program:literal, env_prefix: $prefix:literal $(,)?) => {
        const NO_RESPONDER_MESSAGE: &'static str = concat!(
            "this needs the user's approval, but nobody can answer approvals here: ask the user \
             to run `",
            $program,
            " daemon start` and `",
            $program,
            " approvals watch`"
        );
        const APPROVAL_HINT: &'static str = concat!(
            "answer it with `",
            $program,
            " approvals watch` in your terminal"
        );
        const NO_RESPONDER_REASON: &'static str =
            concat!("no `", $program, " approvals watch` is connected");
        const NO_RESPONDER_ADVICE: &'static str = concat!(
            "Ask the user to run `",
            $program,
            " approvals watch` in a terminal of their own, then retry."
        );
        const SECRET_ENV_PREFIX: &'static str = concat!($prefix, "_SECRET_");
    };
}

#[cfg(test)]
pub(crate) mod test_product {
    //! A product for the kernel's own tests.

    use crate::Product;

    #[derive(Debug)]
    pub enum TestApp {}

    impl Product for TestApp {
        type Event = crate::events::Event;
        const NO_RESPONDER_MESSAGE: &'static str = "nobody can answer approvals here";
        const APPROVAL_HINT: &'static str = "answer approvals in the test app";
        const NO_RESPONDER_REASON: &'static str = "no test window is open";
        const NO_RESPONDER_ADVICE: &'static str = "Ask the user to open the test app, then retry.";
        const SECRET_ENV_PREFIX: &'static str = "TEST_SECRET_";
    }
}
