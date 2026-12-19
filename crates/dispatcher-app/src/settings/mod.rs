//! The Settings window (ARCHITECTURE.md §7): ⌘, or Dispatcher > Settings…
//!
//! Sections, in order: General (version, manual update check), Daemon
//! (status, start / stop / restart), Browser extension (native host per
//! browser, connection, site access), Use with your agent (MCP config
//! snippets for the developer's own coding agent, external MCP servers),
//! Approvals (standing grants), Advanced ("Show built-in agent") and, last
//! and low-key, the built-in agent, listed only when shown (it is parked,
//! ARCHITECTURE.md §14).
//!
//! Every change is an action through the shared [`Api`], except the
//! daemon's lifecycle and the MCP snippets, which run the bundled
//! `dispatch` ([`daemon`]). Secrets are never drawn: API keys go straight
//! from a masked input to `secret.set`, and the MCP token is masked in the
//! snippet until the user clicks Show.

mod daemon;
pub mod model;
mod update;

use std::{
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use dispatcher_agent::{
    AgentConfigOutput, CredentialSourceName, CredentialStatusOutput, ProviderCredential,
    config::EFFORTS,
};
use dispatcher_core::{
    action::{ActionError, ErrorCode, SessionGrant},
    actions::{ListGrantsOutput, ListRulesOutput, ResponseView, SendRequestOutput},
    events::Event,
    policy::RuleSource,
};
use futures::{StreamExt as _, future::Either};
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, Entity, FocusHandle,
    Focusable, Global, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, TitlebarOptions, Window,
    WindowBounds, WindowHandle, WindowOptions, div, prelude::FluentBuilder as _, px, rgb, size,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use self::{
    daemon::{Control, DaemonInfo},
    model::{BrowserStatus, Domains, HARNESSES, HostStatus, McpServers},
    update::Verdict,
};
use crate::{
    actions::SETTINGS_CONTEXT,
    api::{Api, BackendMode, Target, decode},
    present,
    ui::{
        self, ActiveTheme as _, Button, ButtonVariants as _, Checkbox, Disableable as _, Input,
        InputEvent, InputState, NoticeKind, Root, Select, SelectEvent, SelectState, Sizable as _,
    },
};

/// The signal yellow of the brand (brand/README.md): the active marker only.
const SIGNAL: u32 = 0xF2B705;

/// The daemon's MCP HTTP endpoint (`dispatch daemon run --mcp-http`).
const MCP_HTTP_ADDR: &str = "127.0.0.1:7377";

/// The Chrome Web Store listing (`STORE_EXTENSION_ID`). It opens once the
/// store's review passes; `None` disables the button.
const WEB_STORE_URL: Option<&str> =
    Some("https://chromewebstore.google.com/detail/cjggagjjhddnbcmflnhbbcfefbmchclf");

/// A part of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    General,
    Daemon,
    Browser,
    Mcp,
    Approvals,
    Advanced,
    Agent,
}

impl Section {
    pub const ALL: [Section; 7] = [
        Section::General,
        Section::Daemon,
        Section::Browser,
        Section::Mcp,
        Section::Approvals,
        Section::Advanced,
        Section::Agent,
    ];

    /// `general`, `daemon`, `browser`, `mcp`, `approvals`, `advanced`,
    /// `agent`.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.key() == name)
    }

    fn key(self) -> &'static str {
        match self {
            Section::General => "general",
            Section::Daemon => "daemon",
            Section::Browser => "browser",
            Section::Mcp => "mcp",
            Section::Approvals => "approvals",
            Section::Advanced => "advanced",
            Section::Agent => "agent",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Section::General => "General",
            Section::Daemon => "Daemon",
            Section::Browser => "Browser extension",
            Section::Mcp => "Use with your agent",
            Section::Approvals => "Approvals",
            Section::Advanced => "Advanced",
            Section::Agent => "Built-in agent",
        }
    }
}

/// A value read from the backend.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Load<T> {
    #[default]
    Loading,
    Ready(T),
    /// The backend has no such action (a daemon without the module, or an
    /// embedded host for daemon-only state).
    Unavailable,
    Failed(String),
}

impl<T> Load<T> {
    fn from_result(result: Result<T, ActionError>) -> Self {
        match result {
            Ok(value) => Load::Ready(value),
            Err(e) if e.code == ErrorCode::NotFound => Load::Unavailable,
            Err(e) => Load::Failed(present::error_summary(&e)),
        }
    }

    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(value) => Some(value),
            _ => None,
        }
    }
}

/// The manual update check.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum UpdateState {
    #[default]
    Idle,
    Checking,
    Done(Verdict),
    Failed(String),
}

/// The open Settings window, so ⌘, focuses it instead of opening another.
#[derive(Default)]
struct SettingsWindow {
    handle: Option<WindowHandle<Root>>,
    /// A window is being opened: a second ⌘, before it exists does nothing.
    opening: bool,
}

impl Global for SettingsWindow {}

/// Opens the Settings window, or brings the open one to the front.
pub fn open(api: Api, cx: &mut App) {
    let dispatch = crate::api::find_dispatch();
    let socket = dispatcher_protocol::DISPATCHER.default_socket_path().ok();
    open_with(api, dispatch, socket, cx);
}

/// [`open`] with the `dispatch` binary and daemon socket given.
pub fn open_with(api: Api, dispatch: Option<PathBuf>, socket: Option<PathBuf>, cx: &mut App) {
    open_at(api, dispatch, socket, Section::General, cx);
}

/// Debug builds only: `DISPATCHER_DEBUG_SETTINGS=<section>` opens Settings
/// on that section at launch (screenshots of the real window).
pub fn open_for_debug(api: &Api, cx: &mut App) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Some(section) = std::env::var("DISPATCHER_DEBUG_SETTINGS")
        .ok()
        .and_then(|name| Section::parse(&name))
    else {
        return;
    };
    let dispatch = crate::api::find_dispatch();
    let socket = dispatcher_protocol::DISPATCHER.default_socket_path().ok();
    open_at(api.clone(), dispatch, socket, section, cx);
}

