//! The request editor: method, URL, Send, and Query / Headers / Body tabs.

use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable as _, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Window, div, px, relative,
};

use crate::{
    actions::SendRequest,
    model::{KeyValue, Method, Request},
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Editor, EditorState, Input,
        InputEvent, InputState, Select, SelectState, Sizable as _, Tab, TabBar,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestTab {
    Query,
    Headers,
    Body,
}

impl RequestTab {
    const ALL: [RequestTab; 3] = [RequestTab::Query, RequestTab::Headers, RequestTab::Body];
}

/// One editable key/value row.
struct KvRow {
    key: Entity<InputState>,
    value: Entity<InputState>,
}

pub struct RequestEditor {
    request_id: Option<String>,
    request_name: SharedString,
    method: Entity<SelectState<Vec<&'static str>>>,
    url: Entity<InputState>,
    query: Vec<KvRow>,
    headers: Vec<KvRow>,
    body: Entity<EditorState>,
    active_tab: RequestTab,
}

impl RequestEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let methods = Method::ALL.iter().map(|m| m.as_str()).collect();
        let method = ui::label_select(methods, 0, window, cx);
        let url = ui::text_input("https://api.example.com/v1/…", "", window, cx);
        // Enter in the URL bar sends, like a browser's address bar.
        cx.subscribe_in(&url, window, |_, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                window.dispatch_action(Box::new(SendRequest), cx);
            }
        })
        .detach();
        let body = ui::json_editor("", window, cx);
        let mut this = Self {
            request_id: None,
            request_name: "Untitled request".into(),
            method,
            url,
            query: Vec::new(),
            headers: Vec::new(),
            body,
            active_tab: RequestTab::Query,
        };
        this.query = kv_rows(&[], window, cx);
        this.headers = kv_rows(&[], window, cx);
        this
    }

    /// Replaces the editor's contents with `request`.
    pub fn load(&mut self, request: &Request, window: &mut Window, cx: &mut Context<Self>) {
        self.request_id = Some(request.id.clone());
        self.request_name = request.name.clone().into();
        let method = request.method.as_str();
        self.method
            .update(cx, |s, cx| s.set_selected_value(&method, window, cx));
        let url = request.url.clone();
        self.url.update(cx, |s, cx| s.set_value(url, window, cx));
        self.query = kv_rows(&request.query, window, cx);
        self.headers = kv_rows(&request.headers, window, cx);
        let body = request.body.clone();
        self.body.update(cx, |s, cx| s.set_value(body, window, cx));
        self.active_tab = if request.body.is_empty() {
            RequestTab::Query
        } else {
            RequestTab::Body
        };
        cx.notify();
    }

    /// The request as currently edited.
    pub fn draft(&self, cx: &gpui::App) -> Request {
        let method = self
            .method
            .read(cx)
            .selected_value()
            .and_then(|m| Method::parse(m))
            .unwrap_or(Method::Get);
        Request {
            id: self.request_id.clone().unwrap_or_default(),
            name: self.request_name.to_string(),
            method,
            url: self.url.read(cx).value().to_string(),
            query: read_rows(&self.query, cx),
            headers: read_rows(&self.headers, cx),
            body: self.body.read(cx).value().to_string(),
        }
    }

    pub fn url_focus_handle(&self, cx: &gpui::App) -> FocusHandle {
        self.url.focus_handle(cx)
    }

    fn render_tab_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.active_tab {
            RequestTab::Query => render_kv(&self.query, cx),
            RequestTab::Headers => render_kv(&self.headers, cx),
            RequestTab::Body => div()
                .size_full()
                .p_2()
                .child(Editor::new(&self.body).h(relative(1.)))
                .into_any_element(),
        }
    }

    fn tab_label(&self, tab: RequestTab, cx: &gpui::App) -> SharedString {
        let count = |rows: &[KvRow]| {
            rows.iter()
                .filter(|r| !r.key.read(cx).value().is_empty())
                .count()
        };
        let (name, n) = match tab {
            RequestTab::Query => ("Query", count(&self.query)),
            RequestTab::Headers => ("Headers", count(&self.headers)),
            RequestTab::Body => ("Body", 0),
        };
        if n == 0 {
            name.into()
        } else {
            format!("{name} ({n})").into()
        }
    }
}

/// Rows for `pairs`, plus a blank row to type a new one into.
fn kv_rows(pairs: &[KeyValue], window: &mut Window, cx: &mut Context<RequestEditor>) -> Vec<KvRow> {
    pairs
        .iter()
        .map(|kv| (kv.key.as_str(), kv.value.as_str()))
        .chain([("", "")])
        .map(|(k, v)| KvRow {
            key: ui::text_input("Key", k.to_owned(), window, cx),
            value: ui::text_input("Value", v.to_owned(), window, cx),
        })
        .collect()
}

fn read_rows(rows: &[KvRow], cx: &gpui::App) -> Vec<KeyValue> {
    rows.iter()
        .map(|r| KeyValue::new(r.key.read(cx).value(), r.value.read(cx).value()))
        .filter(|kv| !kv.key.is_empty())
        .collect()
}

fn render_kv(rows: &[KvRow], cx: &mut Context<RequestEditor>) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    ui::v_flex()
        .size_full()
        .p_2()
        .gap_1()
        .child(
            ui::h_flex()
                .gap_2()
                .px_1()
                .text_xs()
                .text_color(muted)
                .child(div().flex_1().child("Key"))
                .child(div().flex_1().child("Value")),
        )
        .children(rows.iter().map(|row| {
            ui::h_flex()
                .gap_2()
                .child(div().flex_1().child(Input::new(&row.key).small()))
                .child(div().flex_1().child(Input::new(&row.value).small()))
        }))
        .into_any_element()
}

impl Render for RequestEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let selected = RequestTab::ALL
            .iter()
            .position(|t| *t == self.active_tab)
            .unwrap_or(0);
        let tabs = RequestTab::ALL.map(|t| Tab::new().label(self.tab_label(t, cx)));
        ui::v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                ui::h_flex()
                    .h(px(36.))
                    .px_3()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(self.request_name.clone()),
            )
            .child(
                ui::h_flex()
                    .p_2()
                    .gap_2()
                    .flex_none()
                    .child(
                        div()
                            .w(px(116.))
                            .flex_none()
                            .child(Select::new(&self.method)),
                    )
                    .child(div().flex_1().child(Input::new(&self.url)))
                    .child(Button::new("send").primary().label("Send").on_click(
                        |_, window, cx| {
                            window.dispatch_action(Box::new(SendRequest), cx);
                        },
                    )),
            )
            .child(
                TabBar::new("request-tabs")
                    .underline()
                    .small()
                    .px_2()
                    .selected_index(selected)
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        if let Some(tab) = RequestTab::ALL.get(*ix) {
                            this.active_tab = *tab;
                            cx.notify();
                        }
                    }))
                    .children(tabs),
            )
            .child(div().flex_1().min_h_0().child(self.render_tab_content(cx)))
    }
}
