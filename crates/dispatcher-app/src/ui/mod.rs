//! Dispatcher's widgets: the Windlass shell's [`windlass_ui::ui`] (re-exported
//! whole) plus the few only Dispatcher needs.
//!
//! With `windlass_ui::ui`, this is the only module of the app that imports
//! `gpui-component`. gpui-component ships breaking releases weekly, so views
//! import widgets from here; when its API moves, the fix happens in these two
//! modules.

use gpui::{App, AppContext as _, Context, Entity, Hsla, Window, px};

use crate::present::{BadgeTone, StatusClass, TemplateVar, VarStatus};

pub use windlass_ui::ui::*;

/// The theme color for a method badge.
pub fn badge_color(tone: BadgeTone, cx: &App) -> Hsla {
    let theme = cx.theme();
    match tone {
        BadgeTone::Green => theme.green,
        BadgeTone::Yellow => theme.yellow,
        BadgeTone::Blue => theme.blue,
        BadgeTone::Magenta => theme.magenta,
        BadgeTone::Red => theme.red,
        BadgeTone::Cyan => theme.cyan,
        BadgeTone::Muted => theme.muted_foreground,
    }
}

/// Colors the `{{variables}}` of a single-line input (the URL): defined
/// ones tinted, missing or unsupported ones in the warning color with a
/// wavy underline. Replaces the input's previous highlights.
pub fn highlight_template(input: &Entity<InputState>, vars: &[TemplateVar], cx: &mut App) {
    let theme = cx.theme();
    let tinted = |color: Hsla| gpui::HighlightStyle {
        color: Some(color),
        background_color: Some(color.opacity(0.14)),
        ..Default::default()
    };
    let (defined, dynamic) = (tinted(theme.cyan), tinted(theme.magenta));
    let warning = gpui::HighlightStyle {
        color: Some(theme.warning),
        underline: Some(gpui::UnderlineStyle {
            thickness: px(1.),
            color: Some(theme.warning),
            wavy: true,
        }),
        ..Default::default()
    };
    let decorations = vars
        .iter()
        .map(|var| {
            let style = match var.status {
                VarStatus::Defined => defined,
                VarStatus::Dynamic => dynamic,
                VarStatus::Missing | VarStatus::Unsupported => warning,
            };
            gpui_component::input::TextDecoration::new(var.range.clone(), style)
        })
        .collect();
    input.update(cx, |state, cx| state.set_decorations(decorations, cx));
}

/// The ranges [`highlight_template`] colored, for tests.
#[cfg(test)]
pub fn highlighted_ranges(input: &Entity<InputState>, cx: &App) -> Vec<std::ops::Range<usize>> {
    input
        .read(cx)
        .decorations()
        .iter()
        .map(|d| d.range.clone())
        .collect()
}

/// The theme color for a response status code.
pub fn status_color(class: StatusClass, cx: &App) -> Hsla {
    let theme = cx.theme();
    match class {
        StatusClass::Success => theme.success,
        StatusClass::Redirect => theme.info,
        StatusClass::ClientError => theme.warning,
        StatusClass::ServerError => theme.danger,
    }
}

/// A read-only body viewer (the response): JSON highlighted or plain text
/// with soft wrap. Its built-in search panel is off, so ⌘F reaches the
/// viewer's own search bar, which drives the editor's search engine
/// (`set_search_query`, `next_search_match`, ...).
pub fn body_viewer<V: 'static>(
    json: bool,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<EditorState> {
    cx.new(|cx| {
        let state = EditorState::new(window, cx)
            .line_number(true)
            .searchable(false);
        if json {
            state.language("json").folding(true)
        } else {
            state.soft_wrap(true)
        }
    })
}