fn open_at(
    api: Api,
    dispatch: Option<PathBuf>,
    socket: Option<PathBuf>,
    section: Section,
    cx: &mut App,
) {
    if cx.try_global::<SettingsWindow>().is_some_and(|w| w.opening) {
        return;
    }
    let existing = cx.try_global::<SettingsWindow>().and_then(|w| w.handle);
    if let Some(handle) = existing
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let bounds = Bounds::centered(None, size(px(880.), px(640.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(640.), px(420.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Dispatcher Settings".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Set before the window exists, synchronously.
    cx.set_global(SettingsWindow {
        handle: None,
        opening: true,
    });
    let opened = cx.open_window(options, move |window, cx| {
        let settings = cx.new(|cx| {
            let mut settings = Settings::new(api, dispatch, socket, window, cx);
            settings.show(section, window, cx);
            settings
        });
        let focus = settings.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        ui::root(settings, window, cx)
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        let handle = match result {
            Ok(handle) => Some(handle),
            Err(e) => {
                eprintln!("dispatcher: cannot open the Settings window: {e}");
                None
            }
        };
        cx.update(|cx| {
            cx.set_global(SettingsWindow {
                handle,
                opening: false,
            })
        });
    })
    .detach();
}

pub struct Settings {
    focus_handle: FocusHandle,
    api: Api,
    /// The bundled `dispatch` (daemon control, MCP snippets).
    dispatch: Option<PathBuf>,
    /// The daemon socket the app uses.
    socket: Option<PathBuf>,
    /// Move the app onto (or off) the daemon after start / stop / restart;
    /// off with `DISPATCHER_NO_DAEMON` (and in tests).
    pub(crate) follow_daemon: bool,
    /// Write preferences to app.json (off in tests).
    pub(crate) persist: bool,
    pub(crate) section: Section,
    pub(crate) update: UpdateState,
    pub(crate) daemon: Load<DaemonInfo>,
    /// A start / stop / restart in flight.
    pub(crate) daemon_busy: Option<Control>,
    /// Stop or Restart clicked once while jobs run: the next click confirms.
    pub(crate) armed: Option<Control>,
    /// The last workspace from app.json, read when the window opens and
    /// on refresh (not every frame).
    last_workspace: Option<String>,
    pub(crate) host: Load<HostStatus>,
    host_busy: bool,
    pub(crate) browser: Load<BrowserStatus>,
    pub(crate) domains: Load<Domains>,
    harness: Entity<SelectState<Vec<&'static str>>>,
    pub(crate) harness_ix: usize,
    pub(crate) http: bool,
    /// The hint (where to paste) and the snippet, unmasked.
    pub(crate) snippet: Load<(Option<String>, String)>,
    /// Bumped by every `load_snippet`: a load that finishes after a newer
    /// one started (the user switched harness) is dropped.
    snippet_gen: u64,
    pub(crate) reveal: bool,
    pub(crate) servers: Load<McpServers>,
    endpoint_listening: Option<bool>,
    pub(crate) grants: Load<Vec<SessionGrant>>,
    pub(crate) rules: Load<ListRulesOutput>,
    pub(crate) credentials: Load<CredentialStatusOutput>,
    agent_config: Option<AgentConfigOutput>,
    model: Entity<InputState>,
    effort: Entity<SelectState<Vec<&'static str>>>,
    /// Every notification shown, for tests.
    pub(crate) notices: Vec<String>,
    tasks: Vec<Task<()>>,
    _events: Task<()>,
}

impl Settings {
    pub fn new(
        api: Api,
        dispatch: Option<PathBuf>,
        socket: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let labels: Vec<&'static str> = HARNESSES.iter().map(|(label, _)| *label).collect();
        let harness = ui::label_select(labels, 0, window, cx);
        cx.subscribe_in(
            &harness,
            window,
            |this, _, event: &SelectEvent<Vec<&'static str>>, window, cx| {
                if let SelectEvent::Confirm(Some(label)) = event
                    && let Some(ix) = HARNESSES.iter().position(|(l, _)| l == label)
                {
                    this.harness_ix = ix;
                    this.load_snippet(window, cx);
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
        let events = Self::listen(api.clone(), window, cx);
        let mut this = Self {
            focus_handle: cx.focus_handle(),
            api,
            dispatch,
            socket,
            follow_daemon: !crate::api::no_daemon(),
            persist: !cfg!(test),
            section: Section::General,
            update: UpdateState::Idle,
            daemon: Load::Loading,
            daemon_busy: None,
            armed: None,
            last_workspace: None,
            host: Load::Loading,
            host_busy: false,
            browser: Load::Loading,
            domains: Load::Loading,
            harness,
            harness_ix: 0,
            http: false,
            snippet: Load::Loading,
            snippet_gen: 0,
            reveal: false,
            servers: Load::Loading,
            endpoint_listening: None,
            grants: Load::Loading,
            rules: Load::Loading,
            credentials: Load::Loading,
            agent_config: None,
            model,
            effort,
            notices: Vec::new(),
            tasks: Vec::new(),
            _events: events,
        };
        this.refresh_all(window, cx);
        this
    }

    /// Follows browser events and backend swaps.
    fn listen(api: Api, window: &mut Window, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let mut changed = api.changed();
                if let Ok(mut stream) = api.subscribe().await {
                    loop {
                        match futures::future::select(stream.next(), &mut changed).await {
                            Either::Left((Some(Ok(Event::BrowserChanged { .. })), _)) => {
                                let alive = this.update_in(cx, |this, window, cx| {
                                    this.load_browser(window, cx);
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
                // A new backend: everything may differ.
                if this
                    .update_in(cx, |this, window, cx| this.refresh_all(window, cx))
                    .is_err()
                {
                    return;
                }
            }
        })
    }

    pub(crate) fn refresh_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load_daemon(window, cx);
        self.load_host(window, cx);
        self.load_browser(window, cx);
        self.load_snippet(window, cx);
        self.load_servers(window, cx);
        self.probe_endpoint(window, cx);
        self.load_grants(window, cx);
        self.load_rules(window, cx);
        // Keychain lookups only when the user looks at the agent.
        if self.section == Section::Agent {
            self.load_agent(window, cx);
        }
        self.last_workspace = crate::config::last_workspace().map(|p| p.display().to_string());
        cx.notify();
    }

    pub(crate) fn show(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.section = section;
        // Cheap reads: show what is true now.
        match section {
            Section::Daemon => self.load_daemon(window, cx),
            Section::Browser => {
                self.load_host(window, cx);
                self.load_browser(window, cx);
            }
            Section::Mcp => {
                self.load_servers(window, cx);
                self.probe_endpoint(window, cx);
            }
            Section::Approvals => {
                self.load_rules(window, cx);
                self.load_grants(window, cx);
            }
            Section::Agent => self.load_agent(window, cx),
            Section::General | Section::Advanced => {}
        }
        cx.notify();
    }

    fn push_task(&mut self, task: Task<()>) {
        self.tasks.retain(|t| !t.is_ready());
        self.tasks.push(task);
    }

    fn notify(&mut self, kind: NoticeKind, message: String, window: &mut Window, cx: &mut App) {
        ui::notify(window, kind, message.clone(), cx);
        self.notices.push(message);
    }

    /// Calls `action` and stores its decoded output with `set`.
    fn load<T: DeserializeOwned + Send + 'static>(
        &mut self,
        action: &str,
        input: Value,
        set: fn(&mut Self, Load<T>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call = self.api.call::<T>(action, input);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update(cx, |this, cx| {
                set(this, Load::from_result(result));
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Runs a mutating `action`, reports a failure, then calls `then`.
    fn mutate(
        &mut self,
        action: &str,
        input: Value,
        success: Option<String>,
        then: fn(&mut Self, &mut Window, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call = self.api.invoke(action, input);
        let action = action.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => {
                        if let Some(message) = success {
                            this.notify(NoticeKind::Success, message, window, cx);
                        }
                    }
                    Err(e) => {
                        let message = format!("{action}: {}", present::error_summary(&e));
                        this.notify(NoticeKind::Error, message, window, cx);
                    }
                }
                then(this, window, cx);
            })
            .ok();
        });
        self.push_task(task);
    }

    // ---- General -----------------------------------------------------------

    /// GitHub's latest release, fetched through an inline `request.send`.
    pub(crate) fn check_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.update == UpdateState::Checking {
            return;
        }
        self.update = UpdateState::Checking;
        cx.notify();
        let api = self.api.clone();
        let send = self.api.invoke("request.send", update::send_input());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result: Result<Verdict, String> = async {
                let sent: SendRequestOutput =
                    decode(send.await.map_err(|e| present::error_summary(&e))?)
                        .map_err(|e| e.message)?;
                if sent.status != 200 {
                    return Err(format!("GitHub answered {}", sent.status));
                }
                let view: ResponseView = api
                    .call(
                        "response.get",
                        json!({ "response_id": sent.response_id, "body": "text" }),
                    )
                    .await
                    .map_err(|e| present::error_summary(&e))?;
                let body = view.body.unwrap_or_default();
                let release = update::parse_release(&body)?;
                Ok(update::verdict(env!("CARGO_PKG_VERSION"), release))
            }
            .await;
            this.update(cx, |this, cx| {
                this.update = match result {
                    Ok(verdict) => UpdateState::Done(verdict),
                    Err(e) => UpdateState::Failed(e),
                };
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    // ---- Daemon ------------------------------------------------------------

    pub(crate) fn load_daemon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(exe) = self.dispatch.clone() else {
            self.daemon = Load::Unavailable;
            return;
        };
        let status = daemon::status(&exe, self.socket.as_deref());
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = status.await;
            this.update(cx, |this, cx| {
                this.daemon = match result {
                    Ok(info) => Load::Ready(info),
                    Err(e) => Load::Failed(e),
                };
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Starts, stops or restarts the daemon, then moves the app onto (or
    /// off) it, unless `DISPATCHER_NO_DAEMON` pins the app to an embedded
    /// host. Stop and Restart cancel running jobs, so with jobs running the
    /// first click only warns and the second confirms.
    pub(crate) fn control_daemon(
        &mut self,
        what: Control,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(exe) = self.dispatch.clone() else {
            return;
        };
        if self.daemon_busy.is_some() {
            return;
        }
        let jobs = self
            .daemon
            .ready()
            .filter(|i| i.running)
            .map_or(0, |i| i.jobs_running);
        if what != Control::Start && jobs > 0 && self.armed != Some(what) {
            self.armed = Some(what);
            let message = format!(
                "{jobs} running job(s) will be cancelled. Click {} again to confirm.",
                capitalize(what.verb())
            );
            self.notify(NoticeKind::Warning, message, window, cx);
            cx.notify();
            return;
        }
        self.armed = None;
        self.daemon_busy = Some(what);
        cx.notify();
        let target = self.follow_daemon.then(|| match what {
            Control::Stop => Target::Embedded {
                reason: "the daemon was stopped from Settings".into(),
            },
            Control::Start | Control::Restart => Target::Daemon { start: false },
        });
        let done = spawn_control(&exe, self.socket.as_deref(), what, self.api.clone(), target);
        let task = cx.spawn_in(window, async move |this, cx| {
            let (result, moved) = done
                .await
                .unwrap_or_else(|_| (Err("the daemon control thread stopped".to_owned()), None));
            this.update_in(cx, |this, window, cx| {
                this.daemon_busy = None;
                match (result, moved) {
                    (Err(e), _) => {
                        let message = format!("Cannot {} the daemon: {e}", what.verb());
                        this.notify(NoticeKind::Error, message, window, cx);
                    }
                    (Ok(_), Some(Err(e))) => {
                        let message =
                            format!("The daemon changed but the app could not follow: {e}");
                        this.notify(NoticeKind::Warning, message, window, cx);
                    }
                    (Ok(out), _) => {
                        this.notify(NoticeKind::Success, capitalize(&out), window, cx);
                    }
                }
                this.load_daemon(window, cx);
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Moves the app onto a daemon that runs while the app is embedded (it
    /// was started again by something else, such as the browser's native
    /// host, after Stop).
    pub(crate) fn use_daemon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let reconnect = self.api.reconnect(Target::Daemon { start: false });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = reconnect.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => this.notify(
                        NoticeKind::Success,
                        "The app now uses the daemon".into(),
                        window,
                        cx,
                    ),
                    Err(e) => this.notify(
                        NoticeKind::Error,
                        format!("Cannot connect to the daemon: {e}"),
                        window,
                        cx,
                    ),
                }
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    // ---- Browser -----------------------------------------------------------

    pub(crate) fn load_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(
            "browser.host.status",
            json!({}),
            |this, v| this.host = v,
            window,
            cx,
        );
    }

    pub(crate) fn load_browser(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(
            "browser.status",
            json!({}),
            |this, v| this.browser = v,
            window,
            cx,
        );
        self.load(
            "browser.domains",
            json!({}),
            |this, v| this.domains = v,
            window,
            cx,
        );
    }

    /// `browser.host.install` (or `uninstall`) for `browsers` (empty: the
    /// action's default).
    pub(crate) fn host_action(
        &mut self,
        install: bool,
        browsers: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.host_busy {
            return;
        }
        self.host_busy = true;
        let (action, done) = if install {
            ("browser.host.install", "Native host installed")
        } else {
            ("browser.host.uninstall", "Native host removed")
        };
        self.mutate(
            action,
            json!({ "browsers": browsers }),
            Some(done.to_owned()),
            |this, window, cx| {
                this.host_busy = false;
                this.load_host(window, cx);
            },
            window,
            cx,
        );
    }

    /// Revokes one per-domain permission.
    pub(crate) fn revoke_domain(
        &mut self,
        action: &'static str,
        domain: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mutate(
            action,
            json!({ "domain": domain }),
            Some(format!("Revoked for {domain}")),
            |this, window, cx| this.load_browser(window, cx),
            window,
            cx,
        );
    }

    // ---- MCP ---------------------------------------------------------------

    pub(crate) fn load_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.snippet_gen += 1;
        let generation = self.snippet_gen;
        let Some(exe) = self.dispatch.clone() else {
            self.snippet = Load::Unavailable;
            return;
        };
        self.reveal = false;
        // Loading until this snippet answers: never the previous agent's.
        self.snippet = Load::Loading;
        let client = HARNESSES[self.harness_ix.min(HARNESSES.len() - 1)].1;
        let run = daemon::mcp_config(&exe, self.socket.as_deref(), client, self.http);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = run.await;
            this.update(cx, |this, cx| {
                if this.snippet_gen != generation {
                    return;
                }
                this.snippet = match result {
                    Ok(snippet) => Load::Ready(snippet),
                    Err(e) => Load::Failed(e),
                };
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    fn copy_snippet(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Load::Ready((_, text)) = &self.snippet {
            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
            let label = HARNESSES[self.harness_ix].0;
            self.notify(
                NoticeKind::Success,
                format!("Copied the {label} config"),
                window,
                cx,
            );
        }
    }

    pub(crate) fn load_servers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(
            "mcp.servers",
            json!({}),
            |this, v| this.servers = v,
            window,
            cx,
        );
    }

    fn reload_servers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate(
            "mcp.reload",
            json!({}),
            Some("Reloaded mcp.toml".into()),
            |this, window, cx| this.load_servers(window, cx),
            window,
            cx,
        );
    }

    /// Whether something listens on the MCP HTTP address.
    fn probe_endpoint(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (tx, rx) = futures::channel::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("dispatcher-probe".into())
            .spawn(move || {
                let listening = MCP_HTTP_ADDR.parse().is_ok_and(|addr| {
                    std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
                });
                let _ = tx.send(listening);
            });
        if spawned.is_err() {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            let listening = rx.await.ok();
            this.update(cx, |this, cx| {
                this.endpoint_listening = listening;
                cx.notify();
            })
            .ok();
        });
        self.push_task(task);
    }

    // ---- Approvals ---------------------------------------------------------

    pub(crate) fn load_grants(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load::<ListGrantsOutput>(
            "approval.grants",
            json!({}),
            |this, v| {
                this.grants = match v {
                    Load::Ready(out) => Load::Ready(out.grants),
                    Load::Loading => Load::Loading,
                    Load::Unavailable => Load::Unavailable,
                    Load::Failed(e) => Load::Failed(e),
                }
            },
            window,
            cx,
        );
    }

    pub(crate) fn load_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(
            "policy.rules",
            json!({}),
            |this, v| this.rules = v,
            window,
            cx,
        );
    }

    pub(crate) fn remove_rule(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.mutate(
            "policy.remove",
            json!({ "id": id }),
            Some("Rule removed".into()),
            |this, window, cx| this.load_rules(window, cx),
            window,
            cx,
        );
    }

    pub(crate) fn revoke_grant(
        &mut self,
        grant_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mutate(
            "approval.revoke",
            json!({ "grant_id": grant_id }),
            Some("Grant revoked".into()),
            |this, window, cx| this.load_grants(window, cx),
            window,
            cx,
        );
    }

    // ---- Built-in agent ----------------------------------------------------

    pub(crate) fn load_agent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(
            "agent.credential_status",
            json!({}),
            |this, v| this.credentials = v,
            window,
            cx,
        );
        let get = self
            .api
            .call::<AgentConfigOutput>("agent.config", json!({}));
        let task = cx.spawn_in(window, async move |this, cx| {
            if let Ok(out) = get.await {
                this.update_in(cx, |this, window, cx| this.show_config(out, window, cx))
                    .ok();
            }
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
                s.set_selected_index(Some(ui::IndexPath::default().row(ix)), window, cx);
            });
        }
        self.agent_config = Some(out);
        cx.notify();
    }

    fn save_model(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx).value().trim().to_owned();
        let current = self
            .agent_config
            .as_ref()
            .and_then(|c| c.config.model_for(c.config.provider));
        if model.is_empty() || current.as_deref() == Some(model.as_str()) {
            return;
        }
        self.configure(json!({ "model": model }), window, cx);
    }

    fn configure(&mut self, patch: Value, window: &mut Window, cx: &mut Context<Self>) {
        let call = self.api.call::<AgentConfigOutput>("agent.configure", patch);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(out) => this.show_config(out, window, cx),
                Err(e) => {
                    let message = format!(
                        "Cannot change the agent settings: {}",
                        present::error_summary(&e)
                    );
                    this.notify(NoticeKind::Error, message, window, cx);
                }
            })
            .ok();
        });
        self.push_task(task);
    }

    /// Asks for `provider`'s API key in a masked dialog; it goes straight to
    /// `secret.set` and is never shown.
    fn prompt_key(
        &mut self,
        provider: &ProviderCredential,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let location = serde_json::to_value(&provider.secret).unwrap_or(Value::Null);
        let label = provider_label(provider);
        let this = cx.weak_entity();
        let on_save: ui::OnSave = Rc::new(move |key, window, cx| {
            let location = location.clone();
            this.update(cx, |this, cx| this.save_key(location, key, window, cx))
                .ok();
        });
        let hint = format!(
            "Stored in the keychain (service dispatcher:{}, account {}/{}). The agent reads it before {}.",
            provider.secret.workspace_id,
            provider.secret.environment,
            provider.secret.name,
            provider.env_var,
        );
        ui::open_secret_dialog(
            format!("Set {label} API key").into(),
            hint.into(),
            // A fresh input per dialog: no key outlives it or reaches
            // another provider's Save.
            ui::masked_input("API key", window, cx),
            on_save,
            window,
            cx,
        );
    }

    pub(crate) fn save_key(
        &mut self,
        location: Value,
        key: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = key.trim().to_owned();
        if key.is_empty() {
            return;
        }
        let mut input = location;
        input["value"] = Value::String(key);
        self.mutate(
            "secret.set",
            input,
            Some("API key saved to the keychain".into()),
            |this, window, cx| this.load_agent(window, cx),
            window,
            cx,
        );
    }

    pub(crate) fn remove_key(
        &mut self,
        location: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mutate(
            "secret.delete",
            location,
            Some("API key removed from the keychain".into()),
            |this, window, cx| this.load_agent(window, cx),
            window,
            cx,
        );
    }
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What a daemon start / stop / restart did, and whether the app followed.
type ControlOutcome = (Result<String, String>, Option<Result<(), String>>);

/// Runs `what`, then moves the app to `target`, on a thread of its own:
/// closing Settings half-way must not leave the main window on a dead
/// client, so nothing here belongs to the Settings entity. The receiver
/// only reports back.
fn spawn_control(
    exe: &Path,
    socket: Option<&Path>,
    what: Control,
    api: Api,
    target: Option<Target>,
) -> futures::channel::oneshot::Receiver<ControlOutcome> {
    let (tx, rx) = futures::channel::oneshot::channel();
    let run = daemon::control(exe, socket, what);
    let spawned = std::thread::Builder::new()
        .name("dispatcher-daemon-control".into())
        .spawn(move || {
            let outcome = futures::executor::block_on(async move {
                let result = run.await;
                let moved = match (&result, target) {
                    (Ok(_), Some(target)) => Some(api.reconnect(target).await),
                    _ => None,
                };
                (result, moved)
            });
            let _ = tx.send(outcome);
        });
    if let Err(e) = spawned {
        eprintln!("dispatcher: cannot control the daemon: {e}");
    }
    rx
}

fn provider_label(p: &ProviderCredential) -> &'static str {
    match p.provider {
        dispatcher_agent::config::ProviderKind::Anthropic => "Anthropic",
        dispatcher_agent::config::ProviderKind::OpenaiCompat => "OpenAI-compatible",
    }
}

fn source_label(p: &ProviderCredential) -> String {
    match p.source {
        CredentialSourceName::Keychain => "Keychain".to_owned(),
        CredentialSourceName::Environment => format!("Environment ({})", p.env_var),
        CredentialSourceName::AntCli => "`ant auth login`".to_owned(),
        CredentialSourceName::None if p.ready => "None needed (local server)".to_owned(),
        CredentialSourceName::None => "Not set".to_owned(),
    }
}

/// `<config dir>/dispatcher/app.json`.
fn app_config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("dispatcher").join("app.json"))
}

// ---- Rendering -------------------------------------------------------------

/// A label and a value (and optional controls), one line of a group.
fn row(label: impl Into<SharedString>, value: impl IntoElement, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    ui::h_flex()
        .w_full()
        .min_h(px(36.))
        .px_3()
        .py_1p5()
        .gap_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .w(px(150.))
                .flex_none()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(label.into()),
        )
        .child(div().flex_1().min_w_0().text_sm().child(value))
}

/// A bordered box of rows.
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

fn mono(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .font_family(cx.theme().mono_font_family.clone())
        .text_xs()
        .truncate()
        .child(text.into())
}

fn muted(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn heading(text: &'static str, cx: &App) -> gpui::Div {
    div()
        .pt_4()
        .pb_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.to_uppercase())
}

fn dot(on: bool, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div().size(px(7.)).flex_none().rounded_full().bg(if on {
        theme.success
    } else {
        theme.muted_foreground
    })
}

/// A status line for a value still loading or unavailable.
fn load_note<T>(load: &Load<T>, unavailable: &str, cx: &App) -> Option<AnyElement> {
    match load {
        Load::Ready(_) => None,
        Load::Loading => Some(muted("Loading…", cx).into_any_element()),
        Load::Unavailable => Some(muted(unavailable.to_owned(), cx).into_any_element()),
        Load::Failed(e) => Some(
            div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(e.clone())
                .into_any_element(),
        ),
    }
}

impl Settings {
    fn render_nav(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let shown = crate::app::agent_shown(cx);
        let theme = cx.theme();
        ui::v_flex()
            .w(px(200.))
            .flex_none()
            .h_full()
            .py_3()
            .px_2()
            .gap_0p5()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.title_bar)
            .children(
                Section::ALL
                    .into_iter()
                    .filter(|s| *s != Section::Agent || shown)
                    .map(|section| {
                        let active = section == self.section;
                        ui::h_flex()
                            .id(SharedString::from(format!("nav-{}", section.title())))
                            .h(px(30.))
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
                                    .rounded_full()
                                    .when(active, |el| el.bg(rgb(SIGNAL))),
                            )
                            .child(section.title())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.show(section, window, cx)
                            }))
                    }),
            )
    }

    fn render_general(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let build = dispatcher_protocol::BuildInfo::current_for(&dispatcher_protocol::DISPATCHER);
        let backend = match self.api.mode() {
            BackendMode::Daemon => "The daemon",
            BackendMode::Embedded => "An embedded host (in this process)",
        };
        let checking = self.update == UpdateState::Checking;
        let update_line: AnyElement = match &self.update {
            UpdateState::Idle => muted(
                "Dispatcher only checks when you click. The check asks api.github.com for the latest release.",
                cx,
            )
            .into_any_element(),
            UpdateState::Checking => muted("Checking…", cx).into_any_element(),
            UpdateState::Done(Verdict::UpToDate) => muted(
                format!("You're up to date ({}).", env!("CARGO_PKG_VERSION")),
                cx,
            )
            .into_any_element(),
            UpdateState::Done(Verdict::Ahead) => muted(
                "This build is newer than the latest release.",
                cx,
            )
            .into_any_element(),
            UpdateState::Done(Verdict::Available(release)) => {
                let download = release.dmg.clone().unwrap_or_else(|| release.page.clone());
                ui::v_flex()
                    .gap_2()
                    .child(div().text_sm().child(format!(
                        "Dispatcher {} is available.",
                        release.version
                    )))
                    .child(
                        ui::h_flex()
                            .gap_2()
                            .child(mono(update::BREW_UPGRADE, cx))
                            .child(
                                Button::new("copy-brew")
                                    .xsmall()
                                    .ghost()
                                    .label("Copy")
                                    .on_click(|_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            update::BREW_UPGRADE.to_owned(),
                                        ));
                                    }),
                            )
                            .child(
                                Button::new("download-dmg")
                                    .xsmall()
                                    .label(if release.dmg.is_some() {
                                        "Download DMG"
                                    } else {
                                        "Release page"
                                    })
                                    .on_click(move |_, _, cx| cx.open_url(&download)),
                            ),
                    )
                    .into_any_element()
            }
            UpdateState::Failed(e) => div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(format!("Cannot check: {e}"))
                .into_any_element(),
        };
        let config_path = app_config_path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "unknown".into());
        let last = self
            .last_workspace
            .clone()
            .unwrap_or_else(|| "none yet".into());
        vec![
            group(cx)
                .child(row(
                    "Version",
                    div().child(format!("{} ({})", build.version, build.build_id)),
                    cx,
                ))
                .child(row("Actions run in", div().child(backend), cx))
                .child(row(
                    "Updates",
                    ui::v_flex().gap_2().items_start().child(update_line).child(
                        Button::new("check-updates")
                            .small()
                            .label("Check for updates")
                            .disabled(checking)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.check_updates(window, cx)),
                            ),
                    ),
                    cx,
                ))
                .child(row("Last workspace", mono(last, cx), cx))
                .child(row("App settings file", mono(config_path, cx), cx))
                .child(row("Theme", div().child("Dark"), cx))
                .into_any_element(),
        ]
    }

    fn render_daemon(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = vec![
            muted(
                "One background process serves the app, the CLI and MCP clients, so approvals, \
             sends and jobs are shared between them.",
                cx,
            )
            .into_any_element(),
        ];
        if self.dispatch.is_none() {
            out.push(
                muted(
                    "No `dispatch` binary was found next to the app or on PATH, so the daemon \
                     can't be managed from here.",
                    cx,
                )
                .into_any_element(),
            );
            return out;
        }
        if let Some(note) = load_note(&self.daemon, "", cx) {
            out.push(note);
        }
        let busy = self.daemon_busy;
        let info = self.daemon.ready().cloned();
        let running = info.as_ref().is_some_and(|i| i.running);
        if let Some(info) = &info
            && info.running
            && info.outdated()
        {
            let theme = cx.theme();
            out.push(
                ui::h_flex()
                    .p_3()
                    .gap_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.warning)
                    .child(div().flex_1().text_sm().child(
                        "The daemon runs an older build than this app. Restart it to finish \
                         updating (running jobs are cancelled).",
                    ))
                    .child(
                        Button::new("restart-update")
                            .small()
                            .primary()
                            .label("Restart to finish updating")
                            .disabled(busy.is_some())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.control_daemon(Control::Restart, window, cx)
                            })),
                    )
                    .into_any_element(),
            );
        }
        let status: AnyElement = match (&info, busy) {
            (_, Some(what)) => muted(what.progress(), cx).into_any_element(),
            (Some(info), None) => ui::h_flex()
                .gap_2()
                .child(dot(info.running, cx))
                .child(match &info.server {
                    Some(server) if info.running => format!("Running (pid {})", server.pid),
                    _ => "Stopped".to_owned(),
                })
                .into_any_element(),
            (None, None) => muted("…", cx).into_any_element(),
        };
        let mut rows = group(cx).child(row("Status", status, cx));
        if let Some(info) = info.as_ref().filter(|i| i.running) {
            let exe = info
                .server
                .as_ref()
                .and_then(|s| s.exe.as_ref())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "unknown".into());
            rows = rows
                .child(row(
                    "Version",
                    div().child(info.build_label().unwrap_or_default()),
                    cx,
                ))
                .child(row("Executable", mono(exe, cx), cx))
                .child(row(
                    "Uptime",
                    div().child(model::uptime(info.uptime_ms)),
                    cx,
                ))
                .child(row(
                    "Clients",
                    div().child(format!("{} connected", info.clients)),
                    cx,
                ))
                .child(row(
                    "Workspaces",
                    div().child(
                        info.open_workspaces
                            .map_or_else(|| "unknown".to_owned(), |n| format!("{n} open")),
                    ),
                    cx,
                ))
                .child(row(
                    "Jobs",
                    div().child(format!("{} running", info.jobs_running)),
                    cx,
                ));
        }
        if let Some(info) = &info {
            if let Some(socket) = &info.socket {
                rows = rows.child(row("Socket", mono(socket.display().to_string(), cx), cx));
            }
            if let Some(log) = info.log.clone() {
                let shown = log.display().to_string();
                rows = rows.child(row(
                    "Logs",
                    ui::h_flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(mono(shown, cx)))
                        .child(
                            Button::new("reveal-log")
                                .xsmall()
                                .ghost()
                                .label("Reveal")
                                .on_click(move |_, _, cx| reveal(&log, cx)),
                        ),
                    cx,
                ));
            }
        }
        let mode = match self.api.mode() {
            BackendMode::Daemon => "This app uses the daemon.".to_owned(),
            BackendMode::Embedded => format!(
                "This app runs actions in-process ({}).",
                self.api.note().trim_start_matches("embedded: ")
            ),
        };
        let offer_daemon = self.follow_daemon
            && self.api.mode() == BackendMode::Embedded
            && info.as_ref().is_some_and(|i| i.running);
        rows = rows.child(row(
            "This app",
            ui::h_flex()
                .gap_3()
                .child(div().flex_1().min_w_0().child(mode))
                .when(offer_daemon, |el| {
                    el.child(
                        Button::new("use-daemon")
                            .xsmall()
                            .label("Use daemon")
                            .tooltip("A daemon is running again; move this app onto it")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.use_daemon(window, cx)),
                            ),
                    )
                }),
            cx,
        ));
        out.push(rows.into_any_element());
        out.push(
            ui::h_flex()
                .gap_2()
                .pt_1()
                .child(
                    Button::new("daemon-start")
                        .small()
                        .label("Start")
                        .disabled(running || busy.is_some())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.control_daemon(Control::Start, window, cx)
                        })),
                )
                .child(
                    Button::new("daemon-stop")
                        .small()
                        .when(self.armed == Some(Control::Stop), |b| b.danger())
                        .label(if self.armed == Some(Control::Stop) {
                            "Stop and cancel jobs"
                        } else {
                            "Stop"
                        })
                        .disabled(!running || busy.is_some())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.control_daemon(Control::Stop, window, cx)
                        })),
                )
                .child(
                    Button::new("daemon-restart")
                        .small()
                        .when(self.armed == Some(Control::Restart), |b| b.danger())
                        .label(if self.armed == Some(Control::Restart) {
                            "Restart and cancel jobs"
                        } else {
                            "Restart"
                        })
                        .disabled(!running || busy.is_some())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.control_daemon(Control::Restart, window, cx)
                        })),
                )
                .child(div().flex_1())
                .child(
                    Button::new("daemon-refresh")
                        .small()
                        .ghost()
                        .label("Refresh")
                        .on_click(cx.listener(|this, _, window, cx| this.load_daemon(window, cx))),
                )
                .into_any_element(),
        );
        out
    }

    fn render_browser(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out =
            vec![muted(
            "The extension lets Dispatcher capture requests, sync cookies and send from inside \
             your browser. It talks to the daemon through a small native-messaging host.",
            cx,
        )
        .into_any_element()];

        // Connection.
        let connection: AnyElement = match &self.browser {
            Load::Ready(status) => {
                let text = if status.connected {
                    let peer = status
                        .peers
                        .first()
                        .map(|p| format!(" (extension {})", p.version))
                        .unwrap_or_default();
                    format!("Connected{peer}")
                } else {
                    status
                        .hint
                        .as_deref()
                        .map_or_else(|| "Not connected".to_owned(), capitalize)
                };
                ui::h_flex()
                    .gap_2()
                    .child(dot(status.connected, cx))
                    .child(div().flex_1().min_w_0().child(text))
                    .into_any_element()
            }
            other => load_note(other, "This backend has no browser bridge.", cx)
                .unwrap_or_else(|| div().into_any_element()),
        };
        let store = Button::new("web-store")
            .xsmall()
            .ghost()
            .label(if WEB_STORE_URL.is_some() {
                "Chrome Web Store"
            } else {
                "Chrome Web Store (soon)"
            })
            .disabled(WEB_STORE_URL.is_none())
            .on_click(|_, _, cx| {
                if let Some(url) = WEB_STORE_URL {
                    cx.open_url(url);
                }
            });
        out.push(
            group(cx)
                .child(row("Extension", connection, cx))
                .child(row("Get it", ui::h_flex().child(store), cx))
                .into_any_element(),
        );

        // Native host per browser.
        out.push(heading("Native host", cx).into_any_element());
        if let Some(note) = load_note(&self.host, "This backend can't manage the native host.", cx)
        {
            out.push(note);
        }
        if let Some(host) = self.host.ready().cloned() {
            let busy = self.host_busy;
            if !host.supported {
                out.push(
                    muted(
                        "This platform isn't supported yet (macOS and Linux are).",
                        cx,
                    )
                    .into_any_element(),
                );
            } else {
                let mut rows = group(cx);
                for b in &host.browsers {
                    let name = b.browser.clone();
                    let theme = cx.theme();
                    let state = div()
                        .text_sm()
                        .when(b.needs_repair, |el| el.text_color(theme.warning))
                        .when(!b.installed, |el| el.text_color(theme.muted_foreground))
                        .child(b.state());
                    let mut actions = ui::h_flex().gap_1();
                    if host.can_install && (b.detected || b.installed) {
                        let install_name = name.clone();
                        actions = actions.child(
                            Button::new(SharedString::from(format!("install-{name}")))
                                .xsmall()
                                .label(match (b.installed, b.needs_repair) {
                                    (true, true) => "Repair",
                                    (true, false) => "Reinstall",
                                    _ => "Install",
                                })
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.host_action(true, vec![install_name.clone()], window, cx)
                                })),
                        );
                    }
                    if b.installed {
                        let remove_name = name.clone();
                        actions = actions.child(
                            Button::new(SharedString::from(format!("uninstall-{name}")))
                                .xsmall()
                                .ghost()
                                .label("Uninstall")
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.host_action(false, vec![remove_name.clone()], window, cx)
                                })),
                        );
                    }
                    let problem = b.problem.clone();
                    rows = rows.child(row(
                        b.label.clone(),
                        ui::h_flex()
                            .gap_3()
                            .child(
                                ui::v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(state)
                                    .children(problem.map(|p| muted(p, cx).text_xs())),
                            )
                            .child(actions),
                        cx,
                    ));
                }
                if let Some(exe) = host.wrapper_exe.clone().or(host.dispatch_exe.clone()) {
                    rows = rows.child(row("Runs", mono(exe, cx), cx));
                }
                out.push(rows.into_any_element());
                if let Some(problem) = host.install_problem.clone() {
                    out.push(
                        div()
                            .text_sm()
                            .text_color(cx.theme().warning)
                            .child(problem)
                            .into_any_element(),
                    );
                } else if !host.can_install {
                    out.push(
                        muted(
                            "This backend doesn't know which `dispatch` to install; run \
                             `dispatch browser install` in a terminal.",
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }

        // Site access.
        out.push(heading("Site access", cx).into_any_element());
        if let Some(note) = load_note(&self.domains, "This backend has no browser bridge.", cx) {
            out.push(note);
        }
        if let Some(domains) = self.domains.ready().cloned() {
            let entries: Vec<_> = domains
                .domains
                .iter()
                .filter(|d| !d.grants().is_empty())
                .cloned()
                .collect();
            if entries.is_empty() {
                out.push(
                    muted(
                        "No site has browser access. Allow it per site from the extension's \
                         popup or with `dispatch browser cookies|in-page|agents allow`.",
                        cx,
                    )
                    .into_any_element(),
                );
            } else {
                let mut rows = group(cx);
                for entry in entries {
                    let chips = entry.grants().into_iter().map(|grant| {
                        let domain = entry.domain.clone();
                        Button::new(SharedString::from(format!(
                            "revoke-{}-{}",
                            entry.domain, grant.revoke
                        )))
                        .xsmall()
                        .ghost()
                        .label(format!("{}  ✕", grant.label))
                        .tooltip(format!("Revoke {} for {}", grant.label, entry.domain))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.revoke_domain(grant.revoke, domain.clone(), window, cx)
                            },
                        ))
                    });
                    rows = rows.child(row(
                        entry.domain.clone(),
                        ui::h_flex().gap_1().flex_wrap().children(chips),
                        cx,
                    ));
                }
                out.push(rows.into_any_element());
            }
        }
        out
    }

    fn render_mcp(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = vec![
            muted(
                "Connect your own coding agent (Claude Code, Codex, Grok Build, Cursor, …) to \
             Dispatcher over MCP. It gets the same actions as the app, and its writes wait for \
             your approval here.",
                cx,
            )
            .into_any_element(),
        ];
        let http = self.http;
        let reveal = self.reveal;
        let snippet: AnyElement = match &self.snippet {
            Load::Ready((hint, text)) => {
                let shown = if reveal {
                    text.clone()
                } else {
                    model::mask_bearer(text)
                };
                let theme = cx.theme();
                ui::v_flex()
                    .gap_2()
                    .children(hint.clone().map(|h| muted(h, cx).text_xs()))
                    .child(
                        div()
                            .id("mcp-snippet")
                            .p_3()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.secondary)
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .whitespace_normal()
                            .child(shown),
                    )
                    .into_any_element()
            }
            other => load_note(
                other,
                "No `dispatch` binary found to render the config.",
                cx,
            )
            .unwrap_or_else(|| div().into_any_element()),
        };
        let has_token =
            http && matches!(&self.snippet, Load::Ready((_, t)) if t.contains("Bearer "));
        out.push(
            group(cx)
                .child(row(
                    "Your agent",
                    ui::h_flex()
                        .gap_3()
                        .child(div().w(px(180.)).child(Select::new(&self.harness).small()))
                        .child(
                            Checkbox::new("mcp-http")
                                .label("HTTP (daemon endpoint)")
                                .checked(http)
                                .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                    this.http = *checked;
                                    this.load_snippet(window, cx);
                                })),
                        ),
                    cx,
                ))
                .child(
                    ui::v_flex().p_3().gap_2().child(snippet).child(
                        ui::h_flex()
                            .gap_2()
                            .child(
                                Button::new("copy-snippet")
                                    .small()
                                    .primary()
                                    .label(if has_token {
                                        "Copy (includes token)"
                                    } else {
                                        "Copy"
                                    })
                                    .disabled(self.snippet.ready().is_none())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.copy_snippet(window, cx)
                                    })),
                            )
                            .when(has_token, |el| {
                                el.child(
                                    Button::new("reveal-token")
                                        .small()
                                        .ghost()
                                        .label(if reveal { "Hide token" } else { "Show token" })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.reveal = !this.reveal;
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
                )
                .into_any_element(),
        );
        let endpoint = format!("http://{MCP_HTTP_ADDR}/mcp");
        let listening = match self.endpoint_listening {
            Some(true) => "listening",
            Some(false) => "not running; start it with `dispatch daemon run --mcp-http`",
            None => "checking…",
        };
        out.push(heading("HTTP endpoint", cx).into_any_element());
        out.push(
            group(cx)
                .child(row(
                    "Endpoint",
                    ui::h_flex()
                        .gap_2()
                        .child(dot(self.endpoint_listening == Some(true), cx))
                        .child(mono(endpoint, cx))
                        .child(muted(listening, cx).text_xs()),
                    cx,
                ))
                .child(row(
                    "Token",
                    muted(
                        "Kept in mcp-token next to the daemon socket. It appears in the HTTP \
                         snippet, masked until you click Show token.",
                        cx,
                    ),
                    cx,
                ))
                .into_any_element(),
        );

        out.push(heading("External MCP servers", cx).into_any_element());
        out.push(
            muted(
                "Servers from mcp.toml whose tools Dispatcher imports as mcp.<server>.<tool> actions.",
                cx,
            )
            .into_any_element(),
        );
        if let Some(note) = load_note(
            &self.servers,
            "External servers run in the daemon; start it to use them.",
            cx,
        ) {
            out.push(note);
        }
        if let Some(servers) = self.servers.ready().cloned() {
            let mut rows = group(cx);
            if servers.servers.is_empty() {
                rows = rows.child(row(
                    "Servers",
                    muted("None configured. Add one with `dispatch mcp add`.", cx),
                    cx,
                ));
            }
            for server in &servers.servers {
                let theme = cx.theme();
                let color = match server.status.as_str() {
                    "ready" => theme.success,
                    "failed" => theme.danger,
                    _ => theme.muted_foreground,
                };
                let detail = match (&server.error, server.status.as_str()) {
                    (Some(e), _) => format!("{}: {e}", server.status),
                    (None, "ready") => format!("ready, {} tools", server.tool_count),
                    (None, s) => s.to_owned(),
                };
                rows = rows.child(row(
                    server.name.clone(),
                    ui::h_flex()
                        .gap_2()
                        .child(div().size(px(7.)).flex_none().rounded_full().bg(color))
                        .child(div().flex_1().min_w_0().truncate().child(detail))
                        .children(server.kind.clone().map(|k| muted(k, cx).text_xs())),
                    cx,
                ));
            }
            if let Some(path) = servers.config_path.clone() {
                rows = rows.child(row("Config", mono(path, cx), cx));
            }
            out.push(rows.into_any_element());
            out.push(
                ui::h_flex()
                    .pt_1()
                    .child(Button::new("mcp-reload").small().label("Reload").on_click(
                        cx.listener(|this, _, window, cx| this.reload_servers(window, cx)),
                    ))
                    .into_any_element(),
            );
        }
        out
    }

    fn render_approvals(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out = vec![muted(
            "Agents and MCP clients are asked before they act, unless a rule allows it. The first \
             matching rule decides; a workspace's dispatcher.policy.toml can only make a \
             decision stricter. Add rules with `dispatch approvals rules add`, try them with \
             `dispatch approvals rules test`.",
            cx,
        )
        .into_any_element()];
        out.push(heading("Rules", cx).into_any_element());
        if let Some(note) = load_note(&self.rules, "This backend has no approval rules.", cx) {
            out.push(note);
        }
        if let Some(rules) = self.rules.ready().cloned() {
            if let Some(path) = rules.path.clone() {
                let file = PathBuf::from(&path);
                out.push(
                    ui::h_flex()
                        .gap_3()
                        .child(div().flex_1().min_w_0().child(mono(path, cx)))
                        .child(
                            Button::new("reveal-policy")
                                .xsmall()
                                .label("Show file")
                                .on_click(move |_, _, cx| reveal(&file, cx)),
                        )
                        .into_any_element(),
                );
            }
            if let Some(e) = rules.error.clone() {
                out.push(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(format!(
                            "policy.toml is refused (its previous rules apply): {e}"
                        ))
                        .into_any_element(),
                );
            }
            let mut rows = group(cx);
            for rule in rules.rules {
                let removable = rule.source == RuleSource::User;
                let id = rule.id.clone();
                let mut what = format!("{}  {}", rule.decision, rule.when);
                if !rule.definition.allow_session {
                    what.push_str(", ask every time");
                }
                if !rule.effective {
                    what.push_str("  (no effect: a workspace can't allow)");
                }
                let mut value = ui::h_flex()
                    .gap_3()
                    .child(div().flex_1().min_w_0().child(mono(what, cx)));
                if removable {
                    value = value.child(
                        Button::new(SharedString::from(format!("remove-rule-{id}")))
                            .xsmall()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_rule(id.clone(), window, cx)
                            })),
                    );
                }
                rows = rows.child(row(rule.rule, value, cx));
            }
            out.push(rows.into_any_element());
        }
        out.push(heading("Allowed for this session", cx).into_any_element());
        out.push(
            muted(
                "\"Allow for session\" lets that agent or MCP client do it again without asking, \
                 until the daemon restarts. For requests it covers one host and environment, and \
                 reads or writes only.",
                cx,
            )
            .into_any_element(),
        );
        if let Some(note) = load_note(&self.grants, "This backend has no approvals.", cx) {
            out.push(note);
        }
        if let Some(grants) = self.grants.ready().cloned() {
            if grants.is_empty() {
                out.push(muted("No standing grants.", cx).into_any_element());
            } else {
                let mut rows = group(cx);
                for grant in grants {
                    let id = grant.grant_id.clone();
                    let what = match &grant.scope {
                        Some(scope) => format!("{}: {scope}", grant.action),
                        None => format!("{} (any input)", grant.action),
                    };
                    rows = rows.child(row(
                        model::caller_label(&grant.caller),
                        ui::h_flex()
                            .gap_3()
                            .child(div().flex_1().min_w_0().child(mono(what, cx)))
                            .child(
                                Button::new(SharedString::from(format!("revoke-{id}")))
                                    .xsmall()
                                    .label("Revoke")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.revoke_grant(id.clone(), window, cx)
                                    })),
                            ),
                        cx,
                    ));
                }
                out.push(rows.into_any_element());
            }
        }
        out
    }

    fn render_advanced(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let shown = crate::app::agent_shown(cx);
        vec![
            muted(
                "Parked features: off by default, because Dispatcher is the API tool your own \
                 coding agent uses, not another agent.",
                cx,
            )
            .into_any_element(),
            group(cx)
                .child(row(
                    "Built-in agent",
                    ui::v_flex()
                        .gap_1()
                        .items_start()
                        .child(
                            Checkbox::new("show-agent")
                                .label("Show built-in agent")
                                .checked(shown)
                                .on_click(cx.listener(|this, checked: &bool, window, cx| {
                                    this.set_show_agent(*checked, window, cx)
                                })),
                        )
                        .child(muted(
                            "The agent panel (⌘I), its toolbar button and its settings. It needs \
                             a provider API key.",
                            cx,
                        )),
                    cx,
                ))
                .into_any_element(),
        ]
    }

    /// Settings → Advanced → "Show built-in agent": remembered in app.json
    /// and applied to every window through the `ShowAgent` global.
    pub(crate) fn set_show_agent(
        &mut self,
        show: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.persist {
            crate::config::remember_show_agent(show);
        }
        cx.set_global(crate::app::ShowAgent(show));
        if !show && self.section == Section::Agent {
            self.show(Section::Advanced, window, cx);
        }
        cx.notify();
    }

    fn render_agent(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut out =
            vec![muted(
            "Optional. Dispatcher doesn't need it; most people connect their own agent instead \
             (Use with your agent). It needs a provider key, which is never shown here.",
            cx,
        )
        .into_any_element()];
        if let Some(note) = load_note(&self.credentials, "This backend has no built-in agent.", cx)
        {
            out.push(note);
        }
        if let Some(creds) = self.credentials.ready().cloned() {
            let mut rows = group(cx);
            for provider in creds.providers.clone() {
                let label = provider_label(&provider);
                let source = source_label(&provider);
                let location = serde_json::to_value(&provider.secret).unwrap_or(Value::Null);
                let keychain = provider.source == CredentialSourceName::Keychain;
                let set_provider = provider.clone();
                let name = provider.secret.name.clone();
                let title = if provider.configured {
                    format!("{label} (default)")
                } else {
                    label.to_owned()
                };
                rows = rows.child(row(
                    title,
                    ui::h_flex()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(source))
                        .child(
                            Button::new(SharedString::from(format!("set-key-{name}")))
                                .xsmall()
                                .label(if keychain {
                                    "Replace key…"
                                } else {
                                    "Set key…"
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.prompt_key(&set_provider, window, cx)
                                })),
                        )
                        .when(keychain, |el| {
                            el.child(
                                Button::new(SharedString::from(format!("remove-key-{name}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Remove")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.remove_key(location.clone(), window, cx)
                                    })),
                            )
                        }),
                    cx,
                ));
            }
            rows = rows.child(row(
                "Model",
                ui::h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.model).small()))
                    .child(div().w(px(110.)).child(Select::new(&self.effort).small())),
                cx,
            ));
            out.push(rows.into_any_element());
        }
        out
    }
}

/// Shows `path` in the file manager.
fn reveal(path: &Path, cx: &mut App) {
    if path.exists() {
        cx.reveal_path(path);
    } else if let Some(dir) = path.parent() {
        cx.open_with_system(dir);
    }
}

impl Focusable for Settings {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let section = self.section;
        let body = match section {
            Section::General => self.render_general(cx),
            Section::Daemon => self.render_daemon(cx),
            Section::Browser => self.render_browser(cx),
            Section::Mcp => self.render_mcp(cx),
            Section::Approvals => self.render_approvals(cx),
            Section::Advanced => self.render_advanced(cx),
            Section::Agent => self.render_agent(cx),
        };
        let nav = self.render_nav(cx).into_any_element();
        let theme = cx.theme();
        ui::h_flex()
            .id("settings")
            .key_context(SETTINGS_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(nav)
            .child(
                div()
                    .id("settings-content")
                    .flex_1()
                    .h_full()
                    .overflow_y_scroll()
                    .child(
                        ui::v_flex()
                            .max_w(px(680.))
                            .px_8()
                            .py_6()
                            .gap_3()
                            .child(div().text_xl().pb_1().child(section.title()))
                            .children(body),
                    ),
            )
    }
}

#[cfg(test)]
mod tests;
