//! The root entity, window setup and action handlers.
//!
//! `DispatcherApp` holds the backend handle ([`Api`]) and the open workspace
//! snapshot, and listens to backend events so changes made elsewhere (the
//! CLI, agents, other windows) show up live (ARCHITECTURE.md §7).

use std::{path::PathBuf, rc::Rc};

use dispatcher_agent::{
    AgentConfigOutput, AgentSessionsOutput,
    session::{SessionSummary, SessionView},
};
use dispatcher_core::{
    RequestId, TreeNode,
    action::{ActionError, ActionSpec, CancellationToken, PendingApproval},
    actions::ListApprovalsOutput,
    actions::{
        CreateRequestOutput, FromCurlOutput, OpenWorkspaceOutput, RequestOutput, ResponseView,
        SendRequestOutput, ToCurlOutput, WorkspaceSummary,
    },
    events::Event,
};
use futures::{StreamExt as _, future::Either};
use gpui::{
    App, AppContext as _, Bounds, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, QuitMode, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, TaskExt as _,
    TitlebarOptions, Window, WindowBounds, WindowOptions, div, prelude::FluentBuilder as _, px,
    size,
};
use serde_json::{Value, json};

use crate::{
    actions::{
        self, APP_CONTEXT, CancelSend, EditEnvironments, FocusApprovals, FocusUrl, Invoke,
        OpenCommandPalette, OpenSettings, OpenWorkspace, Quit, SetApiKey, ToggleAgentPanel,
        ToggleSidebar,
    },
    agent_panel::{AgentPanel, AgentPanelEvent},
    api::{Api, decode},
    approvals::{ApprovalEvent, ApprovalStack},
    browser_status::BrowserIndicator,
    config,
    palette::{self, InputContext, Palette, PaletteChosen, PaletteCommand, UiCommand},
    present,
    request_editor::{EditorEvent, RequestEditor},
    response_viewer::{MAX_BODY_BYTES, ResponseViewer, ResponseViewerEvent},
    sidebar::{Sidebar, SidebarEvent},
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, IconName, NoticeKind, Select,
        SelectEvent, SelectState, Selectable as _, Sizable as _,
    },
};

/// Starts the app and opens the main window. Returns when the app quits.
pub fn run() {
    let api = match Api::connect(&format!("app-{}", std::process::id())) {
        Ok(api) => api,
        Err(e) => {
            eprintln!("dispatcher: {e}");
            std::process::exit(1);
        }
    };
    // Opening the startup workspace before the event loop starts lets the
    // first frame show it; GPUI's foreground executor isn't running yet, so
    // nothing is blocked. A window opened behind others draws that first
    // frame and then nothing until it is uncovered, when it catches up (#16).
    let preloaded = initial_workspace().map(|path| preload(&api, path));
    let preloaded_root = match &preloaded {
        Some(Preloaded::Opened { workspace, .. }) => Some(PathBuf::from(&workspace.workspace.root)),
        _ => None,
    };
    let agent = preload_agent(&api);
    gpui_platform::application()
        .with_assets(ui::assets())
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(move |cx: &mut App| {
            init(cx);
            set_menus(cx);
            cx.set_global(AppApi(api.clone()));
            cx.set_global(ShowAgent(config::show_agent()));
            let debug_api = api.clone();
            open_main_window(api, preloaded, agent, cx);
            crate::settings::open_for_debug(&debug_api, cx);
            crate::environments::open_for_debug(&debug_api, preloaded_root, cx);
        });
}

/// The agent panel's state and the pending approvals, read before the
/// window opens so the first frame shows them (like the workspace).
#[derive(Default)]
pub struct AgentPreload {
    open: bool,
    session: Option<SessionView>,
    sessions: Vec<SessionSummary>,
    config: Option<AgentConfigOutput>,
    approvals: Vec<PendingApproval>,
}

fn preload_agent(api: &Api) -> AgentPreload {
    use futures::executor::block_on as block;
    let (open, session) = config::agent_panel();
    let session = session.and_then(|id| {
        block(api.call::<SessionView>("agent.session", json!({ "session": id }))).ok()
    });
    AgentPreload {
        open,
        session,
        sessions: block(api.call::<AgentSessionsOutput>("agent.sessions", json!({})))
            .map(|o| o.sessions)
            .unwrap_or_default(),
        config: block(api.call::<AgentConfigOutput>("agent.config", json!({}))).ok(),
        approvals: block(api.call::<ListApprovalsOutput>("approval.list", json!({})))
            .map(|o| o.approvals)
            .unwrap_or_default(),
    }
}

/// The workspace to open at startup: the first argument, else
/// `DISPATCHER_WORKSPACE`, else the last one opened.
fn initial_workspace() -> Option<PathBuf> {
    std::env::args_os()
        .nth(1)
        .or_else(|| std::env::var_os("DISPATCHER_WORKSPACE"))
        .map(PathBuf::from)
        .or_else(config::last_workspace)
        .map(|path| std::path::absolute(&path).unwrap_or(path))
}

/// The startup workspace, read before the window opens.
// Built once at startup; its size is irrelevant.
#[allow(clippy::large_enum_variant)]
pub enum Preloaded {
    Opened {
        workspace: OpenWorkspaceOutput,
        first: Option<(RequestId, RequestOutput)>,
    },
    /// Opening failed; the window retries and reports the error.
    Failed(PathBuf),
}

fn preload(api: &Api, path: PathBuf) -> Preloaded {
    let open = api.call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": path }));
    let Ok(workspace) = futures::executor::block_on(open) else {
        return Preloaded::Failed(path);
    };
    let first = first_request(&workspace.tree).cloned().and_then(|id| {
        let get = api.call::<RequestOutput>(
            "request.get",
            json!({ "workspace": workspace.workspace.id, "id": id }),
        );
        futures::executor::block_on(get).ok().map(|out| (id, out))
    });
    Preloaded::Opened { workspace, first }
}

/// The backend every window shares, for app-level actions (⌘, opens
/// Settings from any window).
pub(crate) struct AppApi(pub(crate) Api);

impl gpui::Global for AppApi {}

/// Whether the built-in agent is shown: Settings → Advanced → "Show
/// built-in agent", off by default (parked, ARCHITECTURE.md §14). Windows
/// observe it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ShowAgent(pub(crate) bool);

