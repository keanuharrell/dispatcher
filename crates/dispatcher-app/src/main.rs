//! Dispatcher desktop app.

mod actions;
mod api;
mod app;
mod config;
mod palette;
mod present;
mod request_editor;
mod response_viewer;
mod sidebar;
mod ui;

fn main() {
    app::run();
}
