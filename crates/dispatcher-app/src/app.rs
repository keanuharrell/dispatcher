//! The root entity, window setup and action handlers.

use std::time::Duration;

use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, ParentElement as _, QuitMode, Render, Styled as _, TaskExt as _, TitlebarOptions,
    Window, WindowBounds, WindowOptions, px, size,
};

use crate::{
    actions::{self, APP_CONTEXT, FocusUrl, OpenCommandPalette, SendRequest, ToggleSidebar},
    model::{self, Node},
    request_editor::RequestEditor,
    response_viewer::ResponseViewer,
    sidebar::{Sidebar, SidebarEvent},
    ui::{self, ActiveTheme as _},
};

/// How long the fake transport takes to "answer", to exercise the async path.
pub const FAKE_LATENCY: Duration = Duration::from_millis(300);

/// Starts the app and opens the main window. Returns when the app quits.
pub fn run() {
    gpui_platform::application()
        .with_assets(ui::assets())
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            init(cx);
            open_main_window(cx);
        });
}

/// Registers the widget library, theme and keymap.
pub fn init(cx: &mut App) {
    ui::init(cx);
    actions::bind_keys(cx);
}

fn open_main_window(cx: &mut App) {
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
        let app = cx.new(|cx| DispatcherApp::new(window, cx));
        let focus = app.read(cx).focus_handle.clone();
        focus.focus(window, cx);
        ui::root(app, window, cx)
    })
    .detach_and_log_err(cx);
}

pub struct DispatcherApp {
    focus_handle: FocusHandle,
    workspace: Vec<Node>,
    pub(crate) sidebar: Entity<Sidebar>,
    pub(crate) request_editor: Entity<RequestEditor>,
    pub(crate) response_viewer: Entity<ResponseViewer>,
    sidebar_visible: bool,
}

impl DispatcherApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace = model::fake_workspace();
        let sidebar = cx.new(|cx| Sidebar::new("Acme API", &workspace, cx));
        let request_editor = cx.new(|cx| RequestEditor::new(window, cx));
        let response_viewer = cx.new(|cx| ResponseViewer::new(window, cx));
        cx.subscribe_in(&sidebar, window, Self::on_sidebar_event)
            .detach();

        let this = Self {
            focus_handle: cx.focus_handle(),
            workspace,
            sidebar,
            request_editor,
            response_viewer,
            sidebar_visible: true,
        };
        // Start with the first request open rather than an empty editor.
        if let Some(first) = model::requests(&this.workspace).first() {
            let id = first.id.clone();
            this.sidebar.update(cx, |s, cx| s.select(&id, cx));
        }
        this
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
        }
    }

    pub fn open_request(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(request) = model::find_request(&self.workspace, id) {
            self.request_editor
                .update(cx, |editor, cx| editor.load(request, window, cx));
        }
    }

    fn send_request(&mut self, _: &SendRequest, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.request_editor.read(cx).draft(cx);
        let viewer = self.response_viewer.clone();
        viewer.update(cx, |v, cx| v.set_loading(cx));
        let timer = cx.background_executor().timer(FAKE_LATENCY);
        cx.spawn_in(window, async move |_, cx| {
            timer.await;
            let response = model::fake_response(&draft);
            viewer.update_in(cx, |v, window, cx| v.set_response(response, window, cx))
        })
        .detach_and_log_err(cx);
    }

    fn toggle_sidebar(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_visible = !self.sidebar_visible;
        cx.notify();
    }

    fn focus_url(&mut self, _: &FocusUrl, window: &mut Window, cx: &mut Context<Self>) {
        let handle = self.request_editor.read(cx).url_focus_handle(cx);
        handle.focus(window, cx);
    }

    fn open_command_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Placeholder until the real palette (ARCHITECTURE.md §7) lands.
        ui::notify(window, "The command palette is coming soon.", cx);
    }
}

impl Focusable for DispatcherApp {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DispatcherApp {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        ui::v_flex()
            .id("dispatcher-app")
            .key_context(APP_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::send_request))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(Self::focus_url))
            .on_action(cx.listener(Self::open_command_palette))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(
                ui::h_resizable("main")
                    .child(
                        ui::resizable_panel()
                            .visible(self.sidebar_visible)
                            .size(px(260.))
                            .size_range(px(180.)..px(480.))
                            .child(self.sidebar.clone()),
                    )
                    .child(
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
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::{model::Method, response_viewer::ResponseState};

    fn open_app(cx: &mut TestAppContext) -> (Entity<DispatcherApp>, &mut VisualTestContext) {
        cx.update(init);
        let (app, cx) = cx.add_window_view(DispatcherApp::new);
        cx.run_until_parked();
        (app, cx)
    }

    #[gpui::test]
    fn opens_the_first_request(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        let draft = app.read_with(cx, |app, cx| app.request_editor.read(cx).draft(cx));
        assert_eq!(draft.id, "users.list");
        assert_eq!(draft.method, Method::Get);
        assert_eq!(draft.query.len(), 2);
    }

    #[gpui::test]
    fn selecting_a_request_loads_it_into_the_editor(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        let sidebar = app.read_with(cx, |app, _| app.sidebar.clone());
        sidebar.update(cx, |s, cx| s.select("users.create", cx));
        cx.run_until_parked();

        let selected = sidebar.read_with(cx, |s, _| s.selected().cloned());
        assert_eq!(selected.as_deref(), Some("users.create"));
        let draft = app.read_with(cx, |app, cx| app.request_editor.read(cx).draft(cx));
        assert_eq!(draft.method, Method::Post);
        assert_eq!(draft.url, "{{base_url}}/v1/users");
        assert!(draft.body.contains("Ada Lovelace"));
        assert!(draft.headers.iter().any(|h| h.key == "Content-Type"));
    }

    #[gpui::test]
    fn send_request_fills_the_response_after_the_delay(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        let viewer = app.read_with(cx, |app, _| app.response_viewer.clone());
        app.update_in(cx, |app, window, cx| {
            app.send_request(&SendRequest, window, cx);
        });
        cx.run_until_parked();
        let state = viewer.read_with(cx, |v, _| v.state().clone());
        assert_eq!(state, ResponseState::Loading);

        cx.executor().advance_clock(FAKE_LATENCY);
        cx.run_until_parked();
        let state = viewer.read_with(cx, |v, _| v.state().clone());
        let ResponseState::Ready(response) = state else {
            panic!("expected a response, got {state:?}");
        };
        assert_eq!(response.status, 200);
        assert!(response.body.contains("/v1/users"));
    }

    #[gpui::test]
    fn toggle_sidebar_flips_visibility(cx: &mut TestAppContext) {
        let (app, cx) = open_app(cx);
        app.update_in(cx, |app, window, cx| {
            app.toggle_sidebar(&ToggleSidebar, window, cx);
        });
        assert!(!app.read_with(cx, |app, _| app.sidebar_visible));
    }
}
