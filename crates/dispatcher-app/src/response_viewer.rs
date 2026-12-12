//! The response viewer: status line, then Pretty / Raw / Headers / Checks
//! tabs, and a search bar over the body (⌘F).

use dispatcher_core::actions::ResponseView;
use dispatcher_core::expect::ExpectReport;
use gpui::{
    AnyElement, AppContext as _, Context, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Styled as _, Subscription, Task, Window, div,
    prelude::FluentBuilder as _, px, relative,
};

use crate::{
    actions::{FindInResponse, RESPONSE_CONTEXT},
    present::{self, ErrorView, StatusClass},
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Editor, EditorState, Escape, IconName,
        Input, InputEvent, InputState, Search, Sizable as _, StyledExt as _, Tab, TabBar,
    },
};

/// The most body bytes the viewer asks `response.get` for.
pub const MAX_BODY_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResponseTab {
    Pretty,
    Raw,
    Headers,
    /// The request's `[expect]` results from the last send.
    Checks,
}

impl ResponseTab {
    const ALL: [ResponseTab; 4] = [
        ResponseTab::Pretty,
        ResponseTab::Raw,
        ResponseTab::Headers,
        ResponseTab::Checks,
    ];

    fn label(self) -> &'static str {
        match self {
            ResponseTab::Pretty => "Pretty",
            ResponseTab::Raw => "Raw",
            ResponseTab::Headers => "Headers",
            ResponseTab::Checks => "Checks",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ResponseState {
    Empty,
    Loading,
    Ready {
        response: Box<ResponseView>,
        /// The body is JSON, so Pretty shows it formatted.
        json: bool,
    },
    Failed(ErrorView),
}

/// What the viewer asks the app to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResponseViewerEvent {
    /// Fetch `response_id` again with secrets shown (`reveal: true`) or
    /// masked. Only the app can reveal (`response.get`'s `reveal_secrets`).
    Reveal { response_id: String, reveal: bool },
}

impl gpui::EventEmitter<ResponseViewerEvent> for ResponseViewer {}

pub struct ResponseViewer {
    state: ResponseState,
    /// The response on screen shows the secrets the server echoed back.
    revealed: bool,
    pretty: Entity<EditorState>,
    raw: Entity<EditorState>,
    active_tab: ResponseTab,
    /// The checks of the send on screen (`None` for a response loaded from
    /// history, or a request without `[expect]`/`[capture]`).
    checks: Option<ExpectReport>,
    /// The search bar is showing.
    search_open: bool,
    search: Entity<InputState>,
    _format_task: Option<Task<()>>,
    _search_events: Subscription,
}

impl ResponseViewer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let pretty = ui::body_viewer(true, window, cx);
        let raw = ui::body_viewer(false, window, cx);
        let search = ui::text_input("Find in body", "", window, cx);
        let search_events = cx.subscribe_in(
            &search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.run_search(cx),
                // Enter steps forward, Shift-Enter back.
                InputEvent::PressEnter { shift, .. } => this.step_search(!*shift, window, cx),
                _ => {}
            },
        );
        Self {
            state: ResponseState::Empty,
            revealed: false,
            pretty,
            raw,
            active_tab: ResponseTab::Pretty,
            checks: None,
            search_open: false,
            search,
            _format_task: None,
            _search_events: search_events,
        }
    }

    /// The editor the body tab shows: formatted JSON on Pretty, the raw
    /// text otherwise. `None` without a response.
    fn body_editor(&self) -> Option<&Entity<EditorState>> {
        match &self.state {
            ResponseState::Ready { json: true, .. } if self.active_tab == ResponseTab::Pretty => {
                Some(&self.pretty)
            }
            ResponseState::Ready { .. } => Some(&self.raw),
            _ => None,
        }
    }

    /// ⌘F: opens the search bar (from Headers, on the body), or selects its
    /// text when already open.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state, ResponseState::Ready { .. }) {
            return;
        }
        if self.active_tab == ResponseTab::Headers {
            self.active_tab = ResponseTab::Pretty;
        }
        self.search_open = true;
        let focus = self.search.focus_handle(cx);
        focus.focus(window, cx);
        self.search.update(cx, |s, cx| s.select_all(window, cx));
        self.run_search(cx);
        cx.notify();
    }

    /// Esc: hides the bar and its highlights, back to the body.
    pub fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.search_open {
            return;
        }
        self.search_open = false;
        for editor in [&self.pretty, &self.raw] {
            editor.update(cx, |s, cx| s.close_search(cx));
        }
        if let Some(editor) = self.body_editor() {
            editor.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    /// Searches the shown body for the bar's text, case-insensitively, and
    /// reveals the first match from the top of the view.
    fn run_search(&mut self, cx: &mut Context<Self>) {
        if !self.search_open {
            return;
        }
        let query = self.search.read(cx).value().to_string();
        let shown = self.body_editor().cloned();
        for editor in [&self.pretty, &self.raw] {
            let editor = editor.clone();
            if Some(&editor) != shown.as_ref() {
                editor.update(cx, |s, cx| s.close_search(cx));
                continue;
            }
            editor.update(cx, |s, cx| {
                s.set_search_query(query.clone(), true, cx);
                // The engine starts at the match nearest the viewport; step
                // back and forth to scroll it into view.
                if s.previous_search_match(cx).is_some() {
                    s.next_search_match(cx);
                }
            });
        }
        cx.notify();
    }

    fn step_search(&mut self, forward: bool, _: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.body_editor().cloned() else {
            return;
        };
        editor.update(cx, |s, cx| {
            if forward {
                s.next_search_match(cx);
            } else {
                s.previous_search_match(cx);
            }
        });
        cx.notify();
    }

    /// The bar's count: `3 of 12`, `No matches`, or empty.
    pub fn search_label(&self, cx: &gpui::App) -> String {
        let query = self.search.read(cx).value();
        let (current, total) = self.body_editor().map_or((None, 0), |editor| {
            let matcher = &editor.read(cx).search_session().matcher;
            (matcher.current(), matcher.len())
        });
        present::match_label(&query, current, total)
    }

    #[cfg(test)]
    pub fn search_is_open(&self) -> bool {
        self.search_open
    }

    #[cfg(test)]
    pub fn body_focus(&self, cx: &gpui::App) -> Option<gpui::FocusHandle> {
        self.body_editor().map(|e| e.focus_handle(cx))
    }

    #[cfg(test)]
    pub fn state(&self) -> &ResponseState {
        &self.state
    }

    /// The id of the response on screen, if any.
    pub fn response_id(&self) -> Option<String> {
        match &self.state {
            ResponseState::Ready { response, .. } => Some(response.id.to_string()),
            _ => None,
        }
    }

    /// Shows the checks of the send whose response is on screen.
    pub fn set_checks(&mut self, checks: Option<ExpectReport>, cx: &mut Context<Self>) {
        // Failures open the tab; otherwise a passing summary is enough.
        if checks.as_ref().is_some_and(|c| !c.ok()) {
            self.active_tab = ResponseTab::Checks;
        } else if checks.is_none() && self.active_tab == ResponseTab::Checks {
            self.active_tab = ResponseTab::Pretty;
        }
        self.checks = checks;
        cx.notify();
    }

    #[cfg(test)]
    pub fn checks(&self) -> Option<&ExpectReport> {
        self.checks.as_ref()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.state = ResponseState::Empty;
        self.checks = None;
        self.revealed = false;
        self.search_open = false;
        self._format_task = None;
        cx.notify();
    }

    pub fn set_loading(&mut self, cx: &mut Context<Self>) {
        self.state = ResponseState::Loading;
        cx.notify();
    }

    pub fn set_error(&mut self, error: ErrorView, cx: &mut Context<Self>) {
        self.state = ResponseState::Failed(error);
        cx.notify();
    }

    /// Shows `response`. JSON is formatted on the background executor, so a
    /// big body never stalls the UI; Raw shows the text at once.
    pub fn set_response(
        &mut self,
        response: ResponseView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_response(response, false, window, cx);
    }

    /// [`set_response`](Self::set_response) for a response fetched with
    /// `reveal_secrets: true`.
    pub fn set_revealed_response(
        &mut self,
        response: ResponseView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_response(response, true, window, cx);
    }

    fn show_response(
        &mut self,
        response: ResponseView,
        revealed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.revealed = revealed;
        let body = response.body.clone().unwrap_or_default();
        let json = present::is_json_content_type(&response.headers);
        self.raw
            .update(cx, |s, cx| s.set_value(body.clone(), window, cx));
        self.pretty.update(cx, |s, cx| s.set_value("", window, cx));
        self._format_task = json.then(|| {
            let format =
                cx.background_spawn(async move { present::pretty_json(&body).unwrap_or(body) });
            cx.spawn_in(window, async move |this, cx| {
                let pretty = format.await;
                this.update_in(cx, |this, window, cx| {
                    this.pretty
                        .update(cx, |s, cx| s.set_value(pretty, window, cx));
                    this.run_search(cx);
                })
                .ok();
            })
        });
        self.state = ResponseState::Ready {
            response: Box::new(response),
            json,
        };
        // An open search follows the new body.
        self.run_search(cx);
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
            ResponseState::Failed(error) => row.child(
                div()
                    .font_semibold()
                    .text_color(theme.danger)
                    .child(error.title.clone()),
            ),
            ResponseState::Ready { response: r, .. } => row
                .child(
                    div()
                        .font_semibold()
                        .text_color(ui::status_color(StatusClass::of(r.status), cx))
                        .child(r.status.to_string()),
                )
                .child(
                    div()
                        .text_color(muted)
                        .child(present::format_duration(r.timing.total_ms)),
                )
                .child(
                    div()
                        .text_color(muted)
                        .child(present::format_size(r.body_size)),
                )
                .child(div().text_color(muted).child(r.http_version.clone()))
                .when_some(present::format_phases(&r.timing), |row, phases| {
                    row.child(div().text_color(muted).child(phases))
                })
                .when_some(self.checks.as_ref(), |row, checks| {
                    let total = checks.passed + checks.failed;
                    let (color, text) = if checks.ok() {
                        (theme.success, format!("✓ {total} checks"))
                    } else {
                        (
                            theme.danger,
                            format!("✗ {} of {total} checks failed", checks.failed),
                        )
                    };
                    row.child(div().text_color(color).child(text))
                })
                // The server echoed a secret back: it is shown as ••••
                // until the user (never an agent) reveals it.
                .when(r.secrets_masked || self.revealed, |row| {
                    let revealed = self.revealed;
                    let response_id = r.id.to_string();
                    row.child(div().flex_1()).child(
                        Button::new("reveal-secrets")
                            .ghost()
                            .xsmall()
                            .label(if revealed {
                                "Hide secrets"
                            } else {
                                "Show secrets"
                            })
                            .tooltip("The response contains secret values, masked as ••••")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ResponseViewerEvent::Reveal {
                                    response_id: response_id.clone(),
                                    reveal: !revealed,
                                });
                            })),
                    )
                }),
        }
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let centered = |text: String| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child(text)
                .into_any_element()
        };
        let (response, json) = match &self.state {
            ResponseState::Ready { response, json } => (response, *json),
            ResponseState::Loading => return centered("Waiting for the response…".into()),
            ResponseState::Empty => return centered(send_hint().into()),
            ResponseState::Failed(error) => {
                return ui::v_flex()
                    .size_full()
                    .p_4()
                    .gap_1()
                    .text_sm()
                    .child(
                        div()
                            .font_semibold()
                            .text_color(theme.danger)
                            .child(error.title.clone()),
                    )
                    .children(error.lines.iter().map(|line| div().child(line.clone())))
                    .into_any_element();
            }
        };
        let editor = |state: &Entity<EditorState>| {
            div()
                .size_full()
                .p_2()
                .child(Editor::new(state).readonly(true).h(relative(1.)))
                .into_any_element()
        };
        let content = match self.active_tab {
            ResponseTab::Pretty if json => editor(&self.pretty),
            ResponseTab::Pretty | ResponseTab::Raw => editor(&self.raw),
            ResponseTab::Checks => self.render_checks(cx),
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
                                .w(px(220.))
                                .flex_none()
                                .text_color(muted)
                                .child(h.name.clone()),
                        )
                        .child(div().flex_1().truncate().child(h.value.clone()))
                }))
                .into_any_element(),
        };
        let body_tab = !matches!(self.active_tab, ResponseTab::Headers | ResponseTab::Checks);
        let truncated = response.body_truncated && body_tab;
        let searching = self.search_open && body_tab;
        let search_bar = searching.then(|| self.render_search(cx).into_any_element());
        let theme = cx.theme();
        ui::v_flex()
            .size_full()
            .children(search_bar)
            .when(truncated, |d| {
                d.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .bg(theme.warning.opacity(0.15))
                        .child(format!(
                            "Body truncated: showing the first {} of {}.",
                            present::format_size(MAX_BODY_BYTES),
                            present::format_size(response.body_size)
                        )),
                )
            })
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }
}

