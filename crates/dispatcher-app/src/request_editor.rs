//! The request editor: send mode (with the impersonated browser and the
//! browser-cookies switch), method, URL, Send, and Query / Headers / Body
//! tabs.
//!
//! Edits are debounced into `request.update` calls carrying a
//! [`RequestPatch`] and the revision the editor last saw
//! (ARCHITECTURE.md §5, "Saving and concurrent edits"):
//! - a `conflict` reloads the request and says so in a notification;
//! - an external change (a `RequestChanged` event) never clobbers unsaved
//!   typing: while an edit is pending or a save is in flight, the reload is
//!   deferred until the save completes.

use std::{collections::HashSet, time::Duration};

use dispatcher_core::{
    Body, CookieSource, KeyValue, Method, Request, RequestId, Revision, SendMode,
    action::{ActionError, ErrorCode},
    actions::{KeyValueOp, RequestOutput, RequestPatch},
    expect::{Capture, Expect},
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, Window, div, prelude::FluentBuilder as _, px, relative,
};
use indexmap::IndexMap;
use serde_json::json;

use crate::{
    actions::{CancelSend, Invoke},
    api::Api,
    expect_rows, present,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Checkbox, Editor, EditorState, Escape,
        IconName, Input, InputEvent, InputState, Select, SelectEvent, SelectState, Sizable as _,
        Tab, TabBar,
    },
};

/// How long typing must pause before the edit is saved.
pub const SAVE_DEBOUNCE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestTab {
    Query,
    Headers,
    Body,
    /// `[expect]` checks and `[capture]`s, as rows.
    Expect,
}

impl RequestTab {
    const ALL: [RequestTab; 4] = [
        RequestTab::Query,
        RequestTab::Headers,
        RequestTab::Body,
        RequestTab::Expect,
    ];
}

/// The body types the select offers, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyKind {
    None,
    Json,
    Text,
    Form,
}

impl BodyKind {
    const ALL: [BodyKind; 4] = [
        BodyKind::None,
        BodyKind::Json,
        BodyKind::Text,
        BodyKind::Form,
    ];

    fn label(self) -> &'static str {
        match self {
            BodyKind::None => "none",
            BodyKind::Json => "json",
            BodyKind::Text => "text",
            BodyKind::Form => "form",
        }
    }

    fn of(body: &Body) -> Self {
        match body {
            Body::None => BodyKind::None,
            Body::Json { .. } => BodyKind::Json,
            Body::Text { .. } => BodyKind::Text,
            Body::Form { .. } => BodyKind::Form,
        }
    }

    fn parse(label: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.label() == label)
    }
}

/// The send modes the select offers, in order (ARCHITECTURE.md §6).
const MODES: [(SendMode, &str); 3] = [
    (SendMode::Direct, "direct"),
    (SendMode::Impersonated, "impersonated"),
    (SendMode::InPage, "in page"),
];

/// The browsers the profile select offers: the family aliases (each its
/// newest version). Versioned profiles are kept when a file names one.
const PROFILES: [&str; 6] = ["chrome", "edge", "firefox", "safari", "opera", "okhttp"];

fn mode_label(mode: SendMode) -> &'static str {
    MODES
        .iter()
        .find(|(m, _)| *m == mode)
        .map_or("direct", |(_, label)| label)
}

/// Which list a key/value row belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KvList {
    Query,
    Headers,
    Form,
    /// The Expect tab: check / expected (no enabled flag).
    Expect,
}

/// One editable name/value row.
struct KvRow {
    enabled: bool,
    name: Entity<InputState>,
    value: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

/// The request the editor shows, as last loaded or saved.
#[derive(Clone, Debug)]
struct Loaded {
    workspace: String,
    id: RequestId,
    base: Request,
    revision: Revision,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    Saved,
    Edited,
    Saving,
    Failed(String),
}

/// Asks the app to show a notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEvent {
    Notify(String),
}

