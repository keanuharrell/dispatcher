//! Dispatcher desktop app.

mod actions;
mod app;
mod model;
mod request_editor;
mod response_viewer;
mod sidebar;
mod ui;

fn main() {
    app::run();
}