impl ResponseViewer {
    /// One line per check: ✓/✗, what it looked at, what was expected and,
    /// for failures, what came back (masked by `request.send`).
    fn render_checks(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(checks) = &self.checks else {
            return div()
                .size_full()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(
                    "No checks for this response. Add rows in the request's Expect tab \
                     (status, header.<Name>, $.json.path, capture.<name>) and send it.",
                )
                .into_any_element();
        };
        ui::v_flex()
            .size_full()
            .p_3()
            .gap_1()
            .text_sm()
            .children(checks.results.iter().map(|r| {
                let (mark, color) = if r.ok {
                    ("✓", theme.success)
                } else {
                    ("✗", theme.danger)
                };
                ui::h_flex()
                    .gap_2()
                    .child(div().w(px(16.)).flex_none().text_color(color).child(mark))
                    .child(div().flex_1().truncate().child(r.describe()))
            }))
            .into_any_element()
    }

    fn render_search(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        ui::h_flex()
            .px_2()
            .py_1()
            .gap_1()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            // Esc in the field (it propagates when there's nothing to undo).
            .on_action(cx.listener(|this, _: &Escape, window, cx| {
                this.close_search(window, cx);
            }))
            .child(div().flex_1().child(Input::new(&self.search).small()))
            .child(
                div()
                    .min_w(px(72.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(self.search_label(cx)),
            )
            .child(
                Button::new("search-prev")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronUp)
                    .tooltip("Previous match (Shift-Enter)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.step_search(false, window, cx);
                    })),
            )
            .child(
                Button::new("search-next")
                    .ghost()
                    .xsmall()
                    .icon(IconName::ChevronDown)
                    .tooltip("Next match (Enter)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.step_search(true, window, cx);
                    })),
            )
            .child(
                Button::new("search-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_search(window, cx);
                    })),
            )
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
            .key_context(RESPONSE_CONTEXT)
            .on_action(cx.listener(|this, _: &FindInResponse, window, cx| {
                this.open_search(window, cx);
            }))
            // The body editors' own ⌘F, which they leave to the viewer.
            .on_action(cx.listener(|this, _: &Search, window, cx| {
                this.open_search(window, cx);
            }))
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