impl gpui::Global for ShowAgent {}

/// [`ShowAgent`]'s value (off when unset).
pub(crate) fn agent_shown(cx: &App) -> bool {
    cx.try_global::<ShowAgent>().is_some_and(|s| s.0)
}

/// Registers the widget library, theme, keymap and app-level actions.
pub fn init(cx: &mut App) {
    ui::init(cx);
    actions::bind_keys(cx);
    cx.on_action(|_: &OpenSettings, cx| {
        if let Some(api) = cx.try_global::<AppApi>().map(|a| a.0.clone()) {
            crate::settings::open(api, cx);
        }
    });
    cx.on_action(|_: &Quit, cx| cx.quit());
}

/// The app menu: Settings… (⌘,) and Quit (⌘Q).
fn set_menus(cx: &mut App) {
    cx.set_menus([gpui::Menu {
        name: "Dispatcher".into(),
        items: vec![
            gpui::MenuItem::action("Settings…", OpenSettings),
            gpui::MenuItem::separator(),
            gpui::MenuItem::action("Quit Dispatcher", Quit),
        ],
        disabled: false,
    }]);
}

fn open_main_window(api: Api, preloaded: Option<Preloaded>, agent: AgentPreload, cx: &mut App) {
    let startup_notice = api.startup_notice().map(|(kind, message)| {
        let kind = match kind {
            crate::api::Notice::Info => NoticeKind::Info,
            crate::api::Notice::Warning => NoticeKind::Warning,
        };
        (kind, message.to_owned())
    });
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(720.), px(480.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Dispatcher".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        let app = cx.new(|cx| {
            let mut app = DispatcherApp::new(api, true, window, cx);
            match preloaded {
                Some(Preloaded::Opened { workspace, first }) => {
                    app.show_workspace(workspace, first, window, cx);
                }
                Some(Preloaded::Failed(path)) => app.open_workspace(path, window, cx),
                None => {}
            }
            app.restore_agent_panel(agent, window, cx);
            app
        });
        if let Some((kind, message)) = startup_notice {
            let app = app.clone();
            // After this frame, once `Root` (which hosts notifications) exists.
            window.defer(cx, move |window, cx| {
                app.update(cx, |app, cx| app.notify(kind, message, window, cx));
            });
        }
        let focus = app.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        ui::root(app, window, cx)
    })
    .detach_and_log_err(cx);
}

/// A send in flight.
struct Sending {
    cancel: CancellationToken,
    _task: Task<()>,
}

pub struct DispatcherApp {
    focus_handle: FocusHandle,
    api: Api,
    /// Write the last opened workspace to the app config (off in tests).
    remember: bool,
    workspace: Option<WorkspaceSummary>,
    pub(crate) sidebar: Entity<Sidebar>,
    pub(crate) request_editor: Entity<RequestEditor>,
    pub(crate) response_viewer: Entity<ResponseViewer>,
    pub(crate) agent_panel: Entity<AgentPanel>,
    pub(crate) approvals: Entity<ApprovalStack>,
    env: Entity<SelectState<Vec<SharedString>>>,
    /// The environment picked last, restored when "Edit environments…" (the
    /// select's last entry) is chosen.
    env_picked: Option<SharedString>,
    /// Tells the editor which variables the newly picked environment defines.
    _env_changed: Option<Subscription>,
    /// The `run` of this window's sends: values `[capture]` takes stay
    /// available to later sends until the environment or workspace changes.
    run: String,
    sidebar_visible: bool,
    agent_visible: bool,
    /// The session the agent panel shows, remembered with its visibility.
    agent_session: Option<String>,
    sending: Option<Sending>,
    specs: Option<Vec<ActionSpec>>,
    /// The browser extension's state; `None` until known, or when the
    /// backend has no browser module.
    browser: Option<BrowserIndicator>,
    /// A tree refresh is in flight; `refresh_again` asks for one more.
    refreshing: bool,
    refresh_again: bool,
    /// Every notification shown, for tests.
    pub(crate) notices: Vec<String>,
    tasks: Vec<Task<()>>,
    _events: Task<()>,
}

