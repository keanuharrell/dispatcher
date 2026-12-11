//! The prompt playground (ARCHITECTURE.md §8c): pick a prompt file, edit its
//! system prompt, last user message and vars, run it on one model or compare
//! several side by side, and see streamed output, tokens, latency, time to
//! first token, the stop reason and every tool call.
//!
//! Edits are saved with `prompt.update` (with `expected_revision`) before a
//! run, so runs are always of the file on disk and keep its id in the
//! history. Runs are inline `prompt.run` / `prompt.compare` invocations with
//! a cancel token (Stop); their `PromptRun*` events stream into
//! [`Runs`](crate::playground_model::Runs).

use dispatcher_ai::model::{Prompt, PromptMessage, Role};
use dispatcher_ai::{CompareOutput, RunRecord};
use dispatcher_core::action::{CancellationToken, ErrorCode};
use dispatcher_core::events::Event;
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, Window, div, prelude::FluentBuilder as _, px, relative,
};
use serde_json::{Value, json};

use crate::api::{Api, decode};
use crate::playground_model::{RunView, Runs, parse_models, parse_vars};
use crate::present;
use crate::ui::{
    self, ActiveTheme as _, Button, ButtonVariants as _, Editor, EditorState, IconName, Input,
    InputState, NoticeKind, Select, SelectEvent, SelectState, Sizable as _, StyledExt as _,
};

/// What the playground asks of the app.
#[derive(Clone, Debug, PartialEq)]
pub enum PlaygroundEvent {
    Notify(NoticeKind, String),
}

/// The prompt being edited.
struct Loaded {
    id: String,
    prompt: Prompt,
    revision: Value,
}

pub struct Playground {
    focus_handle: FocusHandle,
    api: Api,
    /// The open workspace id.
    workspace: Option<String>,
    prompt_ids: Vec<String>,
    prompt_select: Entity<SelectState<Vec<SharedString>>>,
    loaded: Option<Loaded>,
    system: Entity<EditorState>,
    user: Entity<EditorState>,
    vars: Entity<EditorState>,
    models: Entity<InputState>,
    runs: Runs,
    cancel: Option<CancellationToken>,
    tasks: Vec<Task<()>>,
}

impl EventEmitter<PlaygroundEvent> for Playground {}

impl Playground {
    pub fn new(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let prompt_select = ui::string_select(Vec::new(), None, window, cx);
        Self::watch_select(&prompt_select, window, cx);
        Self {
            focus_handle: cx.focus_handle(),
            api,
            workspace: None,
            prompt_ids: Vec::new(),
            prompt_select,
            loaded: None,
            system: ui::plain_editor(window, cx),
            user: ui::plain_editor(window, cx),
            vars: ui::plain_editor(window, cx),
            models: ui::text_input(
                "Model, or several to compare (comma-separated); empty: the prompt's",
                "",
                window,
                cx,
            ),
            runs: Runs::default(),
            cancel: None,
            tasks: Vec::new(),
        }
    }

    fn watch_select(
        select: &Entity<SelectState<Vec<SharedString>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.subscribe_in(
            select,
            window,
            |this, _, event: &SelectEvent<Vec<SharedString>>, window, cx| {
                if let SelectEvent::Confirm(Some(id)) = event {
                    this.load(id.to_string(), window, cx);
                }
            },
        )
        .detach();
    }

    /// The open workspace changed: list its prompts.
    pub fn set_workspace(
        &mut self,
        workspace: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace == workspace {
            return;
        }
        self.workspace = workspace;
        self.loaded = None;
        self.refresh(window, cx);
    }

    #[cfg(test)]
    pub fn runs(&self) -> &Runs {
        &self.runs
    }

    #[cfg(test)]
    pub fn prompt_ids(&self) -> &[String] {
        &self.prompt_ids
    }

    #[cfg(test)]
    pub fn loaded_id(&self) -> Option<&str> {
        self.loaded.as_ref().map(|l| l.id.as_str())
    }

    /// Sets the editors and the models input, as typing would.
    #[cfg(test)]
    pub fn set_texts(
        &mut self,
        system: Option<&str>,
        vars: Option<&str>,
        models: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(text) = system {
            let text = text.to_owned();
            self.system
                .update(cx, |s, cx| s.set_value(text, window, cx));
        }
        if let Some(text) = vars {
            let text = text.to_owned();
            self.vars.update(cx, |s, cx| s.set_value(text, window, cx));
        }
        if let Some(text) = models {
            let text = text.to_owned();
            self.models
                .update(cx, |s, cx| s.set_value(text, window, cx));
        }
    }

