//! The agent panel (ARCHITECTURE.md §7): sessions, a live transcript, a
//! prompt, and the agent's model and effort.
//!
//! A prompt starts `agent.run` as a detached job (`spawn_job`), so a long
//! run survives the panel and, on the daemon, the window. The transcript is
//! built from the agent events of the shown session ([`Transcript`]); the
//! job's result only adds how the run ended (a failure, a cancel).

use std::collections::HashMap;

use dispatcher_agent::{
    AgentConfigOutput, AgentRunOutput, AgentSessionsOutput,
    config::EFFORTS,
    session::{SessionSummary, SessionView},
};
use dispatcher_core::{
    action::{ActionError, ErrorCode, JobId, JobState, PendingApproval},
    events::Event,
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ListAlignment, ListState, ParentElement as _, Render,
    SharedString, Styled as _, Task, Window, div, list, prelude::FluentBuilder as _, px,
};
use serde_json::json;

use crate::{
    actions::{AGENT_CONTEXT, SendPrompt},
    api::{Api, decode},
    present,
    transcript::{EndNote, Row, ToolState, Transcript, event_session},
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, IconName, Input, InputEvent,
        InputState, NoticeKind, Select, SelectEvent, SelectState, Sizable as _, StyledExt as _,
        Textarea, TextareaState,
    },
};

/// What the panel asks of the app.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentPanelEvent {
    Notify(NoticeKind, String),
    /// Session titles by id, for the approval cards.
    SessionTitles(HashMap<String, String>),
    /// The shown session changed (`None`: a new chat). After a stored
    /// session loads, the app re-applies its pending approvals.
    SessionShown(Option<String>),
}

/// The `secret.set` input that stores the Anthropic key where the agent
/// reads it: service `dispatcher:providers`, account `api-key/anthropic`
/// (`dispatcher_agent::credentials::secret_key("anthropic")`).
pub fn api_key_input(key: &str) -> serde_json::Value {
    json!({
        "workspace_id": "providers",
        "environment": "api-key",
        "name": "anthropic",
        "value": key,
    })
}

/// The notice for a failed `secret.set`. `not_found` (a backend without the
/// action) and `unsupported` (a store that cannot save, such as env-only)
/// both mean there is nowhere to keep the key.
pub fn api_key_error(error: &ActionError) -> String {
    match error.code {
        ErrorCode::NotFound | ErrorCode::Unsupported => {
            "Cannot save the API key: secret storage unavailable".to_owned()
        }
        _ => format!("Cannot save the API key: {}", present::error_summary(error)),
    }
}

/// An `agent.run` job this panel started.
struct Run {
    session: String,
    /// Unknown until `spawn_job` answers.
    job: Option<JobId>,
    stop_requested: bool,
}

pub struct AgentPanel {
    focus_handle: FocusHandle,
    api: Api,
    /// The open workspace id, passed to `agent.run`.
    workspace: Option<String>,
    /// The session shown; `None` is a new chat (its id is made on send).
    session: Option<String>,
    pub(crate) transcript: Transcript,
    list: ListState,
    prompt: Entity<TextareaState>,
    sessions: Vec<SessionSummary>,
    session_select: Entity<SelectState<Vec<SharedString>>>,
    /// Session ids in the select's order.
    session_ids: Vec<String>,
    model: Entity<InputState>,
    effort: Entity<SelectState<Vec<&'static str>>>,
    config: Option<AgentConfigOutput>,
    run: Option<Run>,
    tasks: Vec<Task<()>>,
}

impl EventEmitter<AgentPanelEvent> for AgentPanel {}

