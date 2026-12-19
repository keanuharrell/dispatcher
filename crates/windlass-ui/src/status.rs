//! Status-bar pieces: the bar itself, the lamp that says where actions run
//! and the pending-approvals badge.

use gpui::{
    App, ClickEvent, Div, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

use crate::ui::{self, ActiveTheme as _, IconName, Sizable as _};

/// Where actions run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendMode {
    /// In the per-user daemon, over its socket.
    Daemon,
    /// In this process, through an embedded host.
    Embedded,
}

impl BackendMode {
    pub fn label(self) -> &'static str {
        match self {
            BackendMode::Daemon => "daemon",
            BackendMode::Embedded => "embedded",
        }
    }
}

/// The bar along the window's bottom edge; add its pieces as children.
pub fn bar(cx: &App) -> Div {
    let theme = cx.theme();
    ui::h_flex()
        .h(px(24.))
        .px_3()
        .gap_3()
        .flex_none()
        .border_t_1()
        .border_color(theme.border)
        .bg(theme.title_bar)
        .text_xs()
        .text_color(theme.muted_foreground)
}

/// A small colored dot, the status bar's lamp.
pub fn lamp(color: gpui::Hsla) -> Div {
    div().size(px(6.)).rounded_full().bg(color)
}

/// `● daemon` / `● embedded`, with `note` (how the backend was chosen) as
/// its tooltip.
pub fn backend_indicator(mode: BackendMode, note: SharedString, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    ui::h_flex()
        .id("backend-mode")
        .gap_1()
        .child(lamp(match mode {
            BackendMode::Daemon => theme.success,
            BackendMode::Embedded => theme.info,
        }))
        .child(mode.label())
        .tooltip(move |window, cx| ui::text_tooltip(note.clone(), window, cx))
}

/// A bell and `2 approvals`, when any are pending; `on_click` usually focuses the
/// oldest card.
pub fn approvals_badge(
    pending: usize,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<Stateful<Div>> {
    let theme = cx.theme();
    (pending > 0).then(|| {
        ui::h_flex()
            .id("approvals-badge")
            .gap_1()
            .px_1p5()
            .rounded_full()
            .bg(theme.warning)
            .text_color(theme.warning_foreground)
            .cursor_pointer()
            .child(ui::Icon::new(IconName::Bell).xsmall())
            .child(if pending == 1 {
                "1 approval".to_owned()
            } else {
                format!("{pending} approvals")
            })
            .on_click(on_click)
    })
}