pub struct RequestEditor {
    api: Api,
    loaded: Option<Loaded>,
    method: Entity<SelectState<Vec<SharedString>>>,
    method_value: String,
    /// The "Custom…" method field, shown in place of the select while open.
    custom_method: Entity<InputState>,
    editing_method: bool,
    /// The custom method text that was refused, and why (shown under the
    /// URL row).
    method_error: Option<(String, String)>,
    mode: Entity<SelectState<Vec<&'static str>>>,
    mode_value: SendMode,
    profile: Entity<SelectState<Vec<&'static str>>>,
    /// `None`: the default profile (chrome).
    profile_value: Option<String>,
    browser_cookies: bool,
    url: Entity<InputState>,
    /// The variable names the active environment and workspace define;
    /// `None` until the app knows them (nothing is flagged then).
    defined_vars: Option<HashSet<String>>,
    /// The active environment's key, for the hint.
    env: Option<String>,
    /// Missing variables or a template error in the URL, shown under it.
    url_hint: Option<String>,
    query: Vec<KvRow>,
    headers: Vec<KvRow>,
    form: Vec<KvRow>,
    /// The Expect tab's rows (`expect_rows`).
    expect: Vec<KvRow>,
    body_kind: Entity<SelectState<Vec<&'static str>>>,
    body_kind_value: BodyKind,
    json_body: Entity<EditorState>,
    text_body: Entity<EditorState>,
    active_tab: RequestTab,
    sending: bool,
    /// Edits not yet handed to `request.update`.
    dirty: bool,
    /// A `request.update` is in flight.
    saving: bool,
    /// An external change arrived while editing; reload once saved.
    reload_after_save: bool,
    status: SaveStatus,
    debounce: Option<Task<()>>,
    save_task: Option<Task<()>>,
    load_task: Option<Task<()>>,
    /// Number of `request.update` calls made, for tests.
    pub(crate) saves: usize,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EditorEvent> for RequestEditor {}

impl RequestEditor {
    pub fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let method = ui::string_select(method_labels("GET"), Some(0), window, cx);
        let custom_method = ui::text_input("METHOD", "", window, cx);
        let mode = ui::label_select(MODES.map(|(_, label)| label).to_vec(), 0, window, cx);
        let profile = ui::label_select(PROFILES.to_vec(), 0, window, cx);
        let url = ui::text_input("https://api.example.com/v1/…", "", window, cx);
        let body_kind =
            ui::label_select(BodyKind::ALL.map(BodyKind::label).to_vec(), 0, window, cx);
        let json_body = ui::json_editor("", window, cx);
        let text_body = ui::plain_editor(window, cx);
        let subscriptions = vec![
            cx.subscribe_in(&url, window, |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => {
                        this.refresh_url_highlights(cx);
                        this.edited(window, cx);
                    }
                    // Enter in the URL bar sends, like a browser's address bar.
                    InputEvent::PressEnter { .. } => {
                        window.dispatch_action(Box::new(Invoke::send()), cx);
                    }
                    _ => {}
                }
            }),
            cx.subscribe_in(
                &method,
                window,
                |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    if value == present::CUSTOM_METHOD {
                        this.start_custom_method(window, cx);
                    } else if this.method_value != value.as_ref() {
                        this.method_value = value.to_string();
                        this.edited(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &custom_method,
                window,
                |this, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => this.confirm_custom_method(window, cx),
                    // Editing the refused text hides its hint.
                    InputEvent::Change => {
                        let value = this.custom_method.read(cx).value();
                        if this
                            .method_error
                            .take_if(|(refused, _)| *refused != value.as_ref())
                            .is_some()
                        {
                            cx.notify();
                        }
                    }
                    InputEvent::Blur => this.cancel_custom_method(window, cx),
                    _ => {}
                },
            ),
            cx.subscribe_in(
                &mode,
                window,
                |this, _, event: &SelectEvent<Vec<&'static str>>, window, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    let Some((mode, _)) = MODES.iter().find(|(_, label)| label == value) else {
                        return;
                    };
                    if this.mode_value != *mode {
                        this.mode_value = *mode;
                        this.edited(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &profile,
                window,
                |this, _, event: &SelectEvent<Vec<&'static str>>, window, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    if this.profile_value.as_deref() != Some(*value) {
                        this.profile_value = Some((*value).to_owned());
                        this.edited(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &body_kind,
                window,
                |this, _, event: &SelectEvent<Vec<&'static str>>, window, cx| {
                    let SelectEvent::Confirm(Some(value)) = event else {
                        return;
                    };
                    if let Some(kind) = BodyKind::parse(value) {
                        this.set_body_kind(kind, window, cx);
                    }
                },
            ),
            cx.subscribe_in(&json_body, window, Self::on_body_event),
            cx.subscribe_in(&text_body, window, Self::on_body_event),
        ];
        Self {
            api,
            loaded: None,
            method,
            method_value: "GET".to_owned(),
            custom_method,
            editing_method: false,
            method_error: None,
            mode,
            mode_value: SendMode::Direct,
            profile,
            profile_value: None,
            browser_cookies: false,
            url,
            defined_vars: None,
            env: None,
            url_hint: None,
            query: Vec::new(),
            headers: Vec::new(),
            form: Vec::new(),
            expect: Vec::new(),
            body_kind,
            body_kind_value: BodyKind::None,
            json_body,
            text_body,
            active_tab: RequestTab::Query,
            sending: false,
            dirty: false,
            saving: false,
            reload_after_save: false,
            status: SaveStatus::Saved,
            debounce: None,
            save_task: None,
            load_task: None,
            saves: 0,
            _subscriptions: subscriptions,
        }
    }

    fn on_body_event(
        &mut self,
        _: &Entity<EditorState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let InputEvent::Change = event {
            self.edited(window, cx);
        }
    }

    /// The open request's id, if any.
    pub fn request_id(&self) -> Option<&RequestId> {
        self.loaded.as_ref().map(|l| &l.id)
    }

