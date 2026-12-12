//! A small app config file: `<config dir>/dispatcher/app.json`. It
//! remembers the last opened workspace, whether the parked built-in agent
//! is shown (Settings → Advanced) and where the agent panel was left.
//! Failures are ignored: losing this file costs one "Open Workspace…".

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_workspace: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    agent_panel_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_session: Option<String>,
    /// Settings → Advanced → "Show built-in agent" (off by default; the
    /// agent is parked, ARCHITECTURE.md §14).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    show_agent: bool,
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("dispatcher").join("app.json"))
}

fn load() -> AppConfig {
    config_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn update(change: impl FnOnce(&mut AppConfig)) {
    let Some(path) = config_path() else { return };
    let mut config = load();
    change(&mut config);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| {
            let json = serde_json::to_vec_pretty(&config).map_err(std::io::Error::other)?;
            std::fs::write(&path, json)
        });
    if let Err(e) = written {
        eprintln!("dispatcher: cannot write {}: {e}", path.display());
    }
}

/// The last workspace opened, if it still exists.
pub fn last_workspace() -> Option<PathBuf> {
    load().last_workspace.filter(|path| path.exists())
}

pub fn remember_workspace(root: &Path) {
    update(|config| config.last_workspace = Some(root.to_owned()));
}

/// Whether the agent panel was open, and the session it showed.
pub fn agent_panel() -> (bool, Option<String>) {
    let config = load();
    (config.agent_panel_open, config.agent_session)
}

pub fn remember_agent_panel(open: bool, session: Option<String>) {
    update(|config| {
        config.agent_panel_open = open;
        config.agent_session = session;
    });
}

/// Whether the built-in agent is shown (Settings → Advanced).
pub fn show_agent() -> bool {
    load().show_agent
}

pub fn remember_show_agent(show: bool) {
    update(|config| config.show_agent = show);
}