impl DispatcherApp {
    pub fn new(api: Api, remember: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let sidebar = cx.new(Sidebar::new);
        let request_editor = cx.new(|cx| RequestEditor::new(api.clone(), window, cx));
        let response_viewer = cx.new(|cx| ResponseViewer::new(window, cx));
        let env = ui::string_select(Vec::new(), None, window, cx);
        cx.subscribe_in(&sidebar, window, Self::on_sidebar_event)
            .detach();
        cx.subscribe_in(
            &request_editor,
            window,
            |this, _, event: &EditorEvent, window, cx| {
                let EditorEvent::Notify(message) = event;
                this.notify(NoticeKind::Warning, message.clone(), window, cx);
            },
        )
        .detach();
        cx.subscribe_in(
            &response_viewer,
            window,
            |this, _, event: &ResponseViewerEvent, window, cx| {
                let ResponseViewerEvent::Reveal {
                    response_id,
                    reveal,
                } = event;
                let mut selector = json!({ "response_id": response_id });
                if *reveal {
                    selector["reveal_secrets"] = json!(true);
                }
                this.load_response(selector, window, cx);
            },
        )
        .detach();
        let agent_panel = cx.new(|cx| AgentPanel::new(api.clone(), window, cx));
        // Settings → Advanced hides or shows the built-in agent.
        cx.observe_global::<ShowAgent>(|_, cx| cx.notify()).detach();
        cx.subscribe_in(
            &agent_panel,
            window,
            |this, _, event: &AgentPanelEvent, window, cx| match event {
                AgentPanelEvent::Notify(kind, message) => {
                    this.notify(*kind, message.clone(), window, cx);
                }
                AgentPanelEvent::SessionTitles(titles) => {
                    let titles = titles.clone();
                    this.approvals
                        .update(cx, |a, cx| a.set_session_titles(titles, cx));
                }
                AgentPanelEvent::SessionShown(session) => {
                    this.agent_session.clone_from(session);
                    this.remember_agent_panel();
                    // A loaded session may already be waiting on approvals.
                    let pending = this.approvals.read(cx).pending().to_vec();
                    this.agent_panel.update(cx, |p, cx| {
                        for approval in &pending {
                            p.approval_added(approval, cx);
                        }
                    });
                }
            },
        )
        .detach();
        let approvals = cx.new(|_| ApprovalStack::new(api.clone()));
        cx.subscribe_in(
            &approvals,
            window,
            |this, _, event: &ApprovalEvent, window, cx| match event {
                ApprovalEvent::Added(approval) => {
                    this.agent_panel
                        .update(cx, |p, cx| p.approval_added(approval, cx));
                    cx.notify();
                }
                ApprovalEvent::Removed(id) => {
                    this.agent_panel
                        .update(cx, |p, cx| p.approval_removed(id, cx));
                    cx.notify();
                }
                ApprovalEvent::Error(message) => {
                    this.notify(NoticeKind::Error, message.clone(), window, cx);
                }
            },
        )
        .detach();
        // Approvals raised before this window opened.
        approvals.update(cx, |a, cx| a.resync(window, cx));

        let events = Self::listen(api.clone(), window, cx);
        let api_for_browser = api.clone();
        let specs = api.specs();
        let load_specs = cx.spawn(async move |this, cx| {
            if let Ok(specs) = specs.await {
                this.update(cx, |this, cx| {
                    let titles = specs
                        .iter()
                        .map(|s| (s.id.to_string(), s.title.clone()))
                        .collect();
                    this.approvals
                        .update(cx, |a, cx| a.set_action_titles(titles, cx));
                    this.specs = Some(specs);
                })
                .ok();
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            api,
            remember,
            workspace: None,
            sidebar,
            request_editor,
            response_viewer,
            agent_panel,
            approvals,
            env,
            env_picked: None,
            _env_changed: None,
            run: format!("app-{}", uuid::Uuid::new_v4()),
            sidebar_visible: true,
            agent_visible: false,
            agent_session: None,
            sending: None,
            specs: None,
            browser: None,
            refreshing: false,
            refresh_again: false,
            notices: Vec::new(),
            tasks: vec![load_specs, Self::load_browser(&api_for_browser, cx)],
            _events: events,
        }
    }

    /// Fetches `browser.status` for the status bar indicator.
    fn load_browser(api: &Api, cx: &mut Context<Self>) -> Task<()> {
        let status = api.call::<Value>("browser.status", json!({}));
        cx.spawn(async move |this, cx| {
            // `not_found`: a daemon without the browser module; no indicator.
            let browser = status.await.ok().map(|s| BrowserIndicator::from_status(&s));
            this.update(cx, |this, cx| {
                this.browser = browser;
                cx.notify();
            })
            .ok();
        })
    }

    /// Forwards backend events into the app until the window closes. When
    /// the backend is swapped (Settings started, stopped or restarted the
    /// daemon), subscribes to the new one and resyncs.
    fn listen(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                // Taken before subscribing, so a swap in between isn't missed.
                let mut changed = api.changed();
                match api.subscribe().await {
                    Ok(mut stream) => loop {
                        match futures::future::select(stream.next(), &mut changed).await {
                            Either::Left((Some(item), _)) => {
                                let alive = this.update_in(cx, |this, window, cx| match item {
                                    Ok(event) => this.on_backend_event(event, window, cx),
                                    // Events were dropped: resync what they
                                    // would have told us.
                                    Err(_) => this.resync(window, cx),
                                });
                                if alive.is_err() {
                                    return;
                                }
                            }
                            // The backend went away: wait for the next one.
                            Either::Left((None, _)) => {
                                changed.await;
                                break;
                            }
                            Either::Right(_) => break,
                        }
                    },
                    Err(e) => {
                        eprintln!("dispatcher: cannot subscribe to events: {}", e.message);
                        changed.await;
                    }
                }
                if this
                    .update_in(cx, |this, window, cx| this.reconnected(window, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
    }

    /// On a new backend: reopen the workspace there first (a fresh daemon
    /// has none open), then resync.
    fn reconnected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.agent_panel
            .update(cx, |p, cx| p.backend_changed(window, cx));
        let Some(root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            self.resync(window, cx);
            return;
        };
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": root }));
        let task = cx.spawn_in(window, async move |this, cx| {
            let _ = open.await;
            this.update_in(cx, |this, window, cx| this.resync(window, cx))
                .ok();
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    /// Re-reads everything events would have told us (after lag, or on a
    /// new backend).
    fn resync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_tree(window, cx);
        self.request_editor
            .update(cx, |e, cx| e.external_change(window, cx));
        self.approvals.update(cx, |a, cx| a.resync(window, cx));
        self.agent_panel
            .update(cx, |p, cx| p.refresh_sessions(window, cx));
        let task = Self::load_browser(&self.api, cx);
        self.tasks.push(task);
        cx.notify();
    }

    fn on_backend_event(&mut self, event: Event, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(browser) = BrowserIndicator::from_event(&event) {
            self.browser = Some(browser);
            cx.notify();
            return;
        }
        match &event {
            Event::ApprovalRequested {
                approval_id,
                caller,
                action,
                summary,
                input,
                created_ms,
                expires_ms,
                grantable,
                grant_scope,
                context,
            } => {
                let approval = PendingApproval {
                    approval_id: approval_id.clone(),
                    caller: caller.clone(),
                    action: action.clone(),
                    summary: summary.clone(),
                    input: input.clone(),
                    created_ms: *created_ms,
                    expires_ms: *expires_ms,
                    grantable: *grantable,
                    grant_scope: grant_scope.clone(),
                    context: context.clone(),
                };
                let consent = approval.is_consent();
                self.approvals
                    .update(cx, |a, cx| a.requested(approval, window, cx));
                // A consent change from the browser popup: the user just
                // clicked there and waits for this card, so bring the app
                // forward with the card focused (⌘↵ confirms).
                if consent {
                    cx.activate(true);
                    window.activate_window();
                    if let Some(focus) = self.approvals.read(cx).focus_of(approval_id) {
                        focus.focus(window, cx);
                    }
                }
                return;
            }
            Event::ApprovalResolved { approval_id, .. } => {
                self.approvals
                    .update(cx, |a, cx| a.resolved(approval_id, cx));
                return;
            }
            Event::AgentDelta { .. }
            | Event::AgentThinking { .. }
            | Event::AgentToolCall { .. }
            | Event::AgentToolResult { .. }
            | Event::AgentFinished { .. }
            | Event::JobFinished { .. } => {
                self.agent_panel
                    .update(cx, |p, cx| p.on_event(&event, window, cx));
                return;
            }
            _ => {}
        }
        let open_ws = self.workspace.as_ref().map(|w| w.id.as_str());
        match event {
            Event::RequestChanged { workspace_id, id }
                if Some(workspace_id.as_str()) == open_ws =>
            {
                self.refresh_tree(window, cx);
                if self.selected_request(cx).as_deref() == Some(id.as_str()) {
                    self.request_editor
                        .update(cx, |e, cx| e.external_change(window, cx));
                }
            }
            // An environment, the manifest or folder metadata changed.
            Event::WorkspaceChanged { workspace_id, .. }
                if Some(workspace_id.as_str()) == open_ws =>
            {
                self.refresh_tree(window, cx);
            }
            Event::ResponseReceived {
                workspace_id,
                request_id,
                response_id,
            } if Some(workspace_id.as_str()) == open_ws
                && self.selected_request(cx).as_deref() == Some(request_id.as_str())
                // Our own send shows its response itself.
                && self.sending.is_none() =>
            {
                let shown = self.response_viewer.read(cx).response_id();
                if shown.as_deref() != Some(response_id.as_str()) {
                    self.load_response(json!({ "response_id": response_id }), window, cx);
                }
            }
            _ => {}
        }
    }

    fn notify(
        &mut self,
        kind: NoticeKind,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        ui::notify(window, kind, message.clone(), cx);
        self.notices.push(message);
    }

    /// The request open in the editor.
    fn selected_request(&self, cx: &App) -> Option<String> {
        self.request_editor
            .read(cx)
            .request_id()
            .map(ToString::to_string)
    }

    fn selected_env(&self, cx: &App) -> Option<String> {
        self.env
            .read(cx)
            .selected_value()
            .filter(|v| v.as_ref() != crate::environments::EDIT_ENVIRONMENTS)
            .map(ToString::to_string)
    }

    /// Opens the environment editor on the selected environment.
    fn edit_environments(&mut self, _: &EditEnvironments, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(root) = self.workspace.as_ref().map(|w| PathBuf::from(&w.root)) {
            let env = self.selected_env(cx);
            crate::environments::open(self.api.clone(), root, env, cx);
        }
    }

    /// Rebuilds the environment select's entries after the list changed
    /// (one created in the editor or on disk), keeping the selection.
    fn sync_env_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(summary) = self.workspace.as_ref() else {
            return;
        };
        let labels =
            crate::environments::select_labels(summary.environments.iter().map(|e| e.key.as_str()));
        let selected = self.selected_env(cx);
        let row = selected
            .as_deref()
            .and_then(|s| summary.environments.iter().position(|e| e.key == s))
            .or_else(|| {
                summary
                    .default_environment
                    .as_deref()
                    .and_then(|d| summary.environments.iter().position(|e| e.key == d))
            })
            .or((!summary.environments.is_empty()).then_some(0));
        self.env.update(cx, |s, cx| {
            s.set_items(labels, window, cx);
            s.set_selected_index(row.map(|r| ui::IndexPath::default().row(r)), window, cx);
        });
        self.env_picked = self.env.read(cx).selected_value().cloned();
    }

    fn input_context(&self, cx: &App) -> InputContext {
        InputContext {
            workspace: self.workspace.as_ref().map(|w| w.id.clone()),
            workspace_root: self.workspace.as_ref().map(|w| w.root.clone()),
            request_id: self.selected_request(cx),
            env: self.selected_env(cx),
            domain: self
                .request_editor
                .read(cx)
                .draft(cx)
                .and_then(|r| palette::literal_host(&r.url)),
        }
    }

    // ---- Workspace -------------------------------------------------------

    pub fn open_workspace(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": path }));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = open.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => this.show_workspace(out, None, window, cx),
                Err(e) => {
                    let message = format!(
                        "Cannot open {}: {}",
                        path.display(),
                        present::error_summary(&e)
                    );
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.tasks.push(task);
    }

    /// Opens the sample workspace for the demo API in ~/dispatcher-demo,
    /// creating it first (as `dispatch init --example` does) if needed.
    fn open_demo_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = dirs::home_dir().map(|home| home.join("dispatcher-demo")) else {
            self.notify(NoticeKind::Error, "No home directory".into(), window, cx);
            return;
        };
        if dir.join("dispatcher.toml").is_file() {
            self.open_workspace(dir, window, cx);
            return;
        }
        let create = self.api.create_demo_workspace(dir.clone());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = create.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => this.show_workspace(out, None, window, cx),
                Err(e) => {
                    let message = format!(
                        "Cannot create the sample workspace in {}: {}",
                        dir.display(),
                        present::error_summary(&e)
                    );
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.tasks.push(task);
    }

    /// Shows an opened workspace. `first`, when given, is the first request
    /// already read, shown at once instead of after a `request.get`.
    fn show_workspace(
        &mut self,
        out: OpenWorkspaceOutput,
        first: Option<(RequestId, RequestOutput)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = out.workspace;
        let same = self.workspace.as_ref().is_some_and(|w| w.id == summary.id);
        if self.remember {
            config::remember_workspace(std::path::Path::new(&summary.root));
        }
        if !summary.diagnostics.is_empty() {
            let n = summary.diagnostics.len();
            let message =
                format!("{n} file(s) in the workspace could not be loaded and were skipped");
            self.notify(NoticeKind::Warning, message, window, cx);
        }
        let envs =
            crate::environments::select_labels(summary.environments.iter().map(|e| e.key.as_str()));
        let selected = summary
            .default_environment
            .as_ref()
            .and_then(|d| summary.environments.iter().position(|e| &e.key == d))
            .or(if summary.environments.is_empty() {
                None
            } else {
                Some(0)
            });
        self.env = ui::string_select(envs, selected, window, cx);
        self.env_picked = self.env.read(cx).selected_value().cloned();
        self._env_changed = Some(cx.subscribe_in(
            &self.env,
            window,
            // `Confirm` is the select's only event.
            |this,
             select,
             SelectEvent::Confirm(value): &SelectEvent<Vec<SharedString>>,
             window,
             cx| {
                if value.as_ref().map(AsRef::as_ref) == Some(crate::environments::EDIT_ENVIRONMENTS)
                {
                    // Not an environment: put the last one back, open the editor.
                    let picked = this.env_picked.clone();
                    select.update(cx, |s, cx| match picked {
                        Some(picked) => s.set_selected_value(&picked, window, cx),
                        None => s.set_selected_index(None, window, cx),
                    });
                    this.edit_environments(&EditEnvironments, window, cx);
                    return;
                }
                this.env_picked = value.clone();
                this.push_variables(cx);
                this.clear_captures(cx);
            },
        ));
        self.sidebar.update(cx, |s, cx| {
            s.set_tree(&summary.id, &summary.name, &out.tree, cx)
        });
        let workspace_id = summary.id.clone();
        self.agent_panel
            .update(cx, |p, _| p.set_workspace(Some(workspace_id)));
        self.workspace = Some(summary);
        self.push_variables(cx);
        if !same {
            self.clear_captures(cx);
            self.request_editor.update(cx, |e, cx| e.clear(window, cx));
            self.response_viewer.update(cx, |v, cx| v.clear(cx));
            let workspace_id = self
                .workspace
                .as_ref()
                .map(|w| w.id.clone())
                .unwrap_or_default();
            if let Some((id, request)) = first {
                self.request_editor
                    .update(cx, |e, cx| e.show(workspace_id, id, request, window, cx));
            }
            if let Some(first) = first_request(&out.tree) {
                let first = first.to_string();
                self.sidebar.update(cx, |s, cx| s.select(&first, cx));
            }
        }
        cx.notify();
    }

    /// Forgets the values this window's sends captured (another environment
    /// or workspace must not get the previous one's token).
    fn clear_captures(&self, cx: &mut Context<Self>) {
        let clear = self.api.invoke("capture.clear", json!({ "run": self.run }));
        // Errors don't matter: the store also drops old runs by itself.
        cx.background_spawn(async move {
            let _ = clear.await;
        })
        .detach();
    }

    /// Tells the editor which `{{variables}}` the workspace and the selected
    /// environment define, so the URL can flag the others.
    fn push_variables(&mut self, cx: &mut Context<Self>) {
        let env = self.selected_env(cx);
        let defined = self
            .workspace
            .as_ref()
            .map(|w| present::defined_names(w, env.as_deref()));
        self.request_editor
            .update(cx, |e, cx| e.set_variables(defined, env, cx));
    }

    /// Re-reads the tree (`workspace.open` on an open workspace is cheap).
    /// Refreshes requested while one runs are coalesced into one more.
    fn refresh_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            return;
        };
        if self.refreshing {
            self.refresh_again = true;
            return;
        }
        self.refreshing = true;
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": root }));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = open.await;
            this.update_in(cx, |this, window, cx| {
                this.refreshing = false;
                if let Ok(out) = result {
                    let ws = &out.workspace;
                    this.sidebar
                        .update(cx, |s, cx| s.set_tree(&ws.id, &ws.name, &out.tree, cx));
                    // Environment and variable edits arrive this way too.
                    if this.workspace.as_ref().is_some_and(|w| w.id == ws.id) {
                        let keys = |w: &WorkspaceSummary| {
                            w.environments
                                .iter()
                                .map(|e| e.key.clone())
                                .collect::<Vec<_>>()
                        };
                        let envs_changed = this.workspace.as_ref().map(keys) != Some(keys(ws));
                        this.workspace = Some(out.workspace);
                        if envs_changed {
                            this.sync_env_select(window, cx);
                        }
                        this.push_variables(cx);
                    }
                }
                if std::mem::take(&mut this.refresh_again) {
                    this.refresh_tree(window, cx);
                }
            })
            .ok();
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn on_sidebar_event(
        &mut self,
        _: &Entity<Sidebar>,
        event: &SidebarEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SidebarEvent::RequestSelected(id) => self.open_request(id, window, cx),
            SidebarEvent::NewRequest => self.new_request(window, cx),
        }
    }

    pub fn open_request(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.as_ref().map(|w| w.id.clone()) else {
            return;
        };
        if self.selected_request(cx).as_deref() != Some(id) {
            self.response_viewer.update(cx, |v, cx| v.clear(cx));
            // Show the last response this request got, if any.
            self.load_response(
                json!({ "workspace": workspace, "request_id": id }),
                window,
                cx,
            );
        }
        self.request_editor
            .update(cx, |e, cx| e.open(&workspace, id, window, cx));
    }

    fn new_request(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.as_ref().map(|w| w.id.clone()) else {
            return;
        };
        let folder = self.selected_folder(cx);
        let create = self.api.call::<CreateRequestOutput>(
            "request.create",
            json!({ "workspace": workspace, "folder": folder, "name": "New request" }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = create.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => {
                    let id = out.id.to_string();
                    this.refresh_tree_then_select(id, window, cx);
                }
                Err(e) => this.notify(NoticeKind::Error, present::error_summary(&e), window, cx),
            })
            .ok();
        });
        self.tasks.push(task);
    }

    /// The folder of the open request, where new requests go.
    fn selected_folder(&self, cx: &App) -> Option<String> {
        self.selected_request(cx)
            .and_then(|id| RequestId::new(id).ok())
            .and_then(|id| id.folder().map(str::to_owned))
    }

    /// `request.to_curl` on the open request ({{variables}} kept), copied to
    /// the clipboard.
    fn copy_as_curl(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(workspace), Some(id)) = (
            self.workspace.as_ref().map(|w| w.id.clone()),
            self.selected_request(cx),
        ) else {
            self.notify(
                NoticeKind::Info,
                "Open a request to copy it as cURL".into(),
                window,
                cx,
            );
            return;
        };
        let call = self.api.call::<ToCurlOutput>(
            "request.to_curl",
            json!({ "workspace": workspace, "id": id }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(out.command));
                    let mut message = format!("Copied {id} as cURL");
                    if let Some(warning) = out.warnings.first() {
                        message.push_str(&format!(" ({warning})"));
                    }
                    this.notify(NoticeKind::Success, message, window, cx);
                }
                Err(e) => {
                    let message = format!("Copy as cURL: {}", present::error_summary(&e));
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    /// `request.from_curl` with the clipboard's text, into the open
    /// request's folder; then opens the new request.
    fn import_curl_from_clipboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.as_ref().map(|w| w.id.clone()) else {
            self.notify(
                NoticeKind::Info,
                "Open a workspace first".into(),
                window,
                cx,
            );
            return;
        };
        let Some(command) = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .filter(|text| !text.trim().is_empty())
        else {
            self.notify(
                NoticeKind::Warning,
                "The clipboard has no text; copy a cURL command first".into(),
                window,
                cx,
            );
            return;
        };
        let call = self.api.call::<FromCurlOutput>(
            "request.from_curl",
            json!({ "workspace": workspace, "folder": self.selected_folder(cx), "command": command }),
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => {
                    let id = out.id.to_string();
                    let message = present::import_summary(&id, &out.warnings, &out.credentials);
                    let kind = if out.warnings.is_empty() {
                        NoticeKind::Success
                    } else {
                        NoticeKind::Warning
                    };
                    this.notify(kind, message, window, cx);
                    this.refresh_tree_then_select(id, window, cx);
                }
                Err(e) => {
                    let message = format!("Import cURL: {}", present::error_summary(&e));
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn refresh_tree_then_select(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.workspace.as_ref().map(|w| w.root.clone()) else {
            return;
        };
        let open = self
            .api
            .call::<OpenWorkspaceOutput>("workspace.open", json!({ "path": root }));
        let task = cx.spawn_in(window, async move |this, cx| {
            if let Ok(out) = open.await {
                this.update_in(cx, |this, window, cx| {
                    this.sidebar.update(cx, |s, cx| {
                        s.set_tree(&out.workspace.id, &out.workspace.name, &out.tree, cx);
                        s.select(&id, cx);
                    });
                    this.request_editor
                        .read(cx)
                        .url_focus_handle(cx)
                        .focus(window, cx);
                })
                .ok();
            }
        });
        self.tasks.push(task);
    }

    // ---- Send ------------------------------------------------------------

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending.is_some() {
            return;
        }
        let (Some(workspace), Some(id)) = (
            self.workspace.as_ref().map(|w| w.id.clone()),
            self.selected_request(cx),
        ) else {
            self.notify(
                NoticeKind::Info,
                "Select a request to send".into(),
                window,
                cx,
            );
            return;
        };
        // The viewer reads the full response with response.get.
        let mut input = json!({
            "workspace": workspace,
            "id": id,
            "max_body_bytes": 0,
            "run": self.run,
        });
        if let Some(env) = self.selected_env(cx) {
            input["env"] = Value::String(env);
        }
        // Typing that the debounced save hasn't stored yet still goes out.
        if let Some(patch) = self.request_editor.read(cx).unsaved_patch(cx) {
            input["overrides"] = serde_json::to_value(patch).unwrap_or(Value::Null);
        }
        let cancel = CancellationToken::new();
        let send = self
            .api
            .invoke_cancellable("request.send", input, cancel.clone());
        let api = self.api.clone();
        self.response_viewer.update(cx, |v, cx| v.set_loading(cx));
        self.request_editor
            .update(cx, |e, cx| e.set_sending(true, cx));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result: Result<(ResponseView, SendRequestOutput), ActionError> = async {
                let sent: SendRequestOutput = decode(send.await?)?;
                let view = api
                    .call(
                        "response.get",
                        json!({
                            "response_id": sent.response_id,
                            "workspace": workspace,
                            "body": "text",
                            "max_bytes": MAX_BODY_BYTES,
                        }),
                    )
                    .await?;
                Ok((view, sent))
            }
            .await;
            this.update_in(cx, |this, window, cx| {
                this.sending = None;
                this.request_editor
                    .update(cx, |e, cx| e.set_sending(false, cx));
                this.response_viewer.update(cx, |v, cx| match result {
                    Ok((response, sent)) => {
                        v.set_response(response, window, cx);
                        v.set_checks(sent.assertions, cx);
                    }
                    Err(e) => v.set_error(present::describe_error(&e), cx),
                });
            })
            .ok();
        });
        self.sending = Some(Sending {
            cancel,
            _task: task,
        });
    }

    fn cancel_send(&mut self, _: &CancelSend, _: &mut Window, _: &mut Context<Self>) {
        if let Some(sending) = &self.sending {
            sending.cancel.cancel();
        }
    }

    /// Shows the response `response.get` finds for `selector` (a
    /// `response_id`, or a `request_id` for its latest response; with
    /// `reveal_secrets: true`, secrets the server echoed are shown).
    fn load_response(&mut self, selector: Value, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = selector;
        let reveal = input["reveal_secrets"] == json!(true);
        input["body"] = json!("text");
        input["max_bytes"] = json!(MAX_BODY_BYTES);
        let get = self.api.call::<ResponseView>("response.get", input);
        let task = cx.spawn_in(window, async move |this, cx| {
            // No response yet is the normal case for a fresh request.
            if let Ok(response) = get.await {
                this.update_in(cx, |this, window, cx| {
                    this.response_viewer.update(cx, |v, cx| {
                        if reveal {
                            v.set_revealed_response(response, window, cx);
                        } else {
                            // A response from history: its checks weren't kept.
                            v.set_response(response, window, cx);
                            v.set_checks(None, cx);
                        }
                    });
                })
                .ok();
            }
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    // ---- Registry actions ------------------------------------------------

    fn on_invoke(&mut self, action: &Invoke, window: &mut Window, cx: &mut Context<Self>) {
        match &action.input {
            None if action.id == "request.send" => self.send(window, cx),
            None if action.id == "request.to_curl" => self.copy_as_curl(window, cx),
            None => self.invoke_from_context(&action.id, window, cx),
            Some(input) => self.run_action(action.id.clone(), input.clone(), window, cx),
        }
    }

    /// Runs `id` with its input filled from context, or asks for the rest
    /// in a JSON dialog when required fields can't be inferred.
    fn invoke_from_context(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(spec) = self
            .specs
            .as_ref()
            .and_then(|specs| specs.iter().find(|s| s.id.as_str() == id))
            .cloned()
        else {
            let message = format!("Unknown action {id}");
            self.notify(NoticeKind::Error, message, window, cx);
            return;
        };
        let inferred = palette::infer_input(id, &spec.input_schema, &self.input_context(cx));
        if inferred.missing.is_empty() {
            self.run_action(id.to_owned(), Value::Object(inferred.input), window, cx);
            return;
        }
        let skeleton = palette::skeleton(&spec.input_schema, &inferred);
        let text = serde_json::to_string_pretty(&skeleton).unwrap_or_else(|_| "{}".into());
        let editor = ui::json_editor(text, window, cx);
        let this = cx.weak_entity();
        let action_id = id.to_owned();
        let on_run: ui::OnRun = Rc::new(move |text, window, cx| {
            let action_id = action_id.clone();
            this.update(cx, |this, cx| match serde_json::from_str::<Value>(&text) {
                Ok(input) => this.run_action(action_id, input, window, cx),
                Err(e) => this.notify(NoticeKind::Error, format!("Invalid JSON: {e}"), window, cx),
            })
            .ok();
        });
        let hint = format!("Fill in {} and run.", inferred.missing.join(", "));
        ui::open_json_dialog(spec.title.into(), hint.into(), editor, on_run, window, cx);
    }

    /// Invokes a registry action and reports the outcome as a notification.
    fn run_action(
        &mut self,
        id: String,
        input: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call = self.api.invoke(&id, input);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(output) => {
                    if id == "workspace.open"
                        && let Ok(out) = decode::<OpenWorkspaceOutput>(output.clone())
                    {
                        this.show_workspace(out, None, window, cx);
                    }
                    let message = if id == "browser.capture.import" {
                        present::capture_import_summary(&output)
                    } else {
                        format!("{id}: {}", summarize(&output))
                    };
                    this.notify(NoticeKind::Success, message, window, cx);
                }
                Err(e) => {
                    let message = format!("{id}: {}", present::error_summary(&e));
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    // ---- Palette and UI actions ------------------------------------------

    fn open_command_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries = palette::entries(self.specs.as_deref().unwrap_or_default(), agent_shown(cx));
        let palette = cx.new(|cx| Palette::new(entries, window, cx));
        cx.subscribe_in(
            &palette,
            window,
            |this, _, PaletteChosen(entry), window, cx| {
                ui::close_dialog(window, cx);
                match &entry.command {
                    PaletteCommand::Registry(id) if id == "request.send" => this.send(window, cx),
                    PaletteCommand::Registry(id) if id == "request.to_curl" => {
                        this.copy_as_curl(window, cx)
                    }
                    PaletteCommand::Registry(id) => this.invoke_from_context(id, window, cx),
                    PaletteCommand::Ui(UiCommand::ToggleSidebar) => {
                        this.toggle_sidebar(&ToggleSidebar, window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::FocusUrl) => {
                        this.focus_url(&FocusUrl, window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::OpenWorkspace) => {
                        this.prompt_workspace(&OpenWorkspace, window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::ToggleAgentPanel) => {
                        this.toggle_agent_panel(&ToggleAgentPanel, window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::SetApiKey) => {
                        this.set_api_key(&SetApiKey, window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::ImportCurlFromClipboard) => {
                        this.import_curl_from_clipboard(window, cx)
                    }
                    PaletteCommand::Ui(UiCommand::OpenSettings) => {
                        crate::settings::open(this.api.clone(), cx)
                    }
                    PaletteCommand::Ui(UiCommand::EditEnvironments) => {
                        this.edit_environments(&EditEnvironments, window, cx)
                    }
                }
            },
        )
        .detach();
        let focus = palette.read(cx).state().read(cx).focus_handle(cx);
        ui::open_view_dialog(palette.into(), focus, window, cx);
    }

    fn prompt_workspace(&mut self, _: &OpenWorkspace, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Workspace".into()),
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update_in(cx, |this, window, cx| this.open_workspace(path, window, cx))
                    .ok();
            }
        });
        self.tasks.push(task);
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_visible = !self.sidebar_visible;
        cx.notify();
    }

    fn focus_url(&mut self, _: &FocusUrl, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.request_editor.read(cx).url_focus_handle(cx);
        handle.focus(window, cx);
    }

    pub(crate) fn toggle_agent_panel(
        &mut self,
        _: &ToggleAgentPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !agent_shown(cx) {
            return;
        }
        self.agent_visible = !self.agent_visible;
        self.remember_agent_panel();
        if self.agent_visible {
            let focus = self.agent_panel.read(cx).prompt_focus(cx);
            // Focus once the panel's input is laid out.
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        } else {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Reopens the agent panel where it was left (app config), with the
    /// state read before the window opened.
    fn restore_agent_panel(
        &mut self,
        agent: AgentPreload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.agent_visible = agent.open;
        self.agent_session = agent.session.as_ref().map(|s| s.summary.id.clone());
        self.approvals.update(cx, |a, cx| {
            for approval in agent.approvals {
                a.requested(approval, window, cx);
            }
        });
        self.agent_panel.update(cx, |p, cx| {
            p.show_preloaded(agent.sessions, agent.config, agent.session, window, cx);
        });
    }

    fn remember_agent_panel(&self) {
        if self.remember {
            config::remember_agent_panel(self.agent_visible, self.agent_session.clone());
        }
    }

    fn set_api_key(&mut self, _: &SetApiKey, window: &mut Window, cx: &mut Context<Self>) {
        if !agent_shown(cx) {
            return;
        }
        self.agent_panel
            .update(cx, |p, cx| p.prompt_api_key(window, cx));
    }

    fn focus_approvals(&mut self, _: &FocusApprovals, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(focus) = self.approvals.read(cx).first_focus() {
            focus.focus(window, cx);
        }
    }

    // ---- Rendering -------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let has_envs = self
            .workspace
            .as_ref()
            .is_some_and(|w| !w.environments.is_empty());
        ui::h_flex()
            .h(px(40.))
            .px_2()
            .gap_2()
            .flex_none()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .child(
                Button::new("open-workspace")
                    .ghost()
                    .small()
                    .icon(IconName::FolderOpen)
                    .label("Open Workspace…")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenWorkspace), cx)),
            )
            .child(div().flex_1())
            .when(has_envs, |row| {
                row.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Environment"),
                )
                .child(div().w(px(140.)).child(Select::new(&self.env).small()))
            })
            .when(!has_envs && self.workspace.is_some(), |row| {
                row.child(
                    Button::new("edit-environments")
                        .ghost()
                        .small()
                        .label("Environments…")
                        .tooltip("Create and edit environments")
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(EditEnvironments), cx)
                        }),
                )
            })
            .child(
                Button::new("palette")
                    .ghost()
                    .small()
                    .icon(IconName::Search)
                    .tooltip("Command palette (⌘K)")
                    .on_click(|_, window, cx| {
                        window.dispatch_action(Box::new(OpenCommandPalette), cx)
                    }),
            )
            .when(agent_shown(cx), |row| {
                row.child(
                    Button::new("agent-toggle")
                        .ghost()
                        .small()
                        .icon(IconName::Bot)
                        .selected(self.agent_visible)
                        .tooltip("Agent (⌘I)")
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(ToggleAgentPanel), cx)
                        }),
                )
            })
            .child(
                Button::new("settings")
                    .ghost()
                    .small()
                    .icon(IconName::Settings)
                    .tooltip("Settings (⌘,)")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenSettings), cx)),
            )
    }

    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pending = self.approvals.read(cx).count();
        let theme = cx.theme();
        let mode = self.api.mode();
        let note = SharedString::from(self.api.note());
        let root = self
            .workspace
            .as_ref()
            .map(|w| w.root.clone())
            .unwrap_or_else(|| "No workspace".into());
        let badge = (pending > 0).then(|| {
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
                .on_click(|_, window, cx| window.dispatch_action(Box::new(FocusApprovals), cx))
        });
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
            .child(
                ui::h_flex()
                    .id("backend-mode")
                    .gap_1()
                    .child(div().size(px(6.)).rounded_full().bg(match mode {
                        crate::api::BackendMode::Daemon => theme.success,
                        crate::api::BackendMode::Embedded => theme.info,
                    }))
                    .child(mode.label())
                    .tooltip(move |window, cx| ui::text_tooltip(note.clone(), window, cx)),
            )
            .children(self.browser.map(|browser| {
                let tooltip = SharedString::from(browser.tooltip());
                let dot = if browser.capturing {
                    theme.danger
                } else if browser.active() {
                    theme.success
                } else {
                    theme.muted_foreground
                };
                ui::h_flex()
                    .id("browser-status")
                    .gap_1()
                    .child(div().size(px(6.)).rounded_full().bg(dot))
                    .child(browser.label())
                    .tooltip(move |window, cx| ui::text_tooltip(tooltip.clone(), window, cx))
            }))
            .child(div().flex_1().truncate().child(root))
            .children(badge)
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        ui::v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_3()
            .child(div().text_lg().child("No workspace open"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("Open a directory containing a dispatcher.toml, or try the sample workspace for the public demo API."),
            )
            .child(
                Button::new("empty-open")
                    .primary()
                    .label("Open Workspace…")
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenWorkspace), cx)),
            )
            .child(
                Button::new("empty-demo")
                    .label("Open Sample Workspace")
                    .tooltip("Creates ~/dispatcher-demo (dispatch init --example) and opens it")
                    .on_click(cx.listener(|this, _, window, cx| this.open_demo_workspace(window, cx))),
            )
    }
}