impl AgentPanel {
    pub fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt = ui::prompt_input(
            "Ask the agent… (Enter to send, Shift-Enter for a newline)",
            8,
            window,
            cx,
        );
        cx.subscribe_in(
            &prompt,
            window,
            |this, _, event: &InputEvent, window, cx| {
                // ⌘↵ arrives as `SendPrompt` (actions.rs); only a plain Enter here.
                if let InputEvent::PressEnter {
                    secondary: false,
                    shift: false,
                } = event
                {
                    this.send(window, cx);
                }
            },
        )
        .detach();
        let model = ui::text_input("Model", "", window, cx);
        cx.subscribe_in(&model, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                this.save_model(window, cx);
            }
        })
        .detach();
        let effort = ui::label_select(EFFORTS.to_vec(), 1, window, cx);
        cx.subscribe_in(
            &effort,
            window,
            |this, _, event: &SelectEvent<Vec<&'static str>>, window, cx| {
                if let SelectEvent::Confirm(Some(value)) = event {
                    this.configure(json!({ "effort": value }), window, cx);
                }
            },
        )
        .detach();
        let session_select = ui::string_select(Vec::new(), None, window, cx);
        Self::watch_session_select(&session_select, window, cx);
        let list = ListState::new(0, ListAlignment::Top, px(400.));
        list.set_follow_mode(gpui::FollowMode::Tail);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            api,
            workspace: None,
            session: None,
            transcript: Transcript::default(),
            list,
            prompt,
            sessions: Vec::new(),
            session_select,
            session_ids: Vec::new(),
            model,
            effort,
            config: None,
            run: None,
            tasks: Vec::new(),
        };
        this.refresh_sessions(window, cx);
        this.load_config(window, cx);
        this
    }

    fn watch_session_select(
        select: &Entity<SelectState<Vec<SharedString>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(
            select,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                let labels = session_labels(&this.sessions);
                if let Some(id) = labels
                    .iter()
                    .position(|l| l == label)
                    .and_then(|ix| this.session_ids.get(ix).cloned())
                {
                    this.open_session(id, window, cx);
                }
            },
        )
        .detach();
    }

    pub fn set_workspace(&mut self, workspace: Option<String>) {
        self.workspace = workspace;
    }

    #[cfg(test)]
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    #[cfg(test)]
    pub fn is_running(&self) -> bool {
        self.run.is_some()
    }

    pub fn prompt_focus(&self, cx: &App) -> FocusHandle {
        self.prompt.read(cx).focus_handle(cx)
    }

    #[cfg(test)]
    pub fn sessions(&self) -> &[SessionSummary] {
        &self.sessions
    }

    // ---- Events ------------------------------------------------------------

    /// Every backend event; the panel picks what concerns it.
    pub fn on_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(session) = event_session(event) {
            if Some(session) == self.session.as_deref() {
                let before = self.transcript.rows.len();
                if let Some(first) = self.transcript.apply(event) {
                    self.rows_changed(first, before, cx);
                }
            }
            if matches!(event, Event::AgentFinished { .. }) {
                self.refresh_sessions(window, cx);
            }
            return;
        }
        if let Event::JobFinished { job_id, .. } = event
            && self
                .run
                .as_ref()
                .is_some_and(|r| r.job.as_ref() == Some(job_id))
        {
            self.collect_job(job_id.clone(), window, cx);
        }
    }

    /// An approval appeared: mark the matching tool card.
    pub fn approval_added(&mut self, approval: &PendingApproval, cx: &mut Context<Self>) {
        let dispatcher_core::action::Caller::Agent { session } = &approval.caller else {
            return;
        };
        if Some(session.as_str()) != self.session.as_deref() {
            return;
        }
        let before = self.transcript.rows.len();
        if let Some(ix) = self
            .transcript
            .approval_requested(&approval.action, &approval.approval_id)
        {
            self.rows_changed(ix, before, cx);
        }
    }

    pub fn approval_removed(&mut self, approval_id: &str, cx: &mut Context<Self>) {
        let before = self.transcript.rows.len();
        if let Some(ix) = self.transcript.approval_resolved(approval_id) {
            self.rows_changed(ix, before, cx);
        }
    }

    /// Re-measures rows from `first` on; `before` is the row count before
    /// the change.
    fn rows_changed(&mut self, first: usize, before: usize, cx: &mut Context<Self>) {
        let first = first.min(before);
        let after = self.transcript.rows.len();
        self.list.splice(first..before, after - first);
        cx.notify();
    }

    fn reset_rows(&mut self, cx: &mut Context<Self>) {
        self.list.reset(self.transcript.rows.len());
        self.list.scroll_to_end();
        cx.notify();
    }

    // ---- Sessions ----------------------------------------------------------

    pub fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() {
            self.notify(NoticeKind::Info, "Stop the current run first", cx);
            return;
        }
        self.session = None;
        self.transcript = Transcript::default();
        self.reset_rows(cx);
        self.session_select.update(cx, |s, cx| {
            s.set_selected_index(None, window, cx);
        });
        self.prompt_focus(cx).focus(window, cx);
        cx.emit(AgentPanelEvent::SessionShown(None));
    }

    pub fn open_session(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.as_deref() == Some(id.as_str()) {
            return;
        }
        if self.run.is_some() {
            self.notify(NoticeKind::Info, "Stop the current run first", cx);
            return;
        }
        let load = self
            .api
            .call::<SessionView>("agent.session", json!({ "session": id }));
        self.session = Some(id);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            this.update(cx, |this, cx| match result {
                Ok(view) if this.session.as_deref() == Some(view.summary.id.as_str()) => {
                    this.transcript = Transcript::from_session(&view);
                    this.reset_rows(cx);
                    cx.emit(AgentPanelEvent::SessionShown(Some(view.summary.id)));
                }
                Ok(_) => {}
                Err(e) => this.notify(
                    NoticeKind::Error,
                    format!("Cannot load the session: {}", present::error_summary(&e)),
                    cx,
                ),
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Shows state read before the window opened, so the first frame has it.
    pub fn show_preloaded(
        &mut self,
        sessions: Vec<SessionSummary>,
        config: Option<AgentConfigOutput>,
        session: Option<SessionView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = session {
            self.session = Some(view.summary.id.clone());
            self.transcript = Transcript::from_session(&view);
            self.reset_rows(cx);
            cx.emit(AgentPanelEvent::SessionShown(Some(view.summary.id)));
        }
        self.set_sessions(sessions, window, cx);
        if let Some(config) = config {
            self.show_config(config, window, cx);
        }
    }

    pub fn refresh_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let list = self
            .api
            .call::<AgentSessionsOutput>("agent.sessions", json!({}));
        let task = cx.spawn_in(window, async move |this, cx| {
            // `not_found`: a backend without the agent. Nothing to list.
            let Ok(out) = list.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.set_sessions(out.sessions, window, cx);
            })
            .ok();
        });
        self.push_task(task);
    }

    fn set_sessions(
        &mut self,
        sessions: Vec<SessionSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let labels = session_labels(&sessions);
        let selected = self
            .session
            .as_ref()
            .and_then(|id| sessions.iter().position(|s| &s.id == id));
        self.session_ids = sessions.iter().map(|s| s.id.clone()).collect();
        let titles = sessions
            .iter()
            .map(|s| (s.id.clone(), s.title.clone()))
            .collect();
        self.sessions = sessions;
        self.session_select = ui::string_select(labels, selected, window, cx);
        Self::watch_session_select(&self.session_select, window, cx);
        cx.emit(AgentPanelEvent::SessionTitles(titles));
        cx.notify();
    }

    // ---- Running -----------------------------------------------------------

    fn on_send_prompt(&mut self, _: &SendPrompt, window: &mut Window, cx: &mut Context<Self>) {
        self.send(window, cx);
    }

    /// Sends the prompt as a new `agent.run` job.
    pub fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.run.is_some() {
            return;
        }
        let text = self.prompt.read(cx).value().trim().to_owned();
        if text.is_empty() {
            return;
        }
        let session = match &self.session {
            Some(session) => session.clone(),
            None => {
                let session = uuid::Uuid::new_v4().simple().to_string();
                cx.emit(AgentPanelEvent::SessionShown(Some(session.clone())));
                session
            }
        };
        self.session = Some(session.clone());
        self.prompt.update(cx, |p, cx| p.set_value("", window, cx));
        let before = self.transcript.rows.len();
        let ix = self.transcript.push_user(&text);
        self.rows_changed(ix, before, cx);
        let mut input = json!({ "session": session, "prompt": text });
        if let Some(workspace) = &self.workspace {
            input["workspace"] = json!(workspace);
        }
        let spawn = self.api.spawn_job("agent.run", input);
        self.run = Some(Run {
            session,
            job: None,
            stop_requested: false,
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = spawn.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(job) => {
                    let stop = this.run.as_mut().is_some_and(|run| {
                        run.job = Some(job.clone());
                        run.stop_requested
                    });
                    if stop {
                        this.stop(window, cx);
                    }
                    // A run that failed at once (no credentials) may have
                    // finished before we knew its id.
                    this.collect_job(job, window, cx);
                }
                Err(e) => {
                    this.run = None;
                    this.end_run(EndNote::from_error(&e), cx);
                }
            })
            .ok();
        });
        self.push_task(task);
        cx.notify();
    }

    /// Cancels the running job.
    pub fn stop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.run.as_mut() else {
            return;
        };
        let Some(job) = run.job.clone() else {
            run.stop_requested = true;
            return;
        };
        let cancel = self.api.cancel_job(job);
        let task = cx.spawn_in(window, async move |_, _| {
            let _ = cancel.await;
        });
        self.push_task(task);
    }

    /// Reads a finished job's result; does nothing while it still runs.
    fn collect_job(&mut self, job: JobId, window: &mut Window, cx: &mut Context<Self>) {
        let get = self.api.job(job.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(Some(snapshot)) = get.await else {
                return;
            };
            if !snapshot.state.is_finished() {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                if !this
                    .run
                    .as_ref()
                    .is_some_and(|r| r.job.as_ref() == Some(&job))
                {
                    return; // Already collected.
                }
                let run = this.run.take();
                let shown =
                    run.is_some_and(|r| Some(r.session.as_str()) == this.session.as_deref());
                let note = match snapshot.state {
                    JobState::Succeeded(output) => decode::<AgentRunOutput>(output)
                        .ok()
                        .and_then(|out| EndNote::from_stop_reason(&out.stop_reason)),
                    JobState::Failed(error) => Some(EndNote::from_error(&error)),
                    JobState::Cancelled => Some(EndNote::Cancelled),
                    JobState::Queued | JobState::Running => None,
                };
                if shown && let Some(note) = note {
                    this.end_run(note, cx);
                }
                this.refresh_sessions(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Pretends a run of `session` is in flight (tests of the swap path).
    #[cfg(test)]
    pub(crate) fn fake_run(&mut self, session: &str) {
        self.session = Some(session.to_owned());
        self.run = Some(Run {
            session: session.to_owned(),
            job: None,
            stop_requested: false,
        });
    }

    /// The backend was swapped (Settings started, stopped or restarted the
    /// daemon): a run in flight died with the old one, so end it instead of
    /// waiting for a job that no longer exists.
    pub fn backend_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(run) = self.run.take()
            && Some(run.session.as_str()) == self.session.as_deref()
        {
            self.end_run(
                EndNote::Failed {
                    kind: Some("interrupted".to_owned()),
                    message: "Interrupted: the backend restarted.".to_owned(),
                },
                cx,
            );
        }
        self.refresh_sessions(window, cx);
        cx.notify();
    }

    fn end_run(&mut self, note: EndNote, cx: &mut Context<Self>) {
        let before = self.transcript.rows.len();
        if let Some(ix) = self.transcript.end(note) {
            self.rows_changed(ix, before, cx);
        }
    }

    // ---- Settings ----------------------------------------------------------

    fn load_config(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let get = self
            .api
            .call::<AgentConfigOutput>("agent.config", json!({}));
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(out) = get.await else { return };
            this.update_in(cx, |this, window, cx| this.show_config(out, window, cx))
                .ok();
        });
        self.push_task(task);
    }

    fn show_config(&mut self, out: AgentConfigOutput, window: &mut Window, cx: &mut Context<Self>) {
        let model = out
            .config
            .model_for(out.config.provider)
            .unwrap_or_default();
        self.model
            .update(cx, |m, cx| m.set_value(model, window, cx));
        if let Some(ix) = EFFORTS.iter().position(|e| *e == out.config.effort) {
            self.effort.update(cx, |s, cx| {
                s.set_selected_index(Some(gpui_index(ix)), window, cx);
            });
        }
        self.config = Some(out);
        cx.notify();
    }

    fn save_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx).value().trim().to_owned();
        let current = self
            .config
            .as_ref()
            .and_then(|c| c.config.model_for(c.config.provider));
        if model.is_empty() || current.as_deref() == Some(model.as_str()) {
            return;
        }
        self.configure(json!({ "model": model }), window, cx);
    }

    fn configure(&mut self, patch: serde_json::Value, window: &mut Window, cx: &mut Context<Self>) {
        let call = self.api.call::<AgentConfigOutput>("agent.configure", patch);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => this.show_config(out, window, cx),
                Err(e) => this.notify(
                    NoticeKind::Error,
                    format!(
                        "Cannot change the agent settings: {}",
                        present::error_summary(&e)
                    ),
                    cx,
                ),
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Opens the "Set API key" dialog.
    pub fn prompt_api_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let on_save: ui::OnSave = std::rc::Rc::new(move |key, window, cx| {
            this.update(cx, |this, cx| this.save_api_key(key, window, cx))
                .ok();
        });
        ui::open_secret_dialog(
            "Set Anthropic API key".into(),
            "Stored in the keychain (service dispatcher:providers, account api-key/anthropic). \
             The agent reads it before ANTHROPIC_API_KEY and `ant auth login`."
                .into(),
            // A fresh input per dialog: no key outlives it.
            ui::masked_input("sk-ant-…", window, cx),
            on_save,
            window,
            cx,
        );
    }

    /// Stores `key` with `secret.set`. The key is never shown or logged.
    pub fn save_api_key(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        let key = key.trim().to_owned();
        if key.is_empty() {
            return;
        }
        let call = self.api.invoke("secret.set", api_key_input(&key));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update(cx, |this, cx| match result {
                Ok(_) => this.notify(NoticeKind::Success, "API key saved to the keychain", cx),
                Err(e) => this.notify(NoticeKind::Error, api_key_error(&e), cx),
            })
            .ok();
        });
        self.push_task(task);
    }

    fn notify(&mut self, kind: NoticeKind, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(AgentPanelEvent::Notify(kind, message.into()));
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    // ---- Rendering ---------------------------------------------------------

    fn render_row(&mut self, ix: usize, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.transcript.rows.get(ix).cloned() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let session = self.session.clone().unwrap_or_default();
        let body = match row {
            Row::User(text) => div()
                .p_2()
                .rounded(theme.radius)
                .bg(theme.secondary)
                .text_sm()
                .child(ui::markdown(
                    SharedString::from(format!("user-{session}-{ix}")),
                    text,
                ))
                .into_any_element(),
            Row::Assistant(text) => div()
                .text_sm()
                .child(ui::markdown(
                    SharedString::from(format!("assistant-{session}-{ix}")),
                    text,
                ))
                .into_any_element(),
            Row::Thinking(text) => div()
                .text_xs()
                .italic()
                .text_color(theme.muted_foreground)
                .child(last_line(&text))
                .into_any_element(),
            Row::Tool {
                action,
                preview,
                state,
                ..
            } => {
                let (mark, color, note) = match &state {
                    ToolState::Running => ("…", theme.muted_foreground, None),
                    ToolState::WaitingApproval(_) => {
                        ("⏸", theme.warning, Some("waiting for approval".to_owned()))
                    }
                    ToolState::Done { ok: true, summary } => {
                        ("✓", theme.success, Some(summary.clone()))
                    }
                    ToolState::Done { ok: false, summary } => {
                        ("✗", theme.danger, Some(summary.clone()))
                    }
                };
                ui::v_flex()
                    .p_2()
                    .gap_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(
                        ui::h_flex()
                            .gap_2()
                            .child(div().text_color(color).font_semibold().child(mark))
                            .child(
                                div()
                                    .font_family(theme.mono_font_family.clone())
                                    .font_semibold()
                                    .child(action),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(theme.muted_foreground)
                                    .child(preview),
                            ),
                    )
                    .when_some(note, |el, note| {
                        el.child(div().text_color(color).child(note))
                    })
                    .into_any_element()
            }
            Row::End(note) => {
                let color = match note {
                    EndNote::Cancelled => theme.muted_foreground,
                    EndNote::Refusal | EndNote::MaxTokens | EndNote::MaxIterations => theme.warning,
                    EndNote::NoCredentials | EndNote::Failed { .. } => theme.danger,
                };
                let lines = note.lines();
                ui::v_flex()
                    .p_2()
                    .gap_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(color)
                    .text_xs()
                    .child(div().text_color(color).font_semibold().child(note.title()))
                    .children(lines.into_iter().map(|line| div().child(line)))
                    .when(note == EndNote::NoCredentials, |el| {
                        el.child(
                            ui::h_flex().pt_1().child(
                                Button::new(SharedString::from(format!("set-key-{ix}")))
                                    .small()
                                    .primary()
                                    .label("Set API key…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.prompt_api_key(window, cx);
                                    })),
                            ),
                        )
                    })
                    .into_any_element()
            }
        };
        div().px_3().py_1().child(body).into_any_element()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        ui::v_flex()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(
                ui::h_flex()
                    .h(px(36.))
                    .px_2()
                    .gap_1()
                    .child(ui::Icon::new(IconName::Bot).small())
                    .child(div().text_sm().font_semibold().child("Agent"))
                    .child(
                        div().flex_1().min_w_0().child(
                            Select::new(&self.session_select)
                                .small()
                                .placeholder("Sessions"),
                        ),
                    )
                    .child(
                        Button::new("agent-new-chat")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Plus)
                            .tooltip("New chat")
                            .on_click(cx.listener(|this, _, window, cx| this.new_chat(window, cx))),
                    )
                    .child(
                        Button::new("agent-set-key")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Settings)
                            .tooltip("Set API key…")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.prompt_api_key(window, cx)),
                            ),
                    ),
            )
            .child(
                ui::h_flex()
                    .px_2()
                    .pb_2()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.model).xsmall()))
                    .child(div().w(px(96.)).child(Select::new(&self.effort).xsmall())),
            )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let running = self.run.is_some();
        ui::v_flex()
            .flex_none()
            .p_2()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .child(Textarea::new(&self.prompt))
            .child(
                ui::h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(match &self.workspace {
                                Some(_) => "Works in the open workspace",
                                None => "No workspace open",
                            }),
                    )
                    .child(if running {
                        Button::new("agent-stop")
                            .small()
                            .danger()
                            .icon(IconName::CircleX)
                            .label("Stop")
                            .on_click(cx.listener(|this, _, window, cx| this.stop(window, cx)))
                    } else {
                        Button::new("agent-send")
                            .small()
                            .primary()
                            .label("Send")
                            .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
                    }),
            )
    }
}

