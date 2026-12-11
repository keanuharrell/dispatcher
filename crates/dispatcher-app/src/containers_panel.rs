//! The Containers panel (ARCHITECTURE.md §8c): the containers of an engine
//! with their state, start/stop/restart, a logs viewer that follows, and the
//! inspect JSON. Everything goes through the `container.*` actions.
//!
//! - The list comes from `container.list`; it refreshes on
//!   `ContainerChanged` events (changes made by any Dispatcher client) and
//!   every [`POLL_INTERVAL`] while the panel is visible (changes made with
//!   the `docker` CLI aren't announced).
//! - Selecting a running container follows its logs: `container.logs {
//!   follow: true }` runs as a job and its `ContainerLog` events append to a
//!   bounded buffer. A stopped one shows a snapshot. Changing the selection,
//!   hiding the panel or pressing Stop cancels the job.
//! - Nothing runs while the panel is hidden, so a window that never shows it
//!   never discovers engines.

use std::collections::VecDeque;
use std::time::Duration;

use dispatcher_core::{
    action::{ActionError, JobId},
    events::{ContainerLogLine, Event},
};
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, ScrollStrategy, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, UniformListScrollHandle, Window, div, prelude::FluentBuilder as _, px,
    uniform_list,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    api::Api,
    present,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Checkbox, Disableable as _, Editor,
        EditorState, IconName, NoticeKind, Select, SelectEvent, SelectState, Selectable as _,
        Sizable as _, StyledExt as _, Tab, TabBar,
    },
};

/// How often the list refreshes while the panel is visible.
pub const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Log lines kept in the viewer.
pub const MAX_LOG_LINES: usize = 5000;
/// Lines asked for when a container is selected.
const INITIAL_TAIL: u64 = 500;

/// A row of `container.list`, only the fields the panel shows.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ContainerRow {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub status: String,
    #[serde(default)]
    pub ports: Vec<PortRow>,
    #[serde(default)]
    pub compose_project: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PortRow {
    pub private: u16,
    #[serde(default)]
    pub public: Option<u16>,
    pub protocol: String,
}

impl ContainerRow {
    pub fn running(&self) -> bool {
        self.state == "running"
    }

