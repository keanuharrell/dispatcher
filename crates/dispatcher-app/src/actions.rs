//! UI actions and their default keybindings.
//!
//! These are GPUI actions (keyboard-driven UI), not host actions: `SendRequest`
//! will call the host's `request.send` once the app is wired to it.

use gpui::{App, KeyBinding, actions};

/// The key context set by `DispatcherApp`'s root element.
pub const APP_CONTEXT: &str = "DispatcherApp";

actions!(
    dispatcher,
    [SendRequest, ToggleSidebar, FocusUrl, OpenCommandPalette]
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
        KeyBinding::new(primary!("enter"), SendRequest, ctx),
        KeyBinding::new(primary!("b"), ToggleSidebar, ctx),
        KeyBinding::new(primary!("l"), FocusUrl, ctx),
        KeyBinding::new(primary!("shift-p"), OpenCommandPalette, ctx),
        KeyBinding::new(primary!("k"), OpenCommandPalette, ctx),
    ]
}

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys(bindings());
}
