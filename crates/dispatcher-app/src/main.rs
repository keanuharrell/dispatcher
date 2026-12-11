//! Dispatcher desktop app.

mod actions;
mod agent_panel;
mod api;
mod app;
mod approvals;
mod browser_status;
mod config;
mod containers_panel;
mod palette;
mod playground;
mod playground_model;
mod present;
mod request_editor;
mod response_viewer;
mod sidebar;
mod transcript;
mod ui;

fn main() {
    app::run();
}
