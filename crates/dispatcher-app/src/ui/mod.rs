//! The only module that imports `gpui-component` (and its asset crate).
//!
//! gpui-component ships breaking releases weekly, so views import widgets from
//! here. When its API moves, the fix happens in this module. Types the views
//! must name (widget states, events) are re-exported rather than wrapped.

use std::{cell::Cell, rc::Rc};

use gpui::{
    AnyView, App, AppContext as _, Context, Entity, FocusHandle, Hsla, ParentElement as _,
    SharedString, Styled as _, Window, px,
};

use crate::present::{BadgeTone, StatusClass, TemplateVar, VarStatus};

pub use gpui_component::{
    ActiveTheme, Disableable, Icon, IconName, IndexPath, Root, Selectable, Sizable, StyledExt,
    h_flex,
    resizable::{h_resizable, resizable_panel, v_resizable},
    v_flex,
};

pub use gpui_component::{
    WindowExt,
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    command::{Command, CommandItem, CommandState},
    input::{
        Editor, EditorState, Escape, Input, InputEvent, InputState, Search, Textarea, TextareaState,
    },
    list::ListItem,
    notification::Notification,
    select::{Select, SelectEvent, SelectState},
    tab::{Tab, TabBar},
    tree::{TreeEvent, TreeItem, TreeState, tree},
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

/// How a notification is styled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Success,
    Warning,
    Error,
}

/// Shows a transient notification in `window`.
pub fn notify(
    window: &mut Window,
    kind: NoticeKind,
    message: impl Into<SharedString>,
    cx: &mut App,
) {
    let message = message.into();
    let note = match kind {
        NoticeKind::Info => Notification::info(message),
        NoticeKind::Success => Notification::success(message),
        NoticeKind::Warning => Notification::warning(message),
        NoticeKind::Error => Notification::error(message),
    };
    window.push_notification(note, cx);
}

/// Opens `view` in a borderless dialog (the command palette) and focuses
/// `focus` once it is mounted.
pub fn open_view_dialog(view: AnyView, focus: FocusHandle, window: &mut Window, cx: &mut App) {
    let focus_on_mount = Rc::new(Cell::new(true));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        let focus = focus.clone();
        let focus_on_mount = focus_on_mount.clone();
        dialog
            .close_button(false)
            .p_0()
            .w(px(560.))
            .content(move |content, window, cx| {
                if focus_on_mount.replace(false) {
                    let focus = focus.clone();
                    window.defer(cx, move |window, cx| focus.focus(window, cx));
                }
                content.child(view.clone())
            })
    });
}

/// Closes the top dialog.
pub fn close_dialog(window: &mut Window, cx: &mut App) {
    window.close_dialog(cx);
}

/// Called with the JSON dialog's text when the user presses Run.
pub type OnRun = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// Opens a dialog with a JSON editor and Run / Cancel buttons. `on_run`
/// gets the editor's text; the dialog closes after it.
pub fn open_json_dialog(
    title: SharedString,
    hint: SharedString,
    editor: Entity<EditorState>,
    on_run: OnRun,
    window: &mut Window,
    cx: &mut App,
) {
    let focus_on_mount = Rc::new(Cell::new(true));
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus_on_mount.replace(false) {
            let focus = gpui::Focusable::focus_handle(editor.read(cx), cx);
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        let run_editor = editor.clone();
        let on_run = on_run.clone();
        dialog
            .title(title.clone())
            .w(px(560.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        gpui::div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(hint.clone()),
                    )
                    .child(
                        gpui::div()
                            .h(px(220.))
                            .child(Editor::new(&editor).h(gpui::relative(1.))),
                    ),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("json-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("json-run").primary().label("Run").on_click(
                        move |_, window, cx| {
                            let text = run_editor.read(cx).value().to_string();
                            window.close_dialog(cx);
                            on_run(text, window, cx);
                        },
                    )),
            )
    });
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

/// A masked single-line input (API keys): the value is never drawn.
pub fn masked_input<V: 'static>(
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .masked(true)
    })
}

/// A chat prompt: multi-line, growing to `max_rows`. Enter submits
/// (`InputEvent::PressEnter`), Shift-Enter inserts a newline.
pub fn prompt_input<V: 'static>(
    placeholder: &'static str,
    max_rows: usize,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<TextareaState> {
    cx.new(|cx| {
        TextareaState::new(window, cx)
            .placeholder(placeholder)
            .auto_grow(1, max_rows)
            .submit_on_enter(true)
    })
}

