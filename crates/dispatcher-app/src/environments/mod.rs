//! The environment editor window (ARCHITECTURE.md §7): "Edit environments…"
//! in the toolbar's environment select, or the palette.
//!
//! A left nav lists the workspace's environments (and "New environment");
//! the selected one shows its variables (inline rows, saved with ⌘S or
//! Enter through `environment.update`), its secrets (source from
//! `secret.list`; Set… writes a value from a masked field through
//! `secret.set`, Remove calls `secret.delete` after a confirmation) and a
//! read-only summary of its `[network]` table, which is edited by hand
//! ("Edit in file"). Every change is an action; secret values are never
//! drawn, kept or logged here: they go from the masked input to
//! `secret.set` and the input is cleared.

pub mod model;

use std::path::PathBuf;
use std::rc::Rc;

use dispatcher_core::{
    action::{ActionError, ErrorCode},
    actions::WorkspaceSummary,
    actions::{EnvironmentOutput, ListSecretsOutput, OpenWorkspaceOutput, SecretEntry},
    events::Event,
};
use futures::{StreamExt as _, future::Either};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, TitlebarOptions, WeakEntity,
    Window, WindowBounds, WindowHandle, WindowOptions, div, prelude::FluentBuilder as _, px, rgb,
    size,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

use self::model::{RowError, SourceBadge, SourceTone};
use crate::{
    actions::{CloseEnvironments, ENVIRONMENTS_CONTEXT, SaveEnvironment},
    api::Api,
    present,
    settings::Load,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Disableable as _, IconName, Input,
        InputEvent, InputState, NoticeKind, Root, Select, SelectState, Selectable as _,
        Sizable as _,
    },
};

/// The signal yellow of the brand (brand/README.md): the active marker only.
const SIGNAL: u32 = 0xF2B705;

/// The last entry of the toolbar's environment select: opens this window.
pub const EDIT_ENVIRONMENTS: &str = "Edit environments…";

/// The copy-from select's first entry.
const COPY_NOTHING: &str = "Nothing (empty)";

/// The toolbar select's entries: the environments, then
/// [`EDIT_ENVIRONMENTS`].
pub fn select_labels<'a>(keys: impl IntoIterator<Item = &'a str>) -> Vec<SharedString> {
    keys.into_iter()
        .map(|k| SharedString::from(k.to_owned()))
        .chain([SharedString::from(EDIT_ENVIRONMENTS)])
        .collect()
}

/// What the content area shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Edit,
    New,
}

/// The open editor window, so a second "Edit environments…" focuses it.
#[derive(Default)]
struct EnvironmentsWindow {
    handle: Option<WindowHandle<Root>>,
    editor: Option<WeakEntity<EnvEditor>>,
    opening: bool,
}

impl gpui::Global for EnvironmentsWindow {}

/// Opens the editor on `root`'s environment `env` (or the default), or
/// points the open window there and brings it to the front.
pub fn open(api: Api, root: PathBuf, env: Option<String>, cx: &mut App) {
    open_on(api, root, env, None, cx);
}

/// Debug builds only: `DISPATCHER_DEBUG_ENVIRONMENTS=<env>|new|<env>#<secret>`
/// opens the editor at launch on that environment, the new-environment
/// form, or the Set… dialog of a secret (screenshots of the real window).
pub fn open_for_debug(api: &Api, root: Option<PathBuf>, cx: &mut App) {
    if !cfg!(debug_assertions) {
        return;
    }
    let (Some(target), Some(root)) = (std::env::var("DISPATCHER_DEBUG_ENVIRONMENTS").ok(), root)
    else {
        return;
    };
    let debug = match target.split_once('#') {
        _ if target == "new" => Debug::New,
        Some((env, secret)) => Debug::Secret(env.to_owned(), secret.to_owned()),
        None => Debug::Env(target.clone()),
    };
    let env = match &debug {
        Debug::Env(env) | Debug::Secret(env, _) => Some(env.clone()),
        Debug::New => None,
    };
    open_on(api.clone(), root, env, Some(debug), cx);
}

#[derive(Clone)]
enum Debug {
    Env(String),
    New,
    Secret(String, String),
}