/// The first request in the tree, depth first.
fn first_request(nodes: &[TreeNode]) -> Option<&RequestId> {
    nodes.iter().find_map(|node| match node {
        TreeNode::Request { id, .. } => Some(id),
        TreeNode::Folder { children, .. } => first_request(children),
    })
}

/// A short, single-line rendering of an action output for a notification.
fn summarize(output: &Value) -> String {
    const MAX: usize = 160;
    let text = output.to_string();
    if text.chars().count() > MAX {
        let cut: String = text.chars().take(MAX).collect();
        format!("{cut}…")
    } else {
        text
    }
}

impl Focusable for DispatcherApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DispatcherApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let center = if self.workspace.is_none() {
            ui::resizable_panel().child(self.render_empty(cx))
        } else {
            ui::resizable_panel().child(
                ui::v_resizable("editor-response")
                    .child(
                        ui::resizable_panel()
                            .size(px(380.))
                            .size_range(px(160.)..px(2000.))
                            .child(self.request_editor.clone()),
                    )
                    .child(
                        ui::resizable_panel()
                            .size_range(px(120.)..px(2000.))
                            .child(self.response_viewer.clone()),
                    ),
            )
        };
        let body = div().flex_1().min_h_0().child(
            ui::h_resizable("main")
                .child(
                    ui::resizable_panel()
                        .visible(self.sidebar_visible && self.workspace.is_some())
                        .size(px(260.))
                        .size_range(px(180.)..px(480.))
                        .child(self.sidebar.clone()),
                )
                .child(center)
                .child(
                    ui::resizable_panel()
                        .visible(self.agent_visible && agent_shown(cx))
                        .size(px(400.))
                        .size_range(px(300.)..px(800.))
                        .child(self.agent_panel.clone()),
                ),
        );
        let toolbar = self.render_toolbar(cx).into_any_element();
        let status_bar = self.render_status_bar(cx).into_any_element();
        let theme = cx.theme();
        ui::v_flex()
            .id("dispatcher-app")
            .key_context(APP_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::on_invoke))
            .on_action(cx.listener(Self::cancel_send))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::focus_url))
            .on_action(cx.listener(Self::open_command_palette))
            .on_action(cx.listener(Self::prompt_workspace))
            .on_action(cx.listener(Self::toggle_agent_panel))
            .on_action(cx.listener(Self::set_api_key))
            .on_action(cx.listener(Self::focus_approvals))
            .on_action(cx.listener(Self::edit_environments))
            .relative()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(toolbar)
            .child(body)
            .child(status_bar)
            // Non-modal: the rest of the window stays usable.
            .child(
                div()
                    .absolute()
                    .right(px(16.))
                    .bottom(px(36.))
                    .child(self.approvals.clone()),
            )
    }
}

#[cfg(test)]
mod tests;