    #[cfg(test)]
    pub fn revision(&self) -> Option<Revision> {
        self.loaded.as_ref().map(|l| l.revision)
    }

    /// Whether typing hasn't reached the backend yet (pending or in flight).
    pub fn has_pending_edit(&self) -> bool {
        self.dirty || self.saving
    }

    pub fn set_sending(&mut self, sending: bool, cx: &mut Context<Self>) {
        self.sending = sending;
        cx.notify();
    }

    /// The names `{{variables}}` can use with the active environment `env`,
    /// for highlighting the URL.
    pub fn set_variables(
        &mut self,
        defined: Option<HashSet<String>>,
        env: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.defined_vars = defined;
        self.env = env;
        self.refresh_url_highlights(cx);
    }

    /// Colors the URL's `{{variables}}` and updates the hint under it.
    fn refresh_url_highlights(&mut self, cx: &mut Context<Self>) {
        let url = self.url.read(cx).value();
        let view = present::template_vars(&url, self.defined_vars.as_ref());
        let vars = match &view {
            present::TemplateView::Vars(vars) => vars.as_slice(),
            present::TemplateView::Invalid(_) => &[],
        };
        ui::highlight_template(&self.url, vars, cx);
        let hint = present::template_hint(&view, self.env.as_deref());
        if hint != self.url_hint {
            self.url_hint = hint;
            cx.notify();
        }
    }

    #[cfg(test)]
    pub fn url_hint(&self) -> Option<&str> {
        self.url_hint.as_deref()
    }

    pub fn url_focus_handle(&self, cx: &App) -> FocusHandle {
        self.url.focus_handle(cx)
    }

    #[cfg(test)]
    pub fn url_input(&self) -> Entity<InputState> {
        self.url.clone()
    }

