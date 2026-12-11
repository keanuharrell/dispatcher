//! The response viewer: status line, then Pretty / Raw / Headers tabs.

use gpui::{
    AnyElement, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Window, div,
    px, relative,
};

use crate::{
    model::{Response, format_size},
    ui::{self, ActiveTheme as _, Editor, EditorState, Sizable as _, StyledExt as _, Tab, TabBar},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseTab {
    Pretty,
    Raw,
    Headers,
}

impl ResponseTab {
    const ALL: [ResponseTab; 3] = [ResponseTab::Pretty, ResponseTab::Raw, ResponseTab::Headers];

    fn label(self) -> &'static str {
        match self {
            ResponseTab::Pretty => "Pretty",
            ResponseTab::Raw => "Raw",
            ResponseTab::Headers => "Headers",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResponseState {
    Empty,
    Loading,
    Ready(Response),
}

pub struct ResponseViewer {
    state: ResponseState,
    pretty: Entity<EditorState>,
    raw: Entity<EditorState>,
    active_tab: ResponseTab,
}

impl ResponseViewer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pretty = ui::json_editor("", window, cx);
        let raw = ui::plain_editor(window, cx);
        Self {
            state: ResponseState::Empty,
            pretty,
            raw,
            active_tab: ResponseTab::Pretty,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> &ResponseState {
        &self.state
    }

    pub fn set_loading(&mut self, cx: &mut Context<Self>) {
        self.state = ResponseState::Loading;
        cx.notify();
    }

    pub fn set_response(
        &mut self,
        response: Response,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let body = response.body.clone();
        self.pretty
            .update(cx, |s, cx| s.set_value(body.clone(), window, cx));
        self.raw.update(cx, |s, cx| s.set_value(body, window, cx));
        self.state = ResponseState::Ready(response);
        cx.notify();
    }

    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let row = ui::h_flex()
            .h(px(36.))
            .px_3()
            .gap_3()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .text_sm()
            .child(div().font_semibold().child("Response"));
        match &self.state {
            ResponseState::Empty => row.child(div().text_color(muted).child("Not sent yet")),
            ResponseState::Loading => row.child(div().text_color(muted).child("Sending…")),
            ResponseState::Ready(r) => row
                .child(
                    div()
                        .font_semibold()
                        .text_color(ui::status_color(r.status_class(), cx))
                        .child(format!("{} {}", r.status, r.status_text)),
                )
                .child(
                    div()
                        .text_color(muted)
                        .child(format!("{} ms", r.elapsed_ms)),
                )
                .child(div().text_color(muted).child(format_size(r.size_bytes()))),
        }
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let response = match &self.state {
            ResponseState::Ready(r) => r,
            ResponseState::Empty | ResponseState::Loading => {
                let hint = if self.state == ResponseState::Loading {
                    "Waiting for the response…"
                } else {
                    send_hint()
                };
                return div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child(hint)
                    .into_any_element();
            }
        };
        match self.active_tab {
            ResponseTab::Pretty => div()
                .size_full()
                .p_2()
                .child(Editor::new(&self.pretty).readonly(true).h(relative(1.)))
                .into_any_element(),
            ResponseTab::Raw => div()
                .size_full()
                .p_2()
                .child(Editor::new(&self.raw).readonly(true).h(relative(1.)))
                .into_any_element(),
            ResponseTab::Headers => ui::v_flex()
                .size_full()
                .p_3()
                .gap_1()
                .text_sm()
                .children(response.headers.iter().map(|h| {
                    ui::h_flex()
                        .gap_3()
                        .child(
                            div()
                                .w(px(180.))
                                .flex_none()
                                .text_color(muted)
                                .child(h.key.clone()),
                        )
                        .child(div().flex_1().truncate().child(h.value.clone()))
                }))
                .into_any_element(),
        }
    }
}

fn send_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        "Press ⌘↵ to send the request"
    } else {
        "Press Ctrl+Enter to send the request"
    }
}

impl Render for ResponseViewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = ResponseTab::ALL
            .iter()
            .position(|t| *t == self.active_tab)
            .unwrap_or(0);
        ui::v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_status(cx))
            .child(
                TabBar::new("response-tabs")
                    .underline()
                    .small()
                    .px_2()
                    .selected_index(selected)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some(tab) = ResponseTab::ALL.get(*ix) {
                            this.active_tab = *tab;
                            cx.notify();
                        }
                    }))
                    .children(ResponseTab::ALL.map(|t| Tab::new().label(t.label()))),
            )
            .child(div().flex_1().min_h_0().child(self.render_body(cx)))
    }
}
