//! GPUI actions and their default keybindings.
//!
//! Registry actions are dynamic, GPUI actions are compile-time types; they
//! meet in [`Invoke`] (ARCHITECTURE.md §4), so a keymap entry can bind any
//! registry action: `["dispatcher::Invoke", {"id": "request.send"}]`. The
//! other actions here are UI-only and, by design, not agent-callable.

use gpui::{Action, App, KeyBinding, actions};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// The key context set by `DispatcherApp`'s root element.
pub const APP_CONTEXT: &str = "DispatcherApp";

/// The key context of a focused approval card.
pub const APPROVAL_CONTEXT: &str = "ApprovalCard";

/// The key context of the agent panel.
pub const AGENT_CONTEXT: &str = "AgentPanel";

/// The key context of the Settings window.
pub const SETTINGS_CONTEXT: &str = "Settings";

/// The key context of the environment editor window.
pub const ENVIRONMENTS_CONTEXT: &str = "Environments";

/// The key context of the response viewer.
pub const RESPONSE_CONTEXT: &str = "ResponseViewer";

/// Runs the registry action `id`. Without `input`, the app fills it from the
/// current context (workspace, selected request, environment) and asks for
/// whatever it can't infer.
#[derive(Clone, Debug, PartialEq, Deserialize, JsonSchema, Action)]
#[action(namespace = dispatcher)]
pub struct Invoke {
    pub id: String,
    #[serde(default)]
    pub input: Option<Value>,
}

impl Invoke {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            input: None,
        }
    }

    /// `request.send` on the selected request.
    pub fn send() -> Self {
        Self::new("request.send")
    }
}

actions!(
    dispatcher,
    [
        /// Cancels the request being sent.
        CancelSend,
        ToggleSidebar,
        FocusUrl,
        OpenCommandPalette,
        /// Asks for a workspace directory and opens it.
        OpenWorkspace,
        /// Shows or hides the agent panel.
        ToggleAgentPanel,
        /// Opens the "Set API key" dialog.
        SetApiKey,
        /// Focuses the oldest approval card.
        FocusApprovals,
        /// Answers the focused approval card with "allow once".
        AllowOnce,
        /// Denies the focused approval card.
        DenyApproval,
        /// Sends the agent panel's prompt.
        SendPrompt,
        /// Opens the Settings window (or focuses it).
        OpenSettings,
        /// Quits the app.
        Quit,
        /// Opens the search bar of the response viewer.
        FindInResponse,
        /// Opens the environment editor on the selected environment.
        EditEnvironments,
        /// Saves the environment editor's variables.
        SaveEnvironment,
        /// Closes the environment editor (asks first with unsaved edits).
        CloseEnvironments,
    ]
);

/// Prefixes a keystroke with the platform's primary modifier: `cmd` on macOS,
/// `ctrl` elsewhere. `KeyBinding::new` wants a `&'static str`, hence a macro.
#[cfg(target_os = "macos")]
macro_rules! primary {
    ($key:literal) => {
        concat!("cmd-", $key)
    };
}
#[cfg(not(target_os = "macos"))]
macro_rules! primary {
    ($key:literal) => {
        concat!("ctrl-", $key)
    };
}

/// The default keymap. A user keymap file arrives in M2 (ARCHITECTURE.md §7).
pub fn bindings() -> Vec<KeyBinding> {
    let ctx = Some(APP_CONTEXT);
    let card = Some(APPROVAL_CONTEXT);
    vec![
        // A card's context is nested inside the app's, so these win over
        // the app's ⌘↵ while a card is focused.
        KeyBinding::new(primary!("enter"), AllowOnce, card),
        KeyBinding::new(primary!("backspace"), DenyApproval, card),
        // In the agent panel ⌘↵ sends the prompt, not the selected request.
        KeyBinding::new(primary!("enter"), SendPrompt, Some(AGENT_CONTEXT)),
        // ⌘F searches the response body. The body editors leave their own
        // search shortcut to the viewer (they are not `searchable`), which
        // handles it the same way; the request editor keeps its own.
        KeyBinding::new(primary!("f"), FindInResponse, Some(RESPONSE_CONTEXT)),
        KeyBinding::new(primary!("s"), SaveEnvironment, Some(ENVIRONMENTS_CONTEXT)),
        KeyBinding::new("escape", CloseEnvironments, Some(ENVIRONMENTS_CONTEXT)),
        KeyBinding::new(primary!("i"), ToggleAgentPanel, ctx),
        KeyBinding::new(primary!("enter"), Invoke::send(), ctx),
        KeyBinding::new(primary!("."), CancelSend, ctx),
        KeyBinding::new(primary!("b"), ToggleSidebar, ctx),
        KeyBinding::new(primary!("l"), FocusUrl, ctx),
        KeyBinding::new(primary!("o"), OpenWorkspace, ctx),
        KeyBinding::new(primary!("shift-p"), OpenCommandPalette, ctx),
        KeyBinding::new(primary!("k"), OpenCommandPalette, ctx),
        // In every window, Settings included.
        KeyBinding::new(primary!(","), OpenSettings, None),
        KeyBinding::new(primary!("q"), Quit, None),
    ]
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(bindings());
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn invoke_builds_from_keymap_json() {
        let action = Invoke::build(json!({ "id": "request.send" }));
        let action = action
            .ok()
            .and_then(|a| a.as_any().downcast_ref::<Invoke>().cloned());
        assert_eq!(action, Some(Invoke::send()));
        assert_eq!(Invoke::name_for_type(), "dispatcher::Invoke");
    }

    #[test]
    fn settings_is_bound_in_every_window() {
        let binding = bindings()
            .into_iter()
            .find(|b| b.action().as_any().is::<OpenSettings>())
            .unwrap();
        assert!(
            binding.predicate().is_none(),
            "no key context: every window"
        );
    }
}