    /// Opens request `id`: saves pending edits of the current one first,
    /// then fetches `id` with `request.get`.
    pub fn open(&mut self, workspace: &str, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            self.save(window, cx);
        }
        let get = self
            .api
            .call::<RequestOutput>("request.get", json!({ "workspace": workspace, "id": id }));
        let workspace = workspace.to_owned();
        let id = id.to_owned();
        self.load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = get.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => match RequestId::new(&id) {
                    Ok(id) => this.apply(workspace, id, out, window, cx),
                    Err(e) => cx.emit(EditorEvent::Notify(e.to_string())),
                },
                Err(e) => cx.emit(EditorEvent::Notify(present::error_summary(&e))),
            })
            .ok();
        }));
    }

    /// Clears the editor (the request was deleted, or the workspace closed).
    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loaded = None;
        self.dirty = false;
        self.debounce = None;
        self.url.update(cx, |s, cx| s.set_value("", window, cx));
        self.refresh_url_highlights(cx);
        self.query.clear();
        self.headers.clear();
        self.form.clear();
        cx.notify();
    }

    /// Something changed the request outside this editor. Reloads it, unless
    /// typing is pending: then it waits for the save to complete.
    pub fn external_change(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_pending_edit() {
            self.reload_after_save = true;
        } else {
            self.reload(false, window, cx);
        }
    }

    /// Fetches the open request again and shows it if its revision moved
    /// (or always, with `force`).
    fn reload(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loaded) = &self.loaded else { return };
        let get = self.api.call::<RequestOutput>(
            "request.get",
            json!({ "workspace": loaded.workspace, "id": loaded.id }),
        );
        let (workspace, id) = (loaded.workspace.clone(), loaded.id.clone());
        self.load_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = get.await;
            this.update_in(cx, |this, window, cx| {
                // The user may have moved on, or typed, while this ran.
                let Some(loaded) = &this.loaded else { return };
                if loaded.id != id {
                    return;
                }
                match result {
                    Ok(out) if !force && out.revision == loaded.revision => {}
                    Ok(_) if !force && this.has_pending_edit() => this.reload_after_save = true,
                    Ok(out) => this.apply(workspace, id, out, window, cx),
                    Err(e) if e.code == ErrorCode::NotFound => this.clear(window, cx),
                    Err(e) => cx.emit(EditorEvent::Notify(present::error_summary(&e))),
                }
            })
            .ok();
        }));
    }

    /// Shows a request the caller already read.
    pub fn show(
        &mut self,
        workspace: String,
        id: RequestId,
        out: RequestOutput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply(workspace, id, out, window, cx);
    }

    /// Replaces the editor's contents with a freshly read request.
    fn apply(
        &mut self,
        workspace: String,
        id: RequestId,
        out: RequestOutput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let request = &out.request;
        let same_request = self.loaded.as_ref().is_some_and(|l| l.id == id);
        self.method_value = request.method.as_str().to_owned();
        self.editing_method = false;
        self.method_error = None;
        self.sync_method_select(window, cx);
        self.mode_value = request.mode;
        let mode = mode_label(request.mode);
        self.mode
            .update(cx, |s, cx| s.set_selected_value(&mode, window, cx));
        self.profile_value = request.profile.clone();
        let profile = PROFILES
            .iter()
            .copied()
            .find(|p| Some(*p) == request.profile.as_deref().or(Some(PROFILES[0])));
        self.profile.update(cx, |s, cx| match profile {
            Some(p) => s.set_selected_value(&p, window, cx),
            None => s.set_selected_index(None, window, cx),
        });
        self.browser_cookies = request.cookies == CookieSource::Browser;
        let url = request.url.clone();
        self.url.update(cx, |s, cx| s.set_value(url, window, cx));
        self.refresh_url_highlights(cx);
        self.query = self.kv_rows(KvList::Query, &request.query, window, cx);
        self.headers = self.kv_rows(KvList::Headers, &request.headers, window, cx);
        let kind = BodyKind::of(&request.body);
        self.body_kind_value = kind;
        self.body_kind
            .update(cx, |s, cx| s.set_selected_value(&kind.label(), window, cx));
        let (json_text, text_text, fields) = match &request.body {
            Body::None => (String::new(), String::new(), &[][..]),
            Body::Json { content } => (content.clone(), String::new(), &[][..]),
            Body::Text { content, .. } => (String::new(), content.clone(), &[][..]),
            Body::Form { fields } => (String::new(), String::new(), fields.as_slice()),
        };
        self.json_body
            .update(cx, |s, cx| s.set_value(json_text, window, cx));
        self.text_body
            .update(cx, |s, cx| s.set_value(text_text, window, cx));
        self.form = self.kv_rows(KvList::Form, fields, window, cx);
        let checks: Vec<KeyValue> = expect_rows::rows(&request.expect, &request.capture)
            .into_iter()
            .map(|(check, expected)| KeyValue::new(check, expected))
            .collect();
        self.expect = self.kv_rows(KvList::Expect, &checks, window, cx);
        if !same_request {
            self.active_tab = if request.body.is_none() {
                RequestTab::Query
            } else {
                RequestTab::Body
            };
        }
        self.loaded = Some(Loaded {
            workspace,
            id,
            base: out.request,
            revision: out.revision,
        });
        self.dirty = false;
        self.debounce = None;
        self.reload_after_save = false;
        self.status = SaveStatus::Saved;
        cx.notify();
    }

    /// Rows for `items`, plus a blank row to type a new one into.
    fn kv_rows(
        &self,
        list: KvList,
        items: &[KeyValue],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<KvRow> {
        items
            .iter()
            .map(|kv| (kv.name.as_str(), kv.value.as_str(), kv.enabled))
            .chain([("", "", true)])
            .map(|(name, value, enabled)| new_row(list, name, value, enabled, window, cx))
            .collect()
    }

    fn rows_mut(&mut self, list: KvList) -> &mut Vec<KvRow> {
        match list {
            KvList::Query => &mut self.query,
            KvList::Headers => &mut self.headers,
            KvList::Form => &mut self.form,
            KvList::Expect => &mut self.expect,
        }
    }

    /// A row's input changed: keep a blank row at the end, then save.
    fn row_edited(
        &mut self,
        list: KvList,
        input: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typed_in_last = self
            .rows_mut(list)
            .last()
            .is_some_and(|row| row.name == *input || row.value == *input);
        if typed_in_last {
            let row = new_row(list, "", "", true, window, cx);
            self.rows_mut(list).push(row);
        }
        self.edited(window, cx);
    }

    fn toggle_row(
        &mut self,
        list: KvList,
        ix: usize,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(row) = self.rows_mut(list).get_mut(ix) {
            row.enabled = enabled;
            self.edited(window, cx);
        }
    }

    fn remove_row(&mut self, list: KvList, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows_mut(list);
        // The trailing blank row stays.
        if ix + 1 < rows.len() {
            rows.remove(ix);
            self.edited(window, cx);
        }
    }

    fn set_body_kind(&mut self, kind: BodyKind, window: &mut Window, cx: &mut Context<Self>) {
        if kind == self.body_kind_value {
            return;
        }
        // Carry the text over between the JSON and text editors.
        match (self.body_kind_value, kind) {
            (BodyKind::Json, BodyKind::Text) => {
                let text = self.json_body.read(cx).value();
                self.text_body
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
            (BodyKind::Text, BodyKind::Json) => {
                let text = self.text_body.read(cx).value();
                self.json_body
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            }
            _ => {}
        }
        self.body_kind_value = kind;
        self.edited(window, cx);
    }

    /// Shows `method_value` in the select, adding it as an entry when it is
    /// a custom method.
    fn sync_method_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = SharedString::from(self.method_value.clone());
        let labels = method_labels(&self.method_value);
        self.method.update(cx, |s, cx| {
            s.set_items(labels, window, cx);
            s.set_selected_value(&value, window, cx);
        });
    }

    /// "Custom…" was chosen: show the method field in place of the select.
    fn start_custom_method(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = if present::METHODS.contains(&self.method_value.as_str()) {
            String::new()
        } else {
            self.method_value.clone()
        };
        self.custom_method
            .update(cx, |s, cx| s.set_value(current, window, cx));
        self.editing_method = true;
        self.method_error = None;
        self.custom_method.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Enter in the method field: saves a valid method, or keeps the field
    /// open with a hint.
    fn confirm_custom_method(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.custom_method.read(cx).value().to_string();
        match present::parse_custom_method(&text) {
            Ok(method) => {
                self.editing_method = false;
                self.method_error = None;
                let changed = self.method_value != method.as_str();
                self.method_value = method.as_str().to_owned();
                self.sync_method_select(window, cx);
                if changed {
                    self.edited(window, cx);
                }
                cx.notify();
            }
            Err(hint) => {
                self.method_error = Some((text, hint));
                cx.notify();
            }
        }
    }

    /// The method field lost focus without a valid method: back to the
    /// select, unchanged.
    fn cancel_custom_method(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing_method {
            return;
        }
        self.editing_method = false;
        self.method_error = None;
        self.sync_method_select(window, cx);
        cx.notify();
    }

    /// The method the select shows.
    #[cfg(test)]
    pub fn method_select_value(&self, cx: &App) -> Option<SharedString> {
        self.method.read(cx).selected_value().cloned()
    }

    #[cfg(test)]
    pub fn custom_method_input(&self) -> Option<Entity<InputState>> {
        self.editing_method.then(|| self.custom_method.clone())
    }

    #[cfg(test)]
    pub fn method_error(&self) -> Option<&str> {
        self.method_error.as_ref().map(|(_, hint)| hint.as_str())
    }

    #[cfg(test)]
    pub fn choose_method(&mut self, label: &str, window: &mut Window, cx: &mut Context<Self>) {
        if label == present::CUSTOM_METHOD {
            self.start_custom_method(window, cx);
        } else {
            self.method_value = label.to_owned();
            self.sync_method_select(window, cx);
            self.edited(window, cx);
        }
    }

    /// The request as currently edited, or `None` when nothing is open.
    pub fn draft(&self, cx: &App) -> Option<Request> {
        let base = &self.loaded.as_ref()?.base;
        let body = match self.body_kind_value {
            BodyKind::None => Body::None,
            BodyKind::Json => Body::Json {
                content: self.json_body.read(cx).value().to_string(),
            },
            BodyKind::Text => Body::Text {
                content: self.text_body.read(cx).value().to_string(),
                content_type: match &base.body {
                    Body::Text { content_type, .. } => content_type.clone(),
                    _ => None,
                },
            },
            BodyKind::Form => Body::Form {
                fields: read_rows(&self.form, cx),
            },
        };
        // Rows that don't parse keep the saved checks (the tab shows why).
        let (expect, capture) = self
            .expect_draft(cx)
            .unwrap_or_else(|_| (base.expect.clone(), base.capture.clone()));
        Some(Request {
            name: base.name.clone(),
            method: Method::new(&self.method_value).unwrap_or_else(|_| base.method.clone()),
            url: self.url.read(cx).value().to_string(),
            mode: self.mode_value,
            profile: self.profile_value.clone(),
            cookies: if self.browser_cookies {
                CookieSource::Browser
            } else {
                CookieSource::None
            },
            query: read_rows(&self.query, cx),
            headers: read_rows(&self.headers, cx),
            body,
            settings: base.settings.clone(),
            expect,
            capture,
        })
    }

    /// The Expect tab's rows as `[expect]` and `[capture]`, or why not.
    fn expect_draft(&self, cx: &App) -> Result<(Expect, IndexMap<String, Capture>), String> {
        let base = self
            .loaded
            .as_ref()
            .map(|l| l.base.capture.clone())
            .unwrap_or_default();
        let rows: Vec<(String, String)> = read_rows(&self.expect, cx)
            .into_iter()
            .map(|kv| (kv.name, kv.value))
            .collect();
        expect_rows::parse(&rows, &base)
    }

    /// Unsaved changes as a patch over the last saved request, for sending
    /// before the debounced save lands.
    pub fn unsaved_patch(&self, cx: &App) -> Option<RequestPatch> {
        let loaded = self.loaded.as_ref()?;
        diff_patch(&loaded.base, &self.draft(cx)?)
    }

    /// Something was edited: save after a pause in typing.
    fn edited(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loaded.is_none() {
            return;
        }
        self.dirty = true;
        self.status = SaveStatus::Edited;
        // Replacing the task drops (cancels) the previous timer.
        let timer = cx.background_executor().timer(SAVE_DEBOUNCE);
        self.debounce = Some(cx.spawn_in(window, async move |this, cx| {
            timer.await;
            this.update_in(cx, |this, window, cx| this.save(window, cx))
                .ok();
        }));
        cx.notify();
    }

    /// Sends pending edits with `request.update` now.
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.debounce = None;
        if self.saving {
            // The save in flight reschedules when it completes.
            return;
        }
        let (Some(loaded), Some(draft)) = (self.loaded.clone(), self.draft(cx)) else {
            return;
        };
        self.dirty = false;
        let Some(patch) = diff_patch(&loaded.base, &draft) else {
            self.status = SaveStatus::Saved;
            self.after_save(window, cx);
            return;
        };
        self.saving = true;
        self.saves += 1;
        self.status = SaveStatus::Saving;
        let update = self.api.call::<RequestOutput>(
            "request.update",
            json!({
                "workspace": loaded.workspace,
                "id": loaded.id,
                "patch": patch,
                "expected_revision": loaded.revision,
            }),
        );
        let id = loaded.id;
        self.save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = update.await;
            this.update_in(cx, |this, window, cx| {
                this.save_finished(&id, result, window, cx)
            })
            .ok();
        }));
        cx.notify();
    }

    fn save_finished(
        &mut self,
        id: &RequestId,
        result: Result<RequestOutput, ActionError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.saving = false;
        let current = self.loaded.as_ref().is_some_and(|l| l.id == *id);
        match result {
            Ok(out) => {
                if let Some(loaded) = self.loaded.as_mut().filter(|_| current) {
                    loaded.base = out.request;
                    loaded.revision = out.revision;
                }
                self.status = SaveStatus::Saved;
            }
            Err(e) if e.code == ErrorCode::Conflict && current => {
                self.dirty = false;
                self.reload_after_save = false;
                cx.emit(EditorEvent::Notify(
                    "Request changed on disk; reloaded".to_owned(),
                ));
                self.reload(true, window, cx);
                return;
            }
            Err(e) => {
                let message = present::error_summary(&e);
                self.status = SaveStatus::Failed(message.clone());
                cx.emit(EditorEvent::Notify(format!("Could not save: {message}")));
            }
        }
        self.after_save(window, cx);
    }

    /// Runs what waited for a save: more typing, or a deferred reload.
    fn after_save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty {
            self.save(window, cx);
        } else if std::mem::take(&mut self.reload_after_save) {
            self.reload(false, window, cx);
        }
        cx.notify();
    }

    fn render_tab_content(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.active_tab {
            RequestTab::Query => render_kv(KvList::Query, &self.query, cx),
            RequestTab::Headers => render_kv(KvList::Headers, &self.headers, cx),
            RequestTab::Body => self.render_body(cx),
            RequestTab::Expect => {
                let theme = cx.theme();
                let (color, hint) = match self.expect_draft(cx) {
                    Err(e) => (theme.danger, format!("Not saved: {e}")),
                    Ok(_) => (
                        theme.muted_foreground,
                        format!(
                            "{}. Expected: a value, ~regex for headers, JSON or text for $ paths \
                             ({{\"exists\": true}}, {{\"type\": \"string\"}}). Captures feed later \
                             sends as {{{{name}}}} until the environment changes.",
                            expect_rows::CHECK_HELP
                        ),
                    ),
                };
                ui::v_flex()
                    .size_full()
                    .child(div().flex_1().min_h_0().child(render_kv(
                        KvList::Expect,
                        &self.expect,
                        cx,
                    )))
                    .child(div().px_3().py_2().text_xs().text_color(color).child(hint))
                    .into_any_element()
            }
        }
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let content = match self.body_kind_value {
            BodyKind::None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(muted)
                .child("This request has no body")
                .into_any_element(),
            BodyKind::Json => div()
                .size_full()
                .child(Editor::new(&self.json_body).h(relative(1.)))
                .into_any_element(),
            BodyKind::Text => div()
                .size_full()
                .child(Editor::new(&self.text_body).h(relative(1.)))
                .into_any_element(),
            BodyKind::Form => render_kv(KvList::Form, &self.form, cx),
        };
        ui::v_flex()
            .size_full()
            .p_2()
            .gap_2()
            .child(
                ui::h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child("Body type")
                    .child(
                        div()
                            .w(px(110.))
                            .child(Select::new(&self.body_kind).small()),
                    ),
            )
            .child(div().flex_1().min_h_0().child(content))
            .into_any_element()
    }

    pub(crate) fn tab_label(&self, tab: RequestTab, cx: &App) -> SharedString {
        let count = |rows: &[KvRow]| {
            rows.iter()
                .filter(|r| !r.name.read(cx).value().is_empty())
                .count()
        };
        let (name, n) = match tab {
            RequestTab::Query => ("Query", count(&self.query)),
            RequestTab::Headers => ("Headers", count(&self.headers)),
            RequestTab::Body => ("Body", 0),
            RequestTab::Expect => ("Expect", count(&self.expect)),
        };
        if n == 0 {
            name.into()
        } else {
            format!("{name} ({n})").into()
        }
    }

    fn status_label(&self) -> &str {
        match &self.status {
            SaveStatus::Saved => "Saved",
            SaveStatus::Edited => "Edited",
            SaveStatus::Saving => "Saving…",
            SaveStatus::Failed(_) => "Not saved",
        }
    }
}