    /// Every backend event; the playground keeps the `PromptRun*` ones of
    /// its runs, and re-lists prompts when a prompt file changes.
    pub fn on_event(&mut self, event: &Event, window: &mut Window, cx: &mut Context<Self>) {
        if self.runs.apply(event) {
            cx.notify();
        }
        if let Event::WorkspaceChanged { workspace_id, path } = event
            && Some(workspace_id) == self.workspace.as_ref()
            && path.starts_with("prompts/")
        {
            self.refresh(window, cx);
        }
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.clone() else {
            self.prompt_ids.clear();
            cx.notify();
            return;
        };
        let list = self
            .api
            .invoke("prompt.list", json!({ "workspace": workspace }));
        let task = cx.spawn_in(window, async move |this, cx| {
            let Ok(out) = list.await else { return };
            this.update_in(cx, |this, window, cx| {
                this.prompt_ids = out["prompts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| p["id"].as_str().map(str::to_owned))
                    .collect();
                let labels: Vec<SharedString> =
                    this.prompt_ids.iter().cloned().map(Into::into).collect();
                let selected = this
                    .loaded
                    .as_ref()
                    .and_then(|l| this.prompt_ids.iter().position(|id| *id == l.id));
                this.prompt_select = ui::string_select(labels, selected, window, cx);
                Self::watch_select(&this.prompt_select, window, cx);
                if this.loaded.is_none()
                    && let Some(first) = this.prompt_ids.first().cloned()
                {
                    this.load(first, window, cx);
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Loads a prompt into the editors.
    pub fn load(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let get = self.api.invoke(
            "prompt.get",
            json!({ "workspace": self.workspace, "id": id }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = get.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => match decode::<Prompt>(out["prompt"].clone()) {
                    Ok(prompt) => this.show(id, prompt, out["revision"].clone(), window, cx),
                    Err(e) => this.notify(NoticeKind::Error, e.message, cx),
                },
                Err(e) => this.notify(
                    NoticeKind::Error,
                    format!("Cannot load the prompt: {}", present::error_summary(&e)),
                    cx,
                ),
            })
            .ok();
        });
        self.push_task(task);
    }

    fn show(
        &mut self,
        id: String,
        prompt: Prompt,
        revision: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let user = prompt
            .messages
            .last()
            .filter(|m| m.role == Role::User)
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let vars: String = prompt
            .vars
            .iter()
            .map(|(k, v)| format!("{k}={v}\n"))
            .collect();
        let system = prompt.system.clone();
        self.system
            .update(cx, |s, cx| s.set_value(system, window, cx));
        self.user.update(cx, |s, cx| s.set_value(user, window, cx));
        self.vars.update(cx, |s, cx| s.set_value(vars, window, cx));
        if let Some(ix) = self.prompt_ids.iter().position(|p| *p == id) {
            self.prompt_select.update(cx, |s, cx| {
                s.set_selected_index(Some(ui::IndexPath::default().row(ix)), window, cx);
            });
        }
        self.loaded = Some(Loaded {
            id,
            prompt,
            revision,
        });
        cx.notify();
    }

    /// The edited prompt, if it differs from what was loaded.
    fn edited(&self, cx: &App) -> Option<Prompt> {
        let loaded = self.loaded.as_ref()?;
        let mut prompt = loaded.prompt.clone();
        prompt.system = self.system.read(cx).value().to_string();
        let user = self.user.read(cx).value().to_string();
        match prompt.messages.last_mut() {
            Some(last) if last.role == Role::User => last.content = user,
            _ => prompt.messages.push(PromptMessage {
                role: Role::User,
                content: user,
            }),
        }
        (prompt != loaded.prompt).then_some(prompt)
    }

    /// Run (`compare` false) or compare. Saves edits first.
    pub fn run(&mut self, compare: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.runs.running() {
            return;
        }
        let Some(loaded) = self.loaded.as_ref() else {
            self.notify(NoticeKind::Info, "Pick a prompt first", cx);
            return;
        };
        let vars = match parse_vars(&self.vars.read(cx).value()) {
            Ok(vars) => vars,
            Err(e) => {
                self.notify(NoticeKind::Warning, format!("Vars: {e}"), cx);
                return;
            }
        };
        let vars: serde_json::Map<String, Value> = vars
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        let models = parse_models(&self.models.read(cx).value());
        let id = loaded.id.clone();
        let workspace = self.workspace.clone();
        let save = self.edited(cx).map(|prompt| {
            self.api.invoke(
                "prompt.update",
                json!({
                    "workspace": workspace,
                    "id": id,
                    "patch": { "system": prompt.system, "messages": prompt.messages },
                    "expected_revision": loaded.revision,
                }),
            )
        });
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        let (action, input) = if compare {
            if models.len() < 2 {
                self.notify(
                    NoticeKind::Info,
                    "Enter two or more models, comma-separated, to compare",
                    cx,
                );
                self.cancel = None;
                return;
            }
            let group = format!("app-{}", uuid::Uuid::new_v4().simple());
            self.runs = Runs::group(&group, &models);
            (
                "prompt.compare",
                json!({ "workspace": workspace, "id": id, "vars": vars, "models": models, "group_id": group }),
            )
        } else {
            let run_id = format!("app-{}", uuid::Uuid::new_v4().simple());
            let model = models.first().cloned();
            self.runs = Runs::single(
                &run_id,
                model
                    .as_deref()
                    .or(loaded.prompt.model.as_deref())
                    .unwrap_or("default model"),
            );
            let mut input =
                json!({ "workspace": workspace, "id": id, "vars": vars, "run_id": run_id });
            if let Some(model) = model {
                input["model"] = json!(model);
            }
            ("prompt.run", input)
        };
        let api = self.api.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            if let Some(save) = save {
                match save.await {
                    Ok(out) => {
                        this.update(cx, |this, _| {
                            if let (Some(loaded), Ok(prompt)) = (
                                this.loaded.as_mut(),
                                decode::<Prompt>(out["prompt"].clone()),
                            ) {
                                loaded.prompt = prompt;
                                loaded.revision = out["revision"].clone();
                            }
                        })
                        .ok();
                    }
                    Err(e) => {
                        this.update(cx, |this, cx| {
                            let message = if e.code == ErrorCode::Conflict {
                                "The prompt changed on disk; reload it before running".to_owned()
                            } else {
                                format!("Cannot save the prompt: {}", present::error_summary(&e))
                            };
                            this.runs.fail(&message);
                            this.cancel = None;
                            this.notify(NoticeKind::Warning, message, cx);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            }
            let result = api.invoke_cancellable(action, input, cancel).await;
            this.update(cx, |this, cx| {
                this.cancel = None;
                match result {
                    Ok(out) if compare => {
                        if let Ok(out) = decode::<CompareOutput>(out) {
                            for record in out.runs {
                                this.runs.finish(record);
                            }
                        }
                    }
                    Ok(out) => {
                        if let Ok(record) = decode::<RunRecord>(out) {
                            this.runs.finish(record);
                        }
                    }
                    Err(e) => this.runs.fail(&present::error_summary(&e)),
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
        cx.notify();
    }

    pub fn stop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }

    fn notify(&mut self, kind: NoticeKind, message: impl Into<String>, cx: &mut Context<Self>) {
        cx.emit(PlaygroundEvent::Notify(kind, message.into()));
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    // ---- Rendering ---------------------------------------------------------

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let running = self.runs.running();
        ui::h_flex()
            .h(px(40.))
            .px_2()
            .gap_2()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .child(ui::Icon::new(IconName::SquareTerminal).small())
            .child(div().text_sm().font_semibold().child("Playground"))
            .child(
                div().w(px(220.)).child(
                    Select::new(&self.prompt_select)
                        .small()
                        .placeholder("Prompt"),
                ),
            )
            .child(
                Button::new("playground-reload")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Redo)
                    .tooltip("Reload prompts")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.loaded = None;
                        this.refresh(window, cx);
                    })),
            )
            .child(div().flex_1().child(Input::new(&self.models).small()))
            .child(if running {
                Button::new("playground-stop")
                    .small()
                    .danger()
                    .icon(IconName::CircleX)
                    .label("Stop")
                    .on_click(cx.listener(|this, _, _, _| this.stop()))
                    .into_any_element()
            } else {
                ui::h_flex()
                    .gap_1()
                    .child(
                        Button::new("playground-run")
                            .small()
                            .primary()
                            .label("Run")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run(false, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("playground-compare")
                            .small()
                            .label("Compare")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run(true, window, cx)),
                            ),
                    )
                    .into_any_element()
            })
    }

    fn render_editors(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let label = |text: &'static str| {
            div()
                .text_xs()
                .font_semibold()
                .text_color(theme.muted_foreground)
                .child(text)
        };
        let earlier: Vec<(Role, String)> = self
            .loaded
            .as_ref()
            .map(|l| {
                let n = l.prompt.messages.len();
                l.prompt.messages[..n.saturating_sub(1)]
                    .iter()
                    .map(|m| (m.role, m.content.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let tools = self
            .loaded
            .as_ref()
            .map(|l| l.prompt.tools.len())
            .unwrap_or(0);
        ui::v_flex()
            .w(relative(0.4))
            .min_w(px(280.))
            .h_full()
            .p_2()
            .gap_2()
            .border_r_1()
            .border_color(theme.border)
            .child(label("System"))
            .child(
                div()
                    .h(px(140.))
                    .child(Editor::new(&self.system).h(relative(1.))),
            )
            .when(!earlier.is_empty(), |el| {
                el.child(label("Earlier messages"))
                    .children(earlier.into_iter().map(|(role, text)| {
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{}: {text}",
                                match role {
                                    Role::User => "user",
                                    Role::Assistant => "assistant",
                                }
                            ))
                    }))
            })
            .child(label("User message"))
            .child(
                div()
                    .h(px(140.))
                    .child(Editor::new(&self.user).h(relative(1.))),
            )
            .child(label("Vars (NAME=VALUE per line)"))
            .child(
                div()
                    .h(px(90.))
                    .child(Editor::new(&self.vars).h(relative(1.))),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(match &self.loaded {
                        Some(l) => format!(
                            "prompts/{}.toml · {} tool{} · edits are saved when you run",
                            l.id,
                            tools,
                            if tools == 1 { "" } else { "s" }
                        ),
                        None if self.workspace.is_none() => "No workspace open".to_owned(),
                        None => "No prompt: add TOML files under prompts/".to_owned(),
                    }),
            )
    }

    fn render_column(&self, ix: usize, view: &RunView, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (mark, color) = match (view.done, view.ok) {
            (false, _) => ("…", theme.muted_foreground),
            (true, Some(true)) => ("✓", theme.success),
            _ => ("✗", theme.danger),
        };
        let tool_calls: Vec<(String, String, String)> = match &view.record {
            Some(record) => record
                .tool_calls
                .iter()
                .map(|c| {
                    let output = match c.source {
                        dispatcher_ai::record::ToolSourceKind::None => "not answered".to_owned(),
                        _ => serde_json::to_string(&c.output).unwrap_or_default(),
                    };
                    (
                        c.name.clone(),
                        serde_json::to_string(&c.input).unwrap_or_default(),
                        output,
                    )
                })
                .collect(),
            None => view
                .live_tool_calls
                .iter()
                .map(|(name, input)| {
                    (
                        name.clone(),
                        serde_json::to_string(input).unwrap_or_default(),
                        "…".to_owned(),
                    )
                })
                .collect(),
        };
        let mono = theme.mono_font_family.clone();
        ui::v_flex()
            .flex_1()
            .min_w(px(220.))
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                ui::h_flex()
                    .px_2()
                    .h(px(30.))
                    .gap_2()
                    .flex_none()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_color(color).font_semibold().child(mark))
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .truncate()
                            .child(view.requested.clone()),
                    )
                    .when_some(view.stop_reason.clone(), |el, reason| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(reason),
                        )
                    }),
            )
            .child(
                div()
                    .id(SharedString::from(format!("playground-col-{ix}")))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .text_sm()
                    .when_some(view.error.clone(), |el, error| {
                        el.child(div().text_color(theme.danger).child(error))
                    })
                    .child(ui::markdown(
                        SharedString::from(format!(
                            "playground-{}",
                            view.run_id.clone().unwrap_or_else(|| ix.to_string())
                        )),
                        view.text.clone(),
                    ))
                    .when(!tool_calls.is_empty(), |el| {
                        el.child(
                            div()
                                .pt_2()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child("Tool calls"),
                        )
                        .children(tool_calls.into_iter().map(|(name, input, output)| {
                            ui::v_flex()
                                .mt_1()
                                .p_1()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .text_xs()
                                .font_family(mono.clone())
                                .child(div().font_semibold().child(format!("→ {name}")))
                                .child(div().child(format!("in  {input}")))
                                .child(
                                    div()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("out {output}")),
                                )
                        }))
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .py_1()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(view.stats().unwrap_or_else(|| {
                        if view.done {
                            String::new()
                        } else {
                            "running…".to_owned()
                        }
                    })),
            )
    }
}

impl Focusable for Playground {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Playground {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx).into_any_element();
        let editors = self.render_editors(cx).into_any_element();
        let views = self.runs.views.clone();
        let results = if views.is_empty() {
            div()
                .flex_1()
                .p_4()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Run the prompt, or enter several models and Compare.")
                .into_any_element()
        } else {
            let columns: Vec<_> = views
                .iter()
                .enumerate()
                .map(|(ix, view)| self.render_column(ix, view, cx).into_any_element())
                .collect();
            ui::h_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .children(columns)
                .into_any_element()
        };
        let theme = cx.theme();
        ui::v_flex()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .child(header)
            .child(
                ui::h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(editors)
                    .child(results),
            )
    }
}