/// Labels for the session select, made unique so a label finds its id.
fn session_labels(sessions: &[SessionSummary]) -> Vec<SharedString> {
    let mut seen: HashMap<&str, usize> = HashMap::new();
    sessions
        .iter()
        .map(|s| {
            let n = seen.entry(s.title.as_str()).or_insert(0);
            *n += 1;
            if *n == 1 {
                SharedString::from(s.title.clone())
            } else {
                SharedString::from(format!("{} ({n})", s.title))
            }
        })
        .collect()
}

/// The last non-empty line of a progress update.
fn last_line(text: &str) -> String {
    text.lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn gpui_index(row: usize) -> ui::IndexPath {
    ui::IndexPath::default().row(row)
}

impl Focusable for AgentPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AgentPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx).into_any_element();
        let footer = self.render_footer(cx).into_any_element();
        let theme = cx.theme();
        let empty = self.transcript.rows.is_empty();
        let body = if empty {
            ui::v_flex()
                .flex_1()
                .p_4()
                .gap_2()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Ask the agent to inspect, create or send requests in this workspace.")
                .child("Writes and network calls wait for your approval.")
                .into_any_element()
        } else {
            list(self.list.clone(), cx.processor(Self::render_row))
                .flex_1()
                .size_full()
                .into_any_element()
        };
        ui::v_flex()
            .key_context(AGENT_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_send_prompt))
            .size_full()
            .bg(theme.sidebar)
            .child(header)
            .child(div().flex_1().min_h_0().child(body))
            .child(footer)
    }
}