/// The method select's entries for a request using `current`.
fn method_labels(current: &str) -> Vec<SharedString> {
    present::method_options(current)
        .into_iter()
        .map(SharedString::from)
        .collect()
}

fn new_row(
    list: KvList,
    name: &str,
    value: &str,
    enabled: bool,
    window: &mut Window,
    cx: &mut Context<RequestEditor>,
) -> KvRow {
    let name = ui::text_input("Name", name.to_owned(), window, cx);
    let value = ui::text_input("Value", value.to_owned(), window, cx);
    let subscribe =
        |input: &Entity<InputState>, window: &mut Window, cx: &mut Context<RequestEditor>| {
            cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, window, cx| {
                    if let InputEvent::Change = event {
                        this.row_edited(list, input, window, cx);
                    }
                },
            )
        };
    let subscriptions = [subscribe(&name, window, cx), subscribe(&value, window, cx)];
    KvRow {
        enabled,
        name,
        value,
        _subscriptions: subscriptions,
    }
}

/// The rows as key/values; rows without a name are skipped.
fn read_rows(rows: &[KvRow], cx: &App) -> Vec<KeyValue> {
    rows.iter()
        .filter_map(|r| {
            let name = r.name.read(cx).value();
            (!name.is_empty()).then(|| KeyValue {
                name: name.to_string(),
                value: r.value.read(cx).value().to_string(),
                enabled: r.enabled,
            })
        })
        .collect()
}

