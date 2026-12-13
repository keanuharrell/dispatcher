//! Dispatcher desktop app.

mod actions;
mod agent_panel;
mod api;
mod app;
mod approvals;
mod browser_status;
mod config;
mod environments;
mod expect_rows;
mod palette;
mod present;
mod request_editor;
mod response_viewer;
mod settings;
mod sidebar;
mod transcript;
mod ui;

fn main() {
    app::run();
}