/// Markdown, wrapped and selectable with the mouse. `id` keys the parsed
/// document, so keep it stable for a given row.
pub fn markdown(id: impl Into<gpui::ElementId>, text: impl Into<SharedString>) -> gpui::AnyElement {
    gpui::IntoElement::into_any_element(
        gpui_component::text::TextView::markdown(id, text).selectable(true),
    )
}

/// A plain text tooltip, for `.tooltip(..)` on any element.
pub fn text_tooltip(text: SharedString, window: &mut Window, cx: &mut App) -> AnyView {
    gpui_component::tooltip::Tooltip::new(text).build(window, cx)
}

/// Called with the secret dialog's value when the user presses Save.
pub type OnSave = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// A dialog with one masked input and Save / Cancel; Enter saves too. The
/// value goes to `on_save` and is never shown; the input is cleared on
/// close.
pub fn open_secret_dialog(
    title: SharedString,
    hint: SharedString,
    input: Entity<InputState>,
    on_save: OnSave,
    window: &mut Window,
    cx: &mut App,
) {
    let focus_on_mount = Rc::new(Cell::new(true));
    window.open_dialog(cx, move |dialog, window, cx| {
        if focus_on_mount.replace(false) {
            let focus = gpui::Focusable::focus_handle(input.read(cx), cx);
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        let save_input = input.clone();
        let enter_input = input.clone();
        let cancel_input = input.clone();
        let close_input = input.clone();
        let on_enter = on_save.clone();
        let on_save = on_save.clone();
        dialog
            .title(title.clone())
            .w(px(480.))
            // Enter in the field confirms the dialog: save, as the button does.
            .on_ok(move |_, window, cx| {
                let value = enter_input.read(cx).value().to_string();
                enter_input.update(cx, |s, cx| s.set_value("", window, cx));
                on_enter(value, window, cx);
                true
            })
            // Esc and a backdrop click close it too: never keep the key.
            .on_close(move |_, window, cx| {
                close_input.update(cx, |s, cx| s.set_value("", window, cx));
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        gpui::div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(hint.clone()),
                    )
                    .child(Input::new(&input)),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(Button::new("secret-cancel").label("Cancel").on_click(
                        move |_, window, cx| {
                            cancel_input.update(cx, |s, cx| s.set_value("", window, cx));
                            window.close_dialog(cx);
                        },
                    ))
                    .child(Button::new("secret-save").primary().label("Save").on_click(
                        move |_, window, cx| {
                            let value = save_input.read(cx).value().to_string();
                            save_input.update(cx, |s, cx| s.set_value("", window, cx));
                            window.close_dialog(cx);
                            on_save(value, window, cx);
                        },
                    )),
            )
    });
}

/// Called when the user confirms a destructive dialog.
pub type OnConfirm = Rc<dyn Fn(&mut Window, &mut App)>;

/// A dialog asking to confirm a destructive step: Cancel / `confirm` (red).
/// Esc or a backdrop click cancels.
pub fn open_confirm_dialog(
    title: SharedString,
    message: SharedString,
    confirm: SharedString,
    on_confirm: OnConfirm,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let on_confirm = on_confirm.clone();
        dialog
            .title(title.clone())
            .w(px(420.))
            .child(
                gpui::div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message.clone()),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("confirm-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm-ok")
                            .danger()
                            .label(confirm.clone())
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                on_confirm(window, cx);
                            }),
                    ),
            )
    });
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

/// A multi-line plain-text editor state with soft wrap, for raw bodies.
pub fn plain_editor<V: 'static>(window: &mut Window, cx: &mut Context<V>) -> Entity<EditorState> {
    cx.new(|cx| {
        EditorState::new(window, cx)
            .line_number(true)
            .soft_wrap(true)
    })
}

/// A select over owned labels (environments), starting at `selected`.
pub fn string_select<V: 'static>(
    labels: Vec<SharedString>,
    selected: Option<usize>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<SelectState<Vec<SharedString>>> {
    cx.new(|cx| {
        SelectState::new(
            labels,
            selected.map(|row| gpui_component::IndexPath::default().row(row)),
            window,
            cx,
        )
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