/// The patch that turns `base` into `draft`, or `None` if they are equal.
/// Lists are replaced whole: the editor owns their order.
pub fn diff_patch(base: &Request, draft: &Request) -> Option<RequestPatch> {
    let mut patch = RequestPatch::default();
    if draft.method != base.method {
        patch.method = Some(draft.method.clone());
    }
    if draft.url != base.url {
        patch.url = Some(draft.url.clone());
    }
    if draft.mode != base.mode {
        patch.mode = Some(draft.mode);
    }
    if draft.profile != base.profile {
        patch.profile = Some(draft.profile.clone());
    }
    if draft.cookies != base.cookies {
        patch.cookies = Some(draft.cookies);
    }
    if draft.query != base.query {
        patch.query = vec![KeyValueOp::ReplaceAll {
            items: draft.query.clone(),
        }];
    }
    if draft.headers != base.headers {
        patch.headers = vec![KeyValueOp::ReplaceAll {
            items: draft.headers.clone(),
        }];
    }
    if draft.body != base.body {
        patch.body = Some(draft.body.clone());
    }
    if draft.expect != base.expect {
        patch.expect = Some(draft.expect.clone());
    }
    if draft.capture != base.capture {
        patch.capture = Some(draft.capture.clone());
    }
    (patch != RequestPatch::default()).then_some(patch)
}