    /// `8080→80/tcp, 53/udp`.
    pub fn ports_label(&self) -> String {
        self.ports
            .iter()
            .map(|p| match p.public {
                Some(public) => format!("{public}→{}/{}", p.private, p.protocol),
                None => format!("{}/{}", p.private, p.protocol),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Deserialize)]
struct ListOutput {
    engine: String,
    containers: Vec<ContainerRow>,
}

#[derive(Deserialize)]
struct EngineRow {
    name: String,
    is_default: bool,
    reachable: bool,
}

#[derive(Deserialize)]
struct EnginesOutput {
    engines: Vec<EngineRow>,
}

/// Lines of the logs viewer, oldest first, at most [`MAX_LOG_LINES`].
#[derive(Debug, Default, Clone)]
pub struct LogBuffer {
    lines: VecDeque<ContainerLogLine>,
    /// Lines dropped from the front.
    pub dropped: usize,
}

impl LogBuffer {
    pub fn push(&mut self, lines: impl IntoIterator<Item = ContainerLogLine>) {
        for line in lines {
            if self.lines.len() == MAX_LOG_LINES {
                self.lines.pop_front();
                self.dropped += 1;
            }
            self.lines.push_back(line);
        }
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.dropped = 0;
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn get(&self, ix: usize) -> Option<&ContainerLogLine> {
        self.lines.get(ix)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailTab {
    Logs,
    Inspect,
}

impl DetailTab {
    const ALL: [DetailTab; 2] = [DetailTab::Logs, DetailTab::Inspect];

    fn label(self) -> &'static str {
        match self {
            DetailTab::Logs => "Logs",
            DetailTab::Inspect => "Inspect",
        }
    }
}

/// A `container.logs` follow job.
struct Follow {
    /// The container id passed as `container` (events carry it).
    container: String,
    /// Unknown until `spawn_job` answers.
    job: Option<JobId>,
    /// Tells this follow's `spawn_job` answer from an older one's.
    generation: u64,
}

pub enum ContainersPanelEvent {
    Notify(NoticeKind, String),
}

impl EventEmitter<ContainersPanelEvent> for ContainersPanel {}

pub struct ContainersPanel {
    api: Api,
    visible: bool,
    /// The engine chosen in the select; `None`: the default.
    engine: Option<String>,
    /// The engine that answered the last list.
    shown_engine: Option<String>,
    engine_names: Vec<String>,
    engine_select: Entity<SelectState<Vec<SharedString>>>,
    show_all: bool,
    containers: Vec<ContainerRow>,
    loaded: bool,
    error: Option<String>,
    selected: Option<String>,
    tab: DetailTab,
    logs: LogBuffer,
    follow: Option<Follow>,
    follow_generation: u64,
    inspect: Entity<EditorState>,
    /// The container the inspect editor shows.
    inspected: Option<String>,
    /// An action on the selected container is running.
    busy: bool,
    log_scroll: UniformListScrollHandle,
    poll: Option<Task<()>>,
    refreshing: bool,
    tasks: Vec<Task<()>>,
}

impl ContainersPanel {
    pub fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let engine_select = ui::string_select(Vec::new(), None, window, cx);
        Self::watch_engine_select(&engine_select, window, cx);
        Self {
            api,
            visible: false,
            engine: None,
            shown_engine: None,
            engine_names: Vec::new(),
            engine_select,
            show_all: true,
            containers: Vec::new(),
            loaded: false,
            error: None,
            selected: None,
            tab: DetailTab::Logs,
            logs: LogBuffer::default(),
            follow: None,
            follow_generation: 0,
            inspect: ui::json_editor("", window, cx),
            inspected: None,
            busy: false,
            log_scroll: UniformListScrollHandle::new(),
            poll: None,
            refreshing: false,
            tasks: Vec::new(),
        }
    }

    fn watch_engine_select(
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
                let name = label.trim_end_matches(" (down)").to_owned();
                if this.engine.as_deref() != Some(name.as_str()) {
                    this.engine = Some(name);
                    this.select(None, window, cx);
                    this.refresh(window, cx);
                }
            },
        )
        .detach();
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn notify_error(&self, what: &str, error: &ActionError, cx: &mut Context<Self>) {
        cx.emit(ContainersPanelEvent::Notify(
            NoticeKind::Error,
            format!("{what}: {}", present::error_summary(error)),
        ));
    }

    // ---- Visibility and polling -------------------------------------------

    #[cfg(test)]
    pub fn containers(&self) -> &[ContainerRow] {
        &self.containers
    }

    #[cfg(test)]
    pub fn logs(&self) -> &LogBuffer {
        &self.logs
    }

    #[cfg(test)]
    pub fn following(&self) -> bool {
        self.follow.is_some()
    }

    #[cfg(test)]
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// Shows or hides the panel. Showing loads engines and containers and
    /// starts polling; hiding stops polling and any log follow.
    pub fn set_visible(&mut self, visible: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            if self.engine_names.is_empty() {
                self.load_engines(window, cx);
            }
            self.refresh(window, cx);
            if let Some(id) = self.selected.clone() {
                self.load_logs(&id, window, cx);
            }
            let poll = cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(POLL_INTERVAL).await;
                    let alive = this.update_in(cx, |this, window, cx| this.refresh(window, cx));
                    if alive.is_err() {
                        break;
                    }
                }
            });
            self.poll = Some(poll);
        } else {
            self.poll = None;
            self.stop_follow(cx);
        }
        cx.notify();
    }

    fn load_engines(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let call = self
            .api
            .call::<EnginesOutput>("container.engines", json!({}));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => {
                    let labels: Vec<SharedString> = out
                        .engines
                        .iter()
                        .map(|e| {
                            if e.reachable {
                                e.name.clone().into()
                            } else {
                                format!("{} (down)", e.name).into()
                            }
                        })
                        .collect();
                    let chosen = this.engine.clone().or_else(|| {
                        out.engines
                            .iter()
                            .find(|e| e.is_default)
                            .map(|e| e.name.clone())
                    });
                    let selected = chosen
                        .as_ref()
                        .and_then(|c| out.engines.iter().position(|e| &e.name == c));
                    this.engine_names = out.engines.into_iter().map(|e| e.name).collect();
                    this.engine_select = ui::string_select(labels, selected, window, cx);
                    Self::watch_engine_select(&this.engine_select, window, cx);
                    cx.notify();
                }
                Err(e) => this.notify_error("Cannot list container engines", &e, cx),
            })
            .ok();
        });
        self.push_task(task);
    }

    fn input(&self, mut input: Value) -> Value {
        if let Some(engine) = &self.engine {
            input["engine"] = json!(engine);
        }
        input
    }

    /// Re-reads the container list (coalesced: one call at a time).
    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.refreshing || !self.visible {
            return;
        }
        self.refreshing = true;
        let call = self.api.call::<ListOutput>(
            "container.list",
            self.input(json!({ "all": self.show_all })),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| {
                this.refreshing = false;
                this.loaded = true;
                match result {
                    Ok(out) => {
                        this.error = None;
                        this.shown_engine = Some(out.engine);
                        this.containers = out.containers;
                        let gone = this
                            .selected
                            .as_ref()
                            .is_some_and(|id| !this.containers.iter().any(|c| &c.id == id));
                        if gone {
                            this.select(None, window, cx);
                        }
                    }
                    Err(e) => {
                        this.containers.clear();
                        this.error = Some(present::error_summary(&e));
                    }
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    // ---- Selection and logs ------------------------------------------------

    fn row(&self, id: &str) -> Option<&ContainerRow> {
        self.containers.iter().find(|c| c.id == id)
    }

    /// Selects a container (`None` clears): stops the current follow, then
    /// shows the new one's logs.
    pub fn select(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        self.stop_follow(cx);
        self.selected = id.clone();
        self.logs.clear();
        self.inspected = None;
        if let Some(id) = id {
            self.load_logs(&id, window, cx);
            if self.tab == DetailTab::Inspect {
                self.load_inspect(window, cx);
            }
        }
        cx.notify();
    }

    /// Follows a running container's logs (as a job), or reads a stopped
    /// one's.
    fn load_logs(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.logs.clear();
        let running = self.row(id).is_some_and(ContainerRow::running);
        if !running {
            let call = self.api.invoke(
                "container.logs",
                self.input(json!({ "container": id, "tail": INITIAL_TAIL })),
            );
            let id = id.to_owned();
            let task = cx.spawn_in(window, async move |this, cx| {
                let result = call.await;
                this.update(cx, |this, cx| {
                    if this.selected.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    match result {
                        Ok(out) => {
                            let lines: Vec<ContainerLogLine> =
                                serde_json::from_value(out["lines"].clone()).unwrap_or_default();
                            this.logs.push(lines);
                            this.scroll_to_end();
                        }
                        Err(e) => this.notify_error("Cannot read the logs", &e, cx),
                    }
                    cx.notify();
                })
                .ok();
            });
            self.push_task(task);
            return;
        }
        self.start_follow(id, window, cx);
    }

    fn start_follow(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_follow(cx);
        self.follow_generation += 1;
        let generation = self.follow_generation;
        self.follow = Some(Follow {
            container: id.to_owned(),
            job: None,
            generation,
        });
        let spawn = self.api.spawn_job(
            "container.logs",
            self.input(json!({ "container": id, "tail": INITIAL_TAIL, "follow": true })),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = spawn.await;
            this.update(cx, |this, cx| {
                let ours = this.follow.as_mut().filter(|f| f.generation == generation);
                match (result, ours) {
                    (Ok(job), Some(follow)) => follow.job = Some(job),
                    // Stopped (or moved on) before the job id arrived.
                    (Ok(job), None) => this.spawn_cancel(job, cx),
                    (Err(e), ours) => {
                        if ours.is_some() {
                            this.follow = None;
                        }
                        this.notify_error("Cannot follow the logs", &e, cx);
                        cx.notify();
                    }
                }
            })
            .ok();
        });
        self.push_task(task);
        cx.notify();
    }

    /// Cancels the follow. A job whose id isn't known yet is cancelled when
    /// `spawn_job` answers (its generation no longer matches).
    fn stop_follow(&mut self, cx: &mut Context<Self>) {
        let Some(follow) = self.follow.take() else {
            return;
        };
        if let Some(job) = follow.job {
            self.spawn_cancel(job, cx);
        }
        cx.notify();
    }

    fn spawn_cancel(&mut self, job: JobId, cx: &mut Context<Self>) {
        let cancel = self.api.cancel_job(job);
        let task = cx.spawn(async move |_, _| {
            let _ = cancel.await;
        });
        self.push_task(task);
    }

    fn toggle_follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.follow.is_some() {
            self.stop_follow(cx);
        } else if let Some(id) = self.selected.clone() {
            self.start_follow(&id, window, cx);
        }
    }

    fn scroll_to_end(&self) {
        if !self.logs.is_empty() {
            self.log_scroll
                .scroll_to_item(self.logs.len() - 1, ScrollStrategy::Bottom);
        }
    }

    fn load_inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if self.inspected.as_deref() == Some(id.as_str()) {
            return;
        }
        self.inspected = Some(id.clone());
        let call = self
            .api
            .invoke("container.inspect", self.input(json!({ "container": id })));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| {
                if this.inspected.as_deref() != Some(id.as_str()) {
                    return;
                }
                let text = match result {
                    Ok(out) => serde_json::to_string_pretty(&out["container"]).unwrap_or_default(),
                    Err(e) => format!("// {}", present::error_summary(&e)),
                };
                this.inspect
                    .update(cx, |s, cx| s.set_value(text, window, cx));
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Runs `container.start|stop|restart` on the selected container.
    pub(crate) fn act(
        &mut self,
        action: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.busy = true;
        let call = self
            .api
            .invoke(action, self.input(json!({ "container": id })));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(out) => {
                        let state = out["state"].as_str().unwrap_or_default().to_owned();
                        if let Some(row) = this.containers.iter_mut().find(|c| c.id == id) {
                            row.state.clone_from(&state);
                        }
                        // A started container's logs are followed again.
                        if state == "running"
                            && this.selected.as_deref() == Some(id.as_str())
                            && this.follow.is_none()
                        {
                            this.start_follow(&id, window, cx);
                        }
                        this.inspected = None;
                        if this.tab == DetailTab::Inspect {
                            this.load_inspect(window, cx);
                        }
                    }
                    Err(e) => this.notify_error(action, &e, cx),
                }
                this.refresh(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
        cx.notify();
    }

    /// Backend events: log lines, container changes, the end of a follow.
    pub fn on_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            Event::ContainerLog {
                job_id,
                container,
                lines,
                ..
            } => {
                let Some(follow) = &self.follow else { return };
                let ours = match (&follow.job, job_id) {
                    (Some(mine), Some(theirs)) => mine == theirs,
                    // Lines can arrive before spawn_job answers.
                    (None, _) => &follow.container == container,
                    (Some(_), None) => false,
                };
                if ours {
                    self.logs.push(lines.iter().cloned());
                    self.scroll_to_end();
                    cx.notify();
                }
            }
            Event::ContainerChanged { .. } => self.refresh(window, cx),
            // The container stopped (or the follow was cancelled).
            Event::JobFinished { job_id, .. }
                if self
                    .follow
                    .as_ref()
                    .is_some_and(|f| f.job.as_ref() == Some(job_id)) =>
            {
                self.follow = None;
                cx.notify();
            }
            _ => {}
        }
    }

    // ---- Rendering ---------------------------------------------------------

    fn state_color(state: &str, cx: &App) -> gpui::Hsla {
        let theme = cx.theme();
        match state {
            "running" => theme.success,
            "paused" | "restarting" | "created" => theme.warning,
            "dead" => theme.danger,
            _ => theme.muted_foreground,
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        ui::h_flex()
            .h(px(40.))
            .px_3()
            .gap_2()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(div().font_semibold().child("Containers"))
            .child(
                div()
                    .w(px(180.))
                    .child(Select::new(&self.engine_select).small()),
            )
            .when(self.engine_names.is_empty(), |row| {
                row.children(self.shown_engine.clone().map(|engine| {
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(engine)
                }))
            })
            .child(
                Checkbox::new("containers-all")
                    .label("Stopped too")
                    .checked(self.show_all)
                    .on_click(cx.listener(|this, checked: &bool, window, cx| {
                        this.show_all = *checked;
                        this.refresh(window, cx);
                    })),
            )
            .child(div().flex_1())
            .when_some(self.error.clone(), |row, error| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme.danger)
                        .truncate()
                        .child(error),
                )
            })
            .child(
                Button::new("containers-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .tooltip("Refresh")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.load_engines(window, cx);
                        this.refresh(window, cx);
                    })),
            )
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        if self.containers.is_empty() {
            let text = if !self.loaded {
                "Loading…"
            } else if self.error.is_some() {
                "No engine answered. Start Docker Desktop, OrbStack, colima or Podman."
            } else {
                "No containers."
            };
            return div()
                .size_full()
                .p_4()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(text)
                .into_any_element();
        }
        ui::v_flex()
            .id("containers-list")
            .size_full()
            .overflow_y_scroll()
            .children(self.containers.iter().map(|c| {
                let selected = self.selected.as_deref() == Some(c.id.as_str());
                let id = c.id.clone();
                let ports = c.ports_label();
                ui::h_flex()
                    .id(SharedString::from(format!("container-{}", c.id)))
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(theme.border)
                    .when(selected, |row| row.bg(theme.accent))
                    .hover(|row| row.bg(theme.secondary_hover))
                    .child(
                        div()
                            .size(px(8.))
                            .flex_none()
                            .rounded_full()
                            .bg(Self::state_color(&c.state, cx)),
                    )
                    .child(
                        ui::v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                ui::h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_semibold()
                                            .truncate()
                                            .child(c.name.clone()),
                                    )
                                    .when_some(c.compose_project.clone(), |row, project| {
                                        row.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(project),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .truncate()
                                    .child(format!("{} · {}", c.image, c.status)),
                            )
                            .when(!ports.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(ports),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Some(id.clone()), window, cx);
                    }))
            }))
            .into_any_element()
    }

    fn render_logs(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let following = self.follow.is_some();
        let toolbar = ui::h_flex()
            .h(px(32.))
            .px_2()
            .gap_2()
            .flex_none()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(
                Button::new("logs-follow")
                    .ghost()
                    .xsmall()
                    .icon(if following {
                        IconName::Pause
                    } else {
                        IconName::Play
                    })
                    .label(if following { "Following" } else { "Follow" })
                    .selected(following)
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_follow(window, cx))),
            )
            .child(
                Button::new("logs-clear")
                    .ghost()
                    .xsmall()
                    .label("Clear")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.logs.clear();
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(format!(
                "{} lines{}",
                self.logs.len(),
                if self.logs.dropped > 0 {
                    format!(" ({} older dropped)", self.logs.dropped)
                } else {
                    String::new()
                }
            ));
        let lines = self.logs.clone();
        let stderr = theme.danger;
        let font = theme.mono_font_family.clone();
        let list = uniform_list("container-logs", lines.len(), move |range, _, _| {
            range
                .filter_map(|ix| lines.get(ix).cloned())
                .map(|line| {
                    let text = match &line.ts {
                        Some(ts) => format!("{ts} {}", line.text),
                        None => line.text.clone(),
                    };
                    div()
                        .px_2()
                        .text_xs()
                        .whitespace_nowrap()
                        .when(line.stream == "stderr", |d| d.text_color(stderr))
                        .child(text)
                })
                .collect()
        })
        .font_family(font)
        .track_scroll(&self.log_scroll)
        .size_full();
        ui::v_flex()
            .size_full()
            .child(toolbar)
            .child(div().flex_1().min_h_0().child(list))
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(row) = self.selected.as_deref().and_then(|id| self.row(id)) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Select a container to see its logs.")
                .into_any_element();
        };
        let running = row.running();
        let busy = self.busy;
        let header = ui::h_flex()
            .h(px(40.))
            .px_3()
            .gap_2()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .size(px(8.))
                    .rounded_full()
                    .bg(Self::state_color(&row.state, cx)),
            )
            .child(div().font_semibold().truncate().child(row.name.clone()))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(row.state.clone()),
            )
            .child(div().flex_1())
            .child(
                Button::new("container-start")
                    .small()
                    .icon(IconName::Play)
                    .label("Start")
                    .disabled(busy || running)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.act("container.start", window, cx);
                    })),
            )
            .child(
                Button::new("container-stop")
                    .small()
                    .icon(IconName::Square)
                    .label("Stop")
                    .disabled(busy || !running)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.act("container.stop", window, cx);
                    })),
            )
            .child(
                Button::new("container-restart")
                    .small()
                    .icon(IconName::RotateCw)
                    .label("Restart")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.act("container.restart", window, cx);
                    })),
            );
        let selected = DetailTab::ALL
            .iter()
            .position(|t| *t == self.tab)
            .unwrap_or(0);
        let body = match self.tab {
            DetailTab::Logs => self.render_logs(cx),
            DetailTab::Inspect => div()
                .size_full()
                .child(Editor::new(&self.inspect).h(gpui::relative(1.)))
                .into_any_element(),
        };
        ui::v_flex()
            .size_full()
            .child(header)
            .child(
                TabBar::new("container-tabs")
                    .underline()
                    .small()
                    .px_2()
                    .selected_index(selected)
                    .on_click(cx.listener(|this, ix: &usize, window, cx| {
                        if let Some(tab) = DetailTab::ALL.get(*ix) {
                            this.tab = *tab;
                            if this.tab == DetailTab::Inspect {
                                this.load_inspect(window, cx);
                            }
                            cx.notify();
                        }
                    }))
                    .children(DetailTab::ALL.map(|t| Tab::new().label(t.label()))),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

impl Render for ContainersPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx).into_any_element();
        let list = self.render_list(cx);
        let detail = self.render_detail(cx);
        ui::v_flex().size_full().child(header).child(
            div().flex_1().min_h_0().child(
                ui::h_resizable("containers-split")
                    .child(
                        ui::resizable_panel()
                            .size(px(380.))
                            .size_range(px(240.)..px(800.))
                            .child(list),
                    )
                    .child(ui::resizable_panel().child(detail)),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> ContainerLogLine {
        ContainerLogLine {
            stream: "stdout".into(),
            text: text.into(),
            ts: None,
        }
    }

    #[test]
    fn log_buffer_is_bounded() {
        let mut buffer = LogBuffer::default();
        buffer.push((0..MAX_LOG_LINES + 3).map(|i| line(&i.to_string())));
        assert_eq!(buffer.len(), MAX_LOG_LINES);
        assert_eq!(buffer.dropped, 3);
        assert_eq!(buffer.get(0).unwrap().text, "3");
        buffer.clear();
        assert!(buffer.is_empty());
        assert_eq!(buffer.dropped, 0);
    }

    #[test]
    fn rows_decode_and_label_ports() {
        let row: ContainerRow = serde_json::from_value(json!({
            "id": "abc", "name": "web", "names": ["web"], "image": "nginx", "command": "",
            "created": 0, "state": "running", "status": "Up", "labels": {},
            "ports": [{"private": 80, "public": 8080, "protocol": "tcp"}, {"private": 53, "protocol": "udp"}]
        }))
        .unwrap();
        assert!(row.running());
        assert_eq!(row.ports_label(), "8080→80/tcp, 53/udp");
    }
}