fn open_on(api: Api, root: PathBuf, env: Option<String>, debug: Option<Debug>, cx: &mut App) {
    if cx
        .try_global::<EnvironmentsWindow>()
        .is_some_and(|w| w.opening)
    {
        return;
    }
    let existing = cx
        .try_global::<EnvironmentsWindow>()
        .and_then(|w| Some((w.handle?, w.editor.clone()?.upgrade()?)));
    if let Some((handle, editor)) = existing {
        let root = root.clone();
        let env = env.clone();
        let shown = handle.update(cx, |_, window, cx| {
            window.activate_window();
            editor.update(cx, |e, cx| e.retarget(root, env, window, cx));
        });
        if shown.is_ok() {
            return;
        }
    }
    let bounds = Bounds::centered(None, size(px(920.), px(680.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(680.), px(420.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Environments".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    cx.set_global(EnvironmentsWindow {
        handle: None,
        editor: None,
        opening: true,
    });
    let slot: Rc<std::cell::RefCell<Option<WeakEntity<EnvEditor>>>> = Rc::default();
    let editor_slot = slot.clone();
    let opened = cx.open_window(options, move |window, cx| {
        let editor = cx.new(|cx| {
            let mut editor = EnvEditor::new(api, root, env, window, cx);
            editor.debug = debug;
            editor
        });
        *editor_slot.borrow_mut() = Some(editor.downgrade());
        let focus = editor.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        ui::root(editor, window, cx)
    });
    cx.spawn(async move |cx| {
        let handle = match opened.await {
            Ok(handle) => Some(handle),
            Err(e) => {
                eprintln!("dispatcher: cannot open the Environments window: {e}");
                None
            }
        };
        let editor = slot.borrow_mut().take();
        cx.update(|cx| {
            cx.set_global(EnvironmentsWindow {
                handle,
                editor,
                opening: false,
            })
        });
    })
    .detach();
}

/// One variable row: two inputs and their change subscriptions.
struct VarRow {
    /// Stable for element ids while rows are added and removed.
    id: usize,
    name: Entity<InputState>,
    value: Entity<InputState>,
    _subscriptions: [Subscription; 2],
}

pub struct EnvEditor {
    focus_handle: FocusHandle,
    api: Api,
    /// The workspace root, passed as `workspace` to every action.
    root: PathBuf,
    pub(crate) workspace: Load<WorkspaceSummary>,
    /// The environment shown (its key).
    pub(crate) selected: Option<String>,
    pub(crate) mode: Mode,
    pub(crate) env: Load<EnvironmentOutput>,
    pub(crate) secrets: Load<Vec<SecretEntry>>,
    rows: Vec<VarRow>,
    next_row: usize,
    /// The vars and display name as last loaded: a save sends the
    /// difference, so edits made elsewhere to other vars survive.
    saved_vars: IndexMap<String, String>,
    saved_name: Option<String>,
    display_name: Entity<InputState>,
    _display_name_changed: Subscription,
    pub(crate) dirty: bool,
    pub(crate) row_errors: Vec<RowError>,
    pub(crate) save_error: Option<String>,
    saving: bool,
    /// The file changed on disk while edits were unsaved.
    pub(crate) stale: bool,
    /// Esc or a switch was refused once for unsaved edits: the next one
    /// discards them.
    discard_armed: bool,
    new_secret: Entity<InputState>,
    new_secret_description: Entity<InputState>,
    pub(crate) secret_error: Option<String>,
    /// The masked input of the open Set… dialog, and the secret it sets.
    /// A fresh input per dialog, cleared however it closes.
    secret_prompt: Option<(String, Entity<InputState>)>,
    new_key: Entity<InputState>,
    new_name: Entity<InputState>,
    copy_from: Entity<SelectState<Vec<SharedString>>>,
    pub(crate) new_error: Option<String>,
    /// Write `DISPATCHER_DEBUG_ENVIRONMENTS`'s target once loaded.
    debug: Option<Debug>,
    /// Every notification shown, for tests.
    pub(crate) notices: Vec<String>,
    tasks: Vec<Task<()>>,
    _events: Task<()>,
}

impl EnvEditor {
    pub fn new(
        api: Api,
        root: PathBuf,
        env: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let display_name = ui::text_input("Display name (optional)", "", window, cx);
        let display_name_changed = cx.subscribe_in(&display_name, window, Self::on_field_event);
        let new_secret = ui::text_input("NAME", "", window, cx);
        let new_secret_description = ui::text_input("Description (optional)", "", window, cx);
        for input in [&new_secret, &new_secret_description] {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.declare_secret(window, cx);
                }
            })
            .detach();
        }
        let new_key = ui::text_input("staging", "", window, cx);
        let new_name = ui::text_input("Staging (optional)", "", window, cx);
        for input in [&new_key, &new_name] {
            cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_environment(window, cx);
                }
            })
            .detach();
        }
        let copy_from = ui::string_select(vec![COPY_NOTHING.into()], Some(0), window, cx);
        let events = Self::listen(api.clone(), window, cx);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            api,
            root,
            workspace: Load::Loading,
            selected: env,
            mode: Mode::Edit,
            env: Load::Loading,
            secrets: Load::Loading,
            rows: Vec::new(),
            next_row: 0,
            saved_vars: IndexMap::new(),
            saved_name: None,
            display_name,
            _display_name_changed: display_name_changed,
            dirty: false,
            row_errors: Vec::new(),
            save_error: None,
            saving: false,
            stale: false,
            discard_armed: false,
            new_secret,
            new_secret_description,
            secret_error: None,
            secret_prompt: None,
            new_key,
            new_name,
            copy_from,
            new_error: None,
            debug: None,
            notices: Vec::new(),
            tasks: Vec::new(),
            _events: events,
        };
        this.load_workspace(window, cx);
        this
    }

    /// Follows environment file changes and backend swaps.
    fn listen(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let mut changed = api.changed();
                if let Ok(mut stream) = api.subscribe().await {
                    loop {
                        match futures::future::select(stream.next(), &mut changed).await {
                            Either::Left((
                                Some(Ok(Event::WorkspaceChanged { workspace_id, path })),
                                _,
                            )) => {
                                let alive = this.update_in(cx, |this, window, cx| {
                                    this.on_workspace_changed(&workspace_id, &path, window, cx);
                                });
                                if alive.is_err() {
                                    return;
                                }
                            }
                            Either::Left((Some(_), _)) => {}
                            Either::Left((None, _)) => {
                                changed.await;
                                break;
                            }
                            Either::Right(_) => break,
                        }
                    }
                } else {
                    changed.await;
                }
                // A new backend: open the workspace there and read again.
                if this
                    .update_in(cx, |this, window, cx| this.load_workspace(window, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
    }

    fn on_workspace_changed(
        &mut self,
        workspace_id: &str,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ours = self.workspace.ready().is_some_and(|w| w.id == workspace_id);
        if !ours || !path.starts_with("environments/") {
            return;
        }
        // A new or removed environment, or a display name.
        self.reload_list(window, cx);
        let shown = self
            .selected
            .as_ref()
            .is_some_and(|env| path == format!("environments/{env}.toml"));
        if shown && self.mode == Mode::Edit {
            self.load_env(window, cx);
        }
    }

    /// Shows `env` of `root` (the window was opened again).
    pub(crate) fn retarget(
        &mut self,
        root: PathBuf,
        env: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if root != self.root {
            self.root = root;
            self.workspace = Load::Loading;
            self.selected = env;
            self.mode = Mode::Edit;
            self.reset_rows(&IndexMap::new(), None, window, cx);
            self.load_workspace(window, cx);
            return;
        }
        if let Some(env) = env {
            self.select(env, window, cx);
        }
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn notify(&mut self, kind: NoticeKind, message: String, window: &mut Window, cx: &mut App) {
        ui::notify(window, kind, message.clone(), cx);
        self.notices.push(message);
    }

    fn workspace_arg(&self) -> String {
        self.root.display().to_string()
    }

    /// The workspace id (the keychain service is `dispatcher:<id>`).
    fn workspace_id(&self) -> Option<String> {
        self.workspace.ready().map(|w| w.id.clone())
    }

    fn env_keys(&self) -> Vec<String> {
        self.workspace
            .ready()
            .map(|w| w.environments.iter().map(|e| e.key.clone()).collect())
            .unwrap_or_default()
    }

    // ---- Loading -----------------------------------------------------------

    /// `workspace.open`, then the selected (or default, or first)
    /// environment.
    fn load_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": self.root }));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = open.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(out) => {
                        this.set_workspace(out.workspace, window, cx);
                        this.load_env(window, cx);
                    }
                    Err(e) => this.workspace = Load::Failed(present::error_summary(&e)),
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// `workspace.open` again for the environment list only.
    fn reload_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": self.root }));
        let task = cx.spawn_in(window, async move |this, cx| {
            if let Ok(out) = open.await {
                this.update_in(cx, |this, window, cx| {
                    let before = this.selected.clone();
                    this.set_workspace(out.workspace, window, cx);
                    // The shown environment was removed: show another.
                    if this.selected != before && this.mode == Mode::Edit {
                        this.reset_rows(&IndexMap::new(), None, window, cx);
                        this.load_env(window, cx);
                    }
                    cx.notify();
                })
                .ok();
            }
        });
        self.push_task(task);
    }

    fn set_workspace(
        &mut self,
        summary: WorkspaceSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keys: Vec<&str> = summary
            .environments
            .iter()
            .map(|e| e.key.as_str())
            .collect();
        let keep = self
            .selected
            .as_deref()
            .filter(|s| keys.contains(s))
            .map(str::to_owned);
        self.selected = keep
            .or_else(|| {
                summary
                    .default_environment
                    .clone()
                    .filter(|d| keys.contains(&d.as_str()))
            })
            .or_else(|| keys.first().map(|k| (*k).to_owned()));
        let labels: Vec<SharedString> = std::iter::once(SharedString::from(COPY_NOTHING))
            .chain(keys.iter().map(|k| SharedString::from((*k).to_owned())))
            .collect();
        self.copy_from
            .update(cx, |s, cx| s.set_items(labels, window, cx));
        if self.copy_from.read(cx).selected_index(cx).is_none() {
            self.copy_from.update(cx, |s, cx| {
                s.set_selected_index(Some(ui::IndexPath::default()), window, cx)
            });
        }
        let empty = keys.is_empty();
        self.workspace = Load::Ready(summary);
        if empty && self.mode == Mode::Edit {
            self.show_new(window, cx);
        }
    }

    /// `environment.get` and `secret.list` for the selected environment.
    pub(crate) fn load_env(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(env) = self.selected.clone() else {
            self.env = Load::Unavailable;
            self.secrets = Load::Unavailable;
            cx.notify();
            return;
        };
        let workspace = self.workspace_arg();
        let get = self.api.call::<EnvironmentOutput>(
            "environment.get",
            json!({ "workspace": workspace, "env": env }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = get.await;
            this.update_in(cx, |this, window, cx| {
                if this.selected.as_deref() != Some(env.as_str()) {
                    return;
                }
                match result {
                    Ok(out) => this.show_env(out, window, cx),
                    Err(e) => this.env = Load::Failed(present::error_summary(&e)),
                }
                this.run_debug(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
        self.load_secrets(window, cx);
    }

    pub(crate) fn load_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(env) = self.selected.clone() else {
            return;
        };
        let list = self.api.call::<ListSecretsOutput>(
            "secret.list",
            json!({ "workspace": self.workspace_arg(), "env": env }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = list.await.map(|out| out.secrets);
            this.update(cx, |this, cx| {
                if this.selected.as_deref() == Some(env.as_str()) {
                    this.secrets = match result {
                        Ok(secrets) => Load::Ready(secrets),
                        Err(e) if e.code == ErrorCode::NotFound => Load::Unavailable,
                        Err(e) => Load::Failed(present::error_summary(&e)),
                    };
                    cx.notify();
                }
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Shows a freshly read environment. Unsaved edits are kept (the file
    /// is marked as changed on disk instead); rows are only rebuilt when
    /// the vars or name differ, so a reload after our own save keeps the
    /// focus where it is.
    fn show_env(&mut self, out: EnvironmentOutput, window: &mut Window, cx: &mut Context<Self>) {
        let vars = out.environment.vars.clone();
        let name = out.environment.name.clone();
        let same = vars == self.saved_vars && name == self.saved_name && !self.rows.is_empty();
        let reset = !self.dirty && !same;
        if self.dirty && (vars != self.saved_vars || name != self.saved_name) {
            self.stale = true;
        }
        self.env = Load::Ready(out);
        if reset || (self.rows.is_empty() && !self.dirty) {
            self.reset_rows(&vars, name, window, cx);
        }
    }

    /// Rebuilds the rows from `vars` (`base_url` first) and forgets edits.
    fn reset_rows(
        &mut self,
        vars: &IndexMap<String, String>,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rows.clear();
        for (k, v) in model::ordered_vars(vars) {
            self.push_row(&k, &v, window, cx);
        }
        self.saved_vars = vars.clone();
        self.display_name.update(cx, |s, cx| {
            s.set_value(name.clone().unwrap_or_default(), window, cx)
        });
        self.saved_name = name;
        self.dirty = false;
        self.stale = false;
        self.discard_armed = false;
        self.row_errors.clear();
        self.save_error = None;
        cx.notify();
    }

    fn push_row(&mut self, name: &str, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        let name = ui::text_input("name", name.to_owned(), window, cx);
        let value = ui::text_input("value", value.to_owned(), window, cx);
        let subscriptions = [
            cx.subscribe_in(&name, window, Self::on_field_event),
            cx.subscribe_in(&value, window, Self::on_field_event),
        ];
        self.rows.push(VarRow {
            id: self.next_row,
            name,
            value,
            _subscriptions: subscriptions,
        });
        self.next_row += 1;
    }

    fn on_field_event(
        &mut self,
        _: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => self.recompute(cx),
            InputEvent::PressEnter { .. } => self.save(window, cx),
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    fn run_debug(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.debug.take() {
            Some(Debug::New) => self.show_new(window, cx),
            Some(Debug::Secret(_, name)) => self.prompt_secret(name, window, cx),
            Some(Debug::Env(_)) | None => {}
        }
    }

    // ---- Variables -----------------------------------------------------------

    /// The rows as typed: name and value.
    pub(crate) fn draft(&self, cx: &App) -> Vec<(String, String)> {
        self.rows
            .iter()
            .map(|row| {
                (
                    row.name.read(cx).value().to_string(),
                    row.value.read(cx).value().to_string(),
                )
            })
            .collect()
    }

    fn name_patch(&self, cx: &App) -> Option<Option<String>> {
        let typed = self.display_name.read(cx).value().trim().to_owned();
        let typed = (!typed.is_empty()).then_some(typed);
        (typed != self.saved_name).then_some(typed)
    }

    /// Re-validates the rows and works out whether there is anything to
    /// save.
    fn recompute(&mut self, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        let name_changed = self.name_patch(cx).is_some();
        match model::vars_patch(&self.saved_vars, &draft) {
            Ok(patch) => {
                self.row_errors.clear();
                self.dirty = !patch.is_empty() || name_changed;
            }
            Err(errors) => {
                self.row_errors = errors;
                self.dirty = true;
            }
        }
        self.discard_armed = false;
        cx.notify();
    }

    pub(crate) fn add_var(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.push_row("", "", window, cx);
        if let Some(row) = self.rows.last() {
            row.name.update(cx, |s, cx| s.focus(window, cx));
        }
        self.recompute(cx);
    }

    pub(crate) fn remove_var(&mut self, id: usize, cx: &mut Context<Self>) {
        self.rows.retain(|r| r.id != id);
        self.recompute(cx);
    }

    /// Sets a row's name and value, as typing would (tests).
    #[cfg(test)]
    pub(crate) fn set_row(
        &mut self,
        ix: usize,
        name: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = &self.rows[ix];
        let (n, v) = (row.name.clone(), row.value.clone());
        n.update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
        v.update(cx, |s, cx| s.set_value(value.to_owned(), window, cx));
        self.recompute(cx);
    }

    /// Sends the changed vars (and display name) to `environment.update`.
    pub(crate) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::Edit || self.saving {
            return;
        }
        self.recompute(cx);
        if let Some(first) = self.row_errors.first() {
            if let Some(row) = self.rows.get(first.row) {
                row.name.update(cx, |s, cx| s.focus(window, cx));
            }
            return;
        }
        let Some(env) = self.selected.clone() else {
            return;
        };
        let draft = self.draft(cx);
        let Ok(vars) = model::vars_patch(&self.saved_vars, &draft) else {
            return;
        };
        let name = self.name_patch(cx);
        if vars.is_empty() && name.is_none() {
            return;
        }
        let mut input = json!({ "workspace": self.workspace_arg(), "env": env, "vars": vars });
        if let Some(name) = name {
            input["name"] = json!(name);
        }
        self.saving = true;
        self.save_error = None;
        cx.notify();
        let update = self
            .api
            .call::<EnvironmentOutput>("environment.update", input);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = update.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Ok(out) => {
                        // The saved file is what is shown now.
                        let vars = out.environment.vars.clone();
                        let name = out.environment.name.clone();
                        this.env = Load::Ready(out);
                        this.adopt_saved(vars, name, window, cx);
                        this.notify(NoticeKind::Success, format!("Saved {env}"), window, cx);
                    }
                    Err(e) => this.save_error = Some(present::error_summary(&e)),
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// After a save: the file is the new baseline. Rows the user is typing
    /// in stay as they are unless the file orders them differently.
    fn adopt_saved(
        &mut self,
        vars: IndexMap<String, String>,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self.draft(cx);
        let matches = model::vars_patch(&vars, &draft).is_ok_and(|p| p.is_empty());
        if matches {
            self.saved_vars = vars;
            self.saved_name = name;
            self.dirty = false;
            self.stale = false;
            self.discard_armed = false;
            self.row_errors.clear();
            // Drop blank rows.
            let blank: Vec<usize> = self
                .rows
                .iter()
                .zip(&draft)
                .filter(|(_, (n, v))| n.trim().is_empty() && v.is_empty())
                .map(|(r, _)| r.id)
                .collect();
            self.rows.retain(|r| !blank.contains(&r.id));
        } else {
            self.reset_rows(&vars, name, window, cx);
        }
    }

    /// Drops unsaved edits and shows the file as it is now.
    pub(crate) fn revert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dirty = false;
        self.saved_vars.clear();
        self.rows.clear();
        self.load_env(window, cx);
    }

    // ---- Secrets ---------------------------------------------------------------

    /// Asks for `name`'s value in a masked dialog; it goes straight to
    /// `secret.set` and is never shown.
    pub(crate) fn prompt_secret(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(env) = self.selected.clone() else {
            return;
        };
        // A fresh input per dialog (Enter or Save stores the value).
        let input = ui::masked_input("Value", window, cx);
        self.secret_prompt = Some((name.clone(), input.clone()));
        let this = cx.weak_entity();
        let save_name = name.clone();
        let on_save: ui::OnSave = Rc::new(move |value, window, cx| {
            let name = save_name.clone();
            this.update(cx, |this, cx| {
                this.secret_prompt = None;
                this.save_secret(name, value, window, cx);
            })
            .ok();
        });
        let hint = format!(
            "The value for {{{{{name}}}}} in {env}. It is stored in the OS keychain (service \
             dispatcher:{}, account {env}/{name}) and never shown again.",
            self.workspace_id().unwrap_or_default()
        );
        ui::open_secret_dialog(
            format!("Set {name}").into(),
            hint.into(),
            input,
            on_save,
            window,
            cx,
        );
    }

    /// The masked input of the open Set… dialog (tests).
    #[cfg(test)]
    pub(crate) fn secret_input(&self) -> Option<Entity<InputState>> {
        self.secret_prompt.as_ref().map(|(_, input)| input.clone())
    }

    pub(crate) fn save_secret(
        &mut self,
        name: String,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A pasted value often ends with a newline; nothing else is changed.
        let value = value.trim_end_matches(['\r', '\n']).to_owned();
        let (Some(env), Some(workspace_id)) = (self.selected.clone(), self.workspace_id()) else {
            return;
        };
        if value.is_empty() {
            return;
        }
        let set = self.api.invoke(
            "secret.set",
            json!({ "workspace_id": workspace_id, "environment": env, "name": name, "value": value }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = set.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => this.notify(
                        NoticeKind::Success,
                        format!("Stored a value for {name}"),
                        window,
                        cx,
                    ),
                    Err(e) => {
                        let message = format!("Cannot store {name}: {}", secret_error(&e));
                        this.notify(NoticeKind::Error, message, window, cx);
                    }
                }
                this.load_secrets(window, cx);
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Asks before removing `name`'s stored value.
    pub(crate) fn request_remove_secret(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let env = self.selected.clone().unwrap_or_default();
        let this = cx.weak_entity();
        let remove_name = name.clone();
        let on_confirm: ui::OnConfirm = Rc::new(move |window, cx| {
            let name = remove_name.clone();
            this.update(cx, |this, cx| this.remove_secret(name, window, cx))
                .ok();
        });
        ui::open_confirm_dialog(
            format!("Remove the value of {name}?").into(),
            format!(
                "The stored value of {name} in {env} is deleted. Requests that use \
                 {{{{{name}}}}} fail until a value is set again. The declaration stays."
            )
            .into(),
            "Remove value".into(),
            on_confirm,
            window,
            cx,
        );
    }

    pub(crate) fn remove_secret(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(env), Some(workspace_id)) = (self.selected.clone(), self.workspace_id()) else {
            return;
        };
        let delete = self.api.invoke(
            "secret.delete",
            json!({ "workspace_id": workspace_id, "environment": env, "name": name }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = delete.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => this.notify(
                        NoticeKind::Success,
                        format!("Removed the value of {name}"),
                        window,
                        cx,
                    ),
                    Err(e) => {
                        let message = format!("Cannot remove {name}: {}", secret_error(&e));
                        this.notify(NoticeKind::Error, message, window, cx);
                    }
                }
                this.load_secrets(window, cx);
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Declares the secret typed in the add row, then asks for its value.
    pub(crate) fn declare_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.new_secret.read(cx).value().trim().to_owned();
        let description = self
            .new_secret_description
            .read(cx)
            .value()
            .trim()
            .to_owned();
        if name.is_empty() {
            self.secret_error = Some("Name the secret".into());
            cx.notify();
            return;
        }
        if let Err(message) = model::check_name(&name) {
            self.secret_error = Some(message);
            cx.notify();
            return;
        }
        let declared = self
            .env
            .ready()
            .is_some_and(|e| e.environment.secrets.contains_key(&name));
        if declared {
            self.secret_error = Some(format!("`{name}` is already declared"));
            cx.notify();
            return;
        }
        let declaration = if description.is_empty() {
            json!({})
        } else {
            json!({ "description": description })
        };
        self.update_secrets(json!({ name.clone(): declaration }), Some(name), window, cx);
    }

    /// Removes `name` from the environment's `[secrets]` (its stored value,
    /// if any, stays in the keychain).
    pub(crate) fn undeclare_secret(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.update_secrets(json!({ name: null }), None, window, cx);
    }

    fn update_secrets(
        &mut self,
        secrets: Value,
        then_prompt: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(env) = self.selected.clone() else {
            return;
        };
        self.secret_error = None;
        let update = self.api.call::<EnvironmentOutput>(
            "environment.update",
            json!({ "workspace": self.workspace_arg(), "env": env, "secrets": secrets }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = update.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(out) => {
                        this.show_env(out, window, cx);
                        if let Some(name) = then_prompt {
                            for input in [&this.new_secret, &this.new_secret_description] {
                                input.update(cx, |s, cx| s.set_value("", window, cx));
                            }
                            this.prompt_secret(name, window, cx);
                        }
                    }
                    Err(e) => this.secret_error = Some(present::error_summary(&e)),
                }
                this.load_secrets(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Types into the add-secret row (tests).
    #[cfg(test)]
    pub(crate) fn set_new_secret(
        &mut self,
        name: &str,
        description: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_secret
            .update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
        self.new_secret_description
            .update(cx, |s, cx| s.set_value(description.to_owned(), window, cx));
    }

    // ---- Environments ------------------------------------------------------------

    /// Shows `env`. With unsaved edits the first switch only warns.
    pub(crate) fn select(&mut self, env: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::Edit && self.selected.as_deref() == Some(env.as_str()) {
            return;
        }
        if !self.may_discard(window, cx) {
            return;
        }
        self.mode = Mode::Edit;
        self.selected = Some(env);
        self.env = Load::Loading;
        self.secrets = Load::Loading;
        self.secret_error = None;
        self.reset_rows(&IndexMap::new(), None, window, cx);
        self.rows.clear();
        self.load_env(window, cx);
    }

    /// Whether unsaved edits may be dropped now: the first call with edits
    /// warns and arms, the next one agrees.
    fn may_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.mode != Mode::Edit || !self.dirty || self.discard_armed {
            return true;
        }
        self.discard_armed = true;
        let env = self.selected.clone().unwrap_or_default();
        self.notify(
            NoticeKind::Warning,
            format!("Unsaved changes in {env}: ⌘S saves them, do it again to discard them"),
            window,
            cx,
        );
        cx.notify();
        false
    }

    pub(crate) fn show_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.may_discard(window, cx) {
            return;
        }
        self.mode = Mode::New;
        self.new_error = None;
        // Copy from the environment that was shown.
        let ix = self
            .selected
            .as_ref()
            .and_then(|s| self.env_keys().iter().position(|k| k == s))
            .map_or(0, |i| i + 1);
        self.copy_from.update(cx, |s, cx| {
            s.set_selected_index(Some(ui::IndexPath::default().row(ix)), window, cx)
        });
        self.new_key.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub(crate) fn cancel_new(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.env_keys().is_empty() {
            return;
        }
        self.mode = Mode::Edit;
        self.new_error = None;
        self.reset_rows(&IndexMap::new(), None, window, cx);
        self.rows.clear();
        self.load_env(window, cx);
    }

    /// Fills the new-environment form (tests).
    #[cfg(test)]
    pub(crate) fn set_new_form(
        &mut self,
        key: &str,
        name: &str,
        copy_from: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.new_key
            .update(cx, |s, cx| s.set_value(key.to_owned(), window, cx));
        self.new_name
            .update(cx, |s, cx| s.set_value(name.to_owned(), window, cx));
        let ix = copy_from
            .and_then(|from| self.env_keys().iter().position(|k| k == from))
            .map_or(0, |i| i + 1);
        self.copy_from.update(cx, |s, cx| {
            s.set_selected_index(Some(ui::IndexPath::default().row(ix)), window, cx)
        });
    }

    /// `environment.update { create: true }`, copying vars and secret
    /// names (not values) from the chosen environment.
    pub(crate) fn create_environment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode != Mode::New {
            return;
        }
        let key = self.new_key.read(cx).value().trim().to_owned();
        let name = self.new_name.read(cx).value().trim().to_owned();
        if let Err(message) = model::check_env_key(&key) {
            self.new_error = Some(message);
            cx.notify();
            return;
        }
        if self.env_keys().contains(&key) {
            self.new_error = Some(format!("`{key}` already exists"));
            cx.notify();
            return;
        }
        let from = self
            .copy_from
            .read(cx)
            .selected_value()
            .map(ToString::to_string)
            .filter(|v| v != COPY_NOTHING);
        self.new_error = None;
        let api = self.api.clone();
        let workspace = self.workspace_arg();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result: Result<EnvironmentOutput, ActionError> = async {
                let source = match &from {
                    Some(from) => Some(
                        api.call::<EnvironmentOutput>(
                            "environment.get",
                            json!({ "workspace": workspace, "env": from }),
                        )
                        .await?
                        .environment,
                    ),
                    None => None,
                };
                let input = model::create_input(&workspace, &key, Some(&name), source.as_ref());
                api.call::<EnvironmentOutput>("environment.update", input)
                    .await
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(out) => {
                        for input in [&this.new_key, &this.new_name] {
                            input.update(cx, |s, cx| s.set_value("", window, cx));
                        }
                        this.mode = Mode::Edit;
                        this.selected = Some(out.env.clone());
                        this.reset_rows(&IndexMap::new(), None, window, cx);
                        this.rows.clear();
                        let message = match &from {
                            Some(from) => {
                                format!("Created {} from {from}; set its secret values", out.env)
                            }
                            None => format!("Created {}", out.env),
                        };
                        this.notify(NoticeKind::Success, message, window, cx);
                        this.show_env(out, window, cx);
                        this.reload_list(window, cx);
                        this.load_secrets(window, cx);
                    }
                    Err(e) => this.new_error = Some(present::error_summary(&e)),
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Opens the environment's file in the system editor (the `[network]`
    /// table is edited by hand).
    fn edit_in_file(&self, cx: &mut App) {
        if let Some(env) = &self.selected {
            let path = self.root.join("environments").join(format!("{env}.toml"));
            cx.open_with_system(&path);
        }
    }

    fn file_label(&self) -> String {
        self.selected
            .as_ref()
            .map(|env| format!("environments/{env}.toml"))
            .unwrap_or_default()
    }

    // ---- Keyboard ----------------------------------------------------------------

    fn on_save(&mut self, _: &SaveEnvironment, window: &mut Window, cx: &mut Context<Self>) {
        match self.mode {
            Mode::Edit => self.save(window, cx),
            Mode::New => self.create_environment(window, cx),
        }
    }

    fn on_close(&mut self, _: &CloseEnvironments, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == Mode::New && !self.env_keys().is_empty() {
            self.cancel_new(window, cx);
            return;
        }
        if self.may_discard(window, cx) {
            window.remove_window();
        }
    }
}

/// `secret.set` / `secret.delete` failures, with the common causes named.
fn secret_error(e: &ActionError) -> String {
    match e.code {
        ErrorCode::NotFound => "secret storage is unavailable in this backend".into(),
        ErrorCode::Unsupported => "this secret store can't save values".into(),
        _ => present::error_summary(e),
    }
}

// ---- Rendering ---------------------------------------------------------------

fn group(cx: &App) -> gpui::Div {
    let theme = cx.theme();
    ui::v_flex()
        .w_full()
        .border_1()
        .border_color(theme.border)
        .rounded_md()
        .overflow_hidden()
        .bg(theme.background)
}

fn line(cx: &App) -> gpui::Div {
    ui::h_flex()
        .w_full()
        .min_h(px(36.))
        .px_3()
        .py_1p5()
        .gap_2()
        .border_b_1()
        .border_color(cx.theme().border)
}

fn heading(text: &'static str, cx: &App) -> gpui::Div {
    div()
        .pt_4()
        .pb_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_uppercase())
}

fn muted(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn mono(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .truncate()
        .child(text.into())
}

fn danger(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .text_xs()
        .text_color(cx.theme().danger)
        .child(text.into())
}

fn tag(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(text.into())
}

fn source_badge(id: String, badge: &SourceBadge, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let color = match badge.tone {
        SourceTone::Stored => theme.success,
        SourceTone::Environment => theme.info,
        SourceTone::Unset => theme.warning,
    };
    let tooltip = SharedString::from(badge.tooltip.clone());
    ui::h_flex()
        .id(SharedString::from(id))
        .gap_1()
        .px_1p5()
        .rounded_sm()
        .border_1()
        .border_color(color.opacity(0.4))
        .text_xs()
        .text_color(color)
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(badge.label.clone())
        .tooltip(move |window, cx| ui::text_tooltip(tooltip.clone(), window, cx))
        .into_any_element()
}

impl EnvEditor {
    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let summary = self.workspace.ready();
        let default = summary.and_then(|w| w.default_environment.clone());
        let envs = summary.map(|w| w.environments.clone()).unwrap_or_default();
        let new_active = self.mode == Mode::New;
        ui::v_flex()
            .w(px(220.))
            .flex_none()
            .h_full()
            .py_3()
            .px_2()
            .gap_0p5()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                div()
                    .px_2()
                    .pb_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(
                        summary
                            .map(|w| w.name.to_uppercase())
                            .unwrap_or_else(|| "ENVIRONMENTS".into()),
                    ),
            )
            .children(envs.into_iter().map(|env| {
                let active = !new_active && self.selected.as_deref() == Some(env.key.as_str());
                let is_default = default.as_deref() == Some(env.key.as_str());
                let key = env.key.clone();
                ui::h_flex()
                    .id(SharedString::from(format!("env-{}", env.key)))
                    .py_1()
                    .px_2()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .when(active, |el| el.bg(theme.secondary))
                    .when(!active, |el| el.text_color(theme.muted_foreground))
                    .child(
                        div()
                            .w(px(2.))
                            .h(px(14.))
                            .flex_none()
                            .rounded_full()
                            .when(active, |el| el.bg(rgb(SIGNAL))),
                    )
                    // The display name, then the key the CLI takes (`--env`).
                    .child(
                        ui::v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().child(env.name.clone()))
                            .child(
                                ui::h_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .font_family(theme.mono_font_family.clone())
                                            .text_xs()
                                            .text_color(theme.muted_foreground)
                                            .child(env.key.clone()),
                                    )
                                    .when(is_default, |el| el.child(tag("default", cx))),
                            ),
                    )
                    .on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.select(key.clone(), window, cx)
                        }),
                    )
            }))
            .child(div().h(px(8.)))
            .child(
                Button::new("new-environment")
                    .ghost()
                    .small()
                    .icon(IconName::Plus)
                    .label("New environment")
                    .selected(new_active)
                    .on_click(cx.listener(|this, _, window, cx| this.show_new(window, cx))),
            )
    }

    fn render_env(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = Vec::new();
        let env = match &self.env {
            Load::Ready(env) => env.clone(),
            Load::Loading => return vec![muted("Loading…", cx).into_any_element()],
            Load::Unavailable => {
                return vec![
                    muted("This workspace has no environments yet.", cx).into_any_element(),
                ];
            }
            Load::Failed(e) => return vec![danger(e.clone(), cx).text_sm().into_any_element()],
        };
        let is_default = self
            .workspace
            .ready()
            .and_then(|w| w.default_environment.as_deref())
            == Some(env.env.as_str());
        let title = env
            .environment
            .name
            .clone()
            .unwrap_or_else(|| env.env.clone());
        out.push(
            ui::h_flex()
                .w_full()
                .gap_2()
                .child(div().text_xl().child(title))
                .when(is_default, |el| el.child(tag("default", cx)))
                .child(div().flex_1())
                .child(
                    Button::new("edit-in-file")
                        .ghost()
                        .small()
                        .icon(IconName::ExternalLink)
                        .label("Edit in file")
                        .tooltip("Open the file in your editor")
                        .on_click(cx.listener(|this, _, _, cx| this.edit_in_file(cx))),
                )
                .into_any_element(),
        );
        out.push(
            mono(self.file_label(), cx)
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
        );
        if self.stale {
            let theme = cx.theme();
            out.push(
                ui::h_flex()
                    .w_full()
                    .mt_2()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.warning.opacity(0.5))
                    .text_sm()
                    .child(div().flex_1().child(
                        "The file changed on disk. Saving changes only the variables you edited; \
                         Revert shows the file as it is.",
                    ))
                    .child(
                        Button::new("revert")
                            .small()
                            .label("Revert")
                            .on_click(cx.listener(|this, _, window, cx| this.revert(window, cx))),
                    )
                    .into_any_element(),
            );
        }

        // Variables.
        out.push(heading("Variables", cx).into_any_element());
        let mut vars = group(cx).child(
            line(cx)
                .child(
                    div()
                        .w(px(180.))
                        .flex_none()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Display name"),
                )
                .child(div().flex_1().child(Input::new(&self.display_name).small())),
        );
        for (ix, row) in self.rows.iter().enumerate() {
            let id = row.id;
            let error = self
                .row_errors
                .iter()
                .find(|e| e.row == ix)
                .map(|e| e.message.clone());
            vars = vars.child(
                ui::v_flex()
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        ui::h_flex()
                            .w_full()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(180.))
                                    .flex_none()
                                    .child(Input::new(&row.name).small()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&row.value).small()),
                            )
                            .child(
                                Button::new(SharedString::from(format!("remove-var-{id}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::Close)
                                    .tooltip("Remove variable")
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.remove_var(id, cx)),
                                    ),
                            ),
                    )
                    .when_some(error, |el, e| el.child(danger(e, cx))),
            );
        }
        if self.rows.is_empty() {
            vars = vars.child(line(cx).child(muted("No variables.", cx)));
        }
        let status = if self.saving {
            "Saving…"
        } else if !self.row_errors.is_empty() {
            "Fix the rows marked in red"
        } else if self.dirty {
            "Unsaved changes"
        } else {
            ""
        };
        vars = vars.child(
            ui::h_flex()
                .w_full()
                .px_3()
                .py_1p5()
                .gap_2()
                .child(
                    Button::new("add-var")
                        .ghost()
                        .small()
                        .icon(IconName::Plus)
                        .label("Add variable")
                        .on_click(cx.listener(|this, _, window, cx| this.add_var(window, cx))),
                )
                .child(div().flex_1())
                .child(muted(status, cx).text_xs())
                .child(
                    Button::new("save-vars")
                        .primary()
                        .small()
                        .label("Save  ⌘S")
                        .disabled(!self.dirty || self.saving || !self.row_errors.is_empty())
                        .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                ),
        );
        out.push(vars.into_any_element());
        if let Some(e) = &self.save_error {
            out.push(danger(e.clone(), cx).text_sm().into_any_element());
        }

        // Secrets.
        out.push(heading("Secrets", cx).into_any_element());
        out.push(
            muted(
                "Only names live in the file. Values are stored in the OS keychain and never shown.",
                cx,
            )
            .text_xs()
            .into_any_element(),
        );
        let mut secrets = group(cx);
        let listed = self.secrets.ready();
        for (name, spec) in env.environment.secrets.iter() {
            let entry = listed.and_then(|l| l.iter().find(|e| &e.name == name));
            let badge = model::source_badge(entry);
            let stored = badge.removable();
            let (set_name, remove_name, undeclare_name) =
                (name.clone(), name.clone(), name.clone());
            secrets = secrets.child(
                line(cx)
                    .child(
                        ui::v_flex()
                            .w(px(180.))
                            .flex_none()
                            .min_w_0()
                            .child(mono(name.clone(), cx).text_sm())
                            .when_some(spec.description.clone(), |el, d| {
                                el.child(muted(d, cx).text_xs().truncate())
                            }),
                    )
                    .child(source_badge(format!("source-{name}"), &badge, cx))
                    .child(div().flex_1())
                    .child(
                        Button::new(SharedString::from(format!("set-secret-{name}")))
                            .xsmall()
                            .label(if stored { "Replace…" } else { "Set…" })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.prompt_secret(set_name.clone(), window, cx)
                            })),
                    )
                    .when(stored, |el| {
                        el.child(
                            Button::new(SharedString::from(format!("remove-secret-{name}")))
                                .xsmall()
                                .ghost()
                                .label("Remove")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.request_remove_secret(remove_name.clone(), window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("undeclare-{name}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Undeclare (remove from the file)")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.undeclare_secret(undeclare_name.clone(), window, cx)
                            })),
                    ),
            );
        }
        if env.environment.secrets.is_empty() {
            secrets = secrets.child(line(cx).child(muted("No secrets declared.", cx)));
        }
        secrets = secrets.child(
            ui::h_flex()
                .w_full()
                .px_3()
                .py_1p5()
                .gap_2()
                .child(
                    div()
                        .w(px(180.))
                        .flex_none()
                        .child(Input::new(&self.new_secret).small()),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.new_secret_description).small()),
                )
                .child(
                    Button::new("declare-secret")
                        .small()
                        .icon(IconName::Plus)
                        .label("Add secret")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.declare_secret(window, cx)),
                        ),
                ),
        );
        out.push(secrets.into_any_element());
        if let Some(e) = &self.secret_error {
            out.push(danger(e.clone(), cx).text_sm().into_any_element());
        }
        if let Load::Failed(e) = &self.secrets {
            out.push(danger(format!("Secret sources: {e}"), cx).into_any_element());
        }

        // Network, read-only.
        out.push(heading("Network", cx).into_any_element());
        let rows = model::network_rows(&env.environment.network);
        let mut network = group(cx);
        if rows.is_empty() {
            network = network.child(line(cx).child(muted(
                "Not set: the system proxy settings and trust store are used.",
                cx,
            )));
        }
        for (label, value) in rows {
            network = network.child(
                line(cx)
                    .child(
                        div()
                            .w(px(180.))
                            .flex_none()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(label),
                    )
                    .child(div().flex_1().min_w_0().child(mono(value, cx))),
            );
        }
        out.push(network.into_any_element());
        out.push(
            ui::h_flex()
                .gap_2()
                .child(
                    muted(
                        "Proxy, CA and client certificate settings are edited by hand in the [network] table.",
                        cx,
                    )
                    .text_xs(),
                )
                .child(
                    Button::new("network-edit-in-file")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ExternalLink)
                        .label("Edit in file")
                        .on_click(cx.listener(|this, _, _, cx| this.edit_in_file(cx))),
                )
                .into_any_element(),
        );
        out
    }

    fn render_new(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let label = |text: &'static str, cx: &App| {
            div()
                .w(px(140.))
                .flex_none()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(text)
        };
        let has_envs = !self.env_keys().is_empty();
        let mut out = vec![
            div().text_xl().child("New environment").into_any_element(),
            muted(
                "Creates environments/<key>.toml. Copying takes the variables and the secret names; \
                 secret values are not copied.",
                cx,
            )
            .into_any_element(),
        ];
        out.push(
            group(cx)
                .mt_2()
                .child(
                    line(cx)
                        .child(label("Key", cx))
                        .child(div().flex_1().child(Input::new(&self.new_key).small())),
                )
                .child(
                    line(cx)
                        .child(label("Display name", cx))
                        .child(div().flex_1().child(Input::new(&self.new_name).small())),
                )
                .child(
                    line(cx).child(label("Copy from", cx)).child(
                        div()
                            .w(px(220.))
                            .child(Select::new(&self.copy_from).small()),
                    ),
                )
                .into_any_element(),
        );
        if let Some(e) = &self.new_error {
            out.push(danger(e.clone(), cx).text_sm().into_any_element());
        }
        out.push(
            ui::h_flex()
                .w_full()
                .pt_2()
                .gap_2()
                .justify_end()
                .when(has_envs, |el| {
                    el.child(
                        Button::new("cancel-new").small().label("Cancel").on_click(
                            cx.listener(|this, _, window, cx| this.cancel_new(window, cx)),
                        ),
                    )
                })
                .child(
                    Button::new("create-environment")
                        .primary()
                        .small()
                        .label("Create  ⌘S")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.create_environment(window, cx)),
                        ),
                )
                .into_any_element(),
        );
        out
    }
}

impl Focusable for EnvEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for EnvEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.workspace, self.mode) {
            (Load::Failed(e), _) => vec![danger(e.clone(), cx).text_sm().into_any_element()],
            (Load::Loading, _) => vec![muted("Loading…", cx).into_any_element()],
            (_, Mode::New) => self.render_new(cx),
            (_, Mode::Edit) => self.render_env(cx),
        };
        let nav = self.render_nav(cx).into_any_element();
        let theme = cx.theme();
        ui::h_flex()
            .id("environments")
            .key_context(ENVIRONMENTS_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_save))
            .on_action(cx.listener(Self::on_close))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(nav)
            .child(
                div()
                    .id("environments-content")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .child(
                        ui::v_flex()
                            .w_full()
                            .min_w_0()
                            .max_w(px(760.))
                            .px_8()
                            .py_6()
                            .gap_2()
                            .children(body),
                    ),
            )
    }
}

/// `root/environments/<env>.toml`.
#[cfg(test)]
pub(crate) fn env_file(root: &std::path::Path, env: &str) -> PathBuf {
    root.join("environments").join(format!("{env}.toml"))
}

#[cfg(test)]
mod tests;