fn render_kv(list: KvList, rows: &[KvRow], cx: &mut Context<RequestEditor>) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let last = rows.len().saturating_sub(1);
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
                .child(div().w(px(20.)))
                .child(div().flex_1().child(if list == KvList::Expect {
                    "Check"
                } else {
                    "Name"
                }))
                .child(div().flex_1().child(if list == KvList::Expect {
                    "Expected"
                } else {
                    "Value"
                }))
                .child(div().w(px(24.))),
        )
        .children(rows.iter().enumerate().map(|(ix, row)| {
            let id = format!("{list:?}-{ix}");
            ui::h_flex()
                .gap_2()
                // Checks have no enabled flag: remove a row instead.
                .child(
                    div()
                        .w(px(20.))
                        .flex()
                        .justify_center()
                        .when(list != KvList::Expect, |d| {
                            d.child(
                                Checkbox::new(SharedString::from(format!("{id}-on")))
                                    .checked(row.enabled)
                                    .on_click(cx.listener(
                                        move |this, checked: &bool, window, cx| {
                                            this.toggle_row(list, ix, *checked, window, cx);
                                        },
                                    )),
                            )
                        }),
                )
                .child(div().flex_1().child(Input::new(&row.name).small()))
                .child(div().flex_1().child(Input::new(&row.value).small()))
                .child(div().w(px(24.)).when(ix < last, |d| {
                    d.child(
                        Button::new(SharedString::from(format!("{id}-rm")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Remove")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_row(list, ix, window, cx);
                            })),
                    )
                }))
        }))
        .into_any_element()
}

