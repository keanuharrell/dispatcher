//! Dispatcher desktop app.

mod actions;
mod agent_panel;
mod api;
mod app;
mod approvals;
mod config;
mod containers_panel;
mod palette;
mod present;
mod request_editor;
mod response_viewer;
mod sidebar;
mod transcript;
mod ui;

fn main() {
    app::run();
}
