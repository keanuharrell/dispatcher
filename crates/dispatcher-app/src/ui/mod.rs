//! The only module that imports `gpui-component` (and its asset crate).
//!
//! gpui-component ships breaking releases weekly, so views import widgets from
//! here. When its API moves, the fix happens in this module. Types the views
//! must name (widget states, events) are re-exported rather than wrapped.

use gpui::{AnyView, App, AppContext as _, Context, Entity, Hsla, SharedString, Window};

use crate::model::{BadgeTone, StatusClass};

pub use gpui_component::{
    ActiveTheme, Icon, IconName, Root, Sizable, StyledExt, h_flex,
    resizable::{h_resizable, resizable_panel, v_resizable},
    v_flex,
};

pub use gpui_component::{
    WindowExt,
    button::{Button, ButtonVariants},
    input::{Editor, EditorState, Input, InputEvent, InputState},
    list::ListItem,
    notification::Notification,
    select::{Select, SelectState},
    tab::{Tab, TabBar},
    tree::{TreeItem, TreeState, tree},
};

/// The asset source that provides gpui-component's icons.
pub fn assets() -> gpui_kit_assets::Assets {
    gpui_kit_assets::Assets
}

/// Initializes the widget library and selects the dark theme.
pub fn init(cx: &mut App) {
    gpui_component::init(cx);
    gpui_component::Theme::change(gpui_component::ThemeMode::Dark, None, cx);
}

/// Wraps a window's root view in gpui-component's `Root`, which hosts
/// notifications, dialogs and popovers.
pub fn root(view: impl Into<AnyView>, window: &mut Window, cx: &mut App) -> Entity<Root> {
    cx.new(|cx| Root::new(view, window, cx))
}

/// Shows a transient notification in `window`.
pub fn notify(window: &mut Window, message: impl Into<SharedString>, cx: &mut App) {
    window.push_notification(Notification::info(message.into()), cx);
}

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

/// A single-line input state with a placeholder and an initial value.
pub fn text_input<V: 'static>(
    placeholder: &'static str,
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<InputState> {
    let value = value.into();
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(value)
    })
}

/// A multi-line JSON code editor state.
pub fn json_editor<V: 'static>(
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<EditorState> {
    let value = value.into();
    cx.new(|cx| {
        EditorState::new(window, cx)
            .language("json")
            .line_number(true)
            .folding(true)
            .default_value(value)
    })
}

/// A multi-line plain-text editor state with soft wrap, for raw bodies.
pub fn plain_editor<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Entity<EditorState> {
    cx.new(|cx| {
        EditorState::new(window, cx)
            .line_number(true)
            .soft_wrap(true)
    })
}

/// A select over a fixed list of labels, starting at `selected`.
pub fn label_select<V: 'static>(
    labels: Vec<&'static str>,
    selected: usize,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<SelectState<Vec<&'static str>>> {
    cx.new(|cx| {
        SelectState::new(
            labels,
            Some(gpui_component::IndexPath::default().row(selected)),
            window,
            cx,
        )
    })
}