impl Render for RequestEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        if self.loaded.is_none() {
            return ui::v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .bg(theme.background)
                .text_sm()
                .text_color(muted)
                .child("Select a request in the sidebar, or create one with +")
                .into_any_element();
        }
        let name = self
            .loaded
            .as_ref()
            .map(|l| l.base.name.clone())
            .unwrap_or_default();
        let selected = RequestTab::ALL
            .iter()
            .position(|t| *t == self.active_tab)
            .unwrap_or(0);
        let tabs = RequestTab::ALL.map(|t| Tab::new().label(self.tab_label(t, cx)));
        let send = if self.sending {
            Button::new("cancel-send")
                .label("Cancel")
                .on_click(|_, window, cx| window.dispatch_action(Box::new(CancelSend), cx))
        } else {
            Button::new("send")
                .primary()
                .label("Send")
                .on_click(|_, window, cx| window.dispatch_action(Box::new(Invoke::send()), cx))
        };
        let status_color = match self.status {
            SaveStatus::Failed(_) => theme.danger,
            _ => muted,
        };
        ui::v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                ui::h_flex()
                    .h(px(36.))
                    .px_3()
                    .gap_3()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .text_sm()
                    .child(div().flex_1().truncate().child(name))
                    .child(
                        div()
                            .text_xs()
                            .text_color(status_color)
                            .child(self.status_label().to_owned()),
                    ),
            )
            .child(
                ui::h_flex()
                    .p_2()
                    .gap_2()
                    .flex_none()
                    .child(div().w(px(132.)).flex_none().child(Select::new(&self.mode)))
                    .when(self.mode_value == SendMode::Impersonated, |row| {
                        row.child(
                            div()
                                .w(px(112.))
                                .flex_none()
                                .child(Select::new(&self.profile)),
                        )
                    })
                    .child(div().w(px(116.)).flex_none().map(|d| {
                        if self.editing_method {
                            // Escape gives up on the custom method.
                            d.on_action(cx.listener(|this, _: &Escape, window, cx| {
                                this.cancel_custom_method(window, cx);
                            }))
                            .child(Input::new(&self.custom_method))
                        } else {
                            d.child(Select::new(&self.method))
                        }
                    }))
                    .child(div().flex_1().child(Input::new(&self.url)))
                    // In-page requests use the tab's own cookies.
                    .when(self.mode_value != SendMode::InPage, |row| {
                        row.child(
                            Checkbox::new("browser-cookies")
                                .label("Browser cookies")
                                .checked(self.browser_cookies)
                                .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                    this.browser_cookies = *checked;
                                    this.edited(window, cx);
                                })),
                        )
                    })
                    .child(send),
            )
            .when_some(self.url_hint.clone(), |col, hint| {
                col.child(
                    ui::h_flex()
                        .px_3()
                        .pb_1()
                        .gap_1()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.warning)
                        .child(ui::Icon::new(IconName::TriangleAlert).xsmall())
                        .child(hint),
                )
            })
            .when_some(self.method_error.clone(), |col, (_, hint)| {
                col.child(
                    div()
                        .px_3()
                        .pb_1()
                        .flex_none()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(hint),
                )
            })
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
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Request {
        let mut r = Request::new("List users", Method::get(), "{{base_url}}/users");
        r.query = vec![KeyValue::new("page", "1")];
        r
    }

    #[test]
    fn equal_requests_need_no_patch() {
        assert_eq!(diff_patch(&base(), &base()), None);
    }

    #[test]
    fn patch_only_carries_changed_fields() {
        let mut draft = base();
        draft.url = "{{base_url}}/v2/users".into();
        let patch = diff_patch(&base(), &draft).unwrap_or_default();
        assert_eq!(patch.url.as_deref(), Some("{{base_url}}/v2/users"));
        assert!(patch.method.is_none() && patch.query.is_empty() && patch.body.is_none());
    }

    #[test]
    fn list_changes_replace_the_whole_list() {
        let mut draft = base();
        draft.query[0].enabled = false;
        draft
            .headers
            .push(KeyValue::new("Accept", "application/json"));
        draft.body = Body::Json {
            content: "{}".into(),
        };
        let patch = diff_patch(&base(), &draft).unwrap_or_default();
        assert_eq!(
            patch.query,
            [KeyValueOp::ReplaceAll {
                items: draft.query.clone()
            }]
        );
        assert_eq!(
            patch.headers,
            [KeyValueOp::ReplaceAll {
                items: draft.headers.clone()
            }]
        );
        assert_eq!(patch.body, Some(draft.body));
    }

    #[test]
    fn mode_profile_and_cookies_are_patched() {
        let mut draft = base();
        draft.mode = SendMode::Impersonated;
        draft.profile = Some("firefox".into());
        draft.cookies = CookieSource::Browser;
        let patch = diff_patch(&base(), &draft).unwrap_or_default();
        assert_eq!(patch.mode, Some(SendMode::Impersonated));
        assert_eq!(patch.profile, Some(Some("firefox".into())));
        assert_eq!(patch.cookies, Some(CookieSource::Browser));
        // Back to the default profile is a reset, not "no change".
        let patch = diff_patch(&draft, &base()).unwrap_or_default();
        assert_eq!(patch.profile, Some(None));
    }
}
