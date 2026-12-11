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
    vec![
        KeyBinding::new(primary!("enter"), Invoke::send(), ctx),
        KeyBinding::new(primary!("."), CancelSend, ctx),
        KeyBinding::new(primary!("b"), ToggleSidebar, ctx),
        KeyBinding::new(primary!("l"), FocusUrl, ctx),
        KeyBinding::new(primary!("o"), OpenWorkspace, ctx),
        KeyBinding::new(primary!("shift-p"), OpenCommandPalette, ctx),
        KeyBinding::new(primary!("k"), OpenCommandPalette, ctx),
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
}
