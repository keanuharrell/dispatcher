//! A small app config file: `<config dir>/dispatcher/app.json`. It only
//! remembers the last opened workspace. Failures are ignored: losing this
//! file costs one "Open Workspace…".

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct AppConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_workspace: Option<PathBuf>,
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

/// The last workspace opened, if it still exists.
pub fn last_workspace() -> Option<PathBuf> {
    load().last_workspace.filter(|path| path.exists())
}

pub fn remember_workspace(root: &Path) {
    let Some(path) = config_path() else { return };
    let mut config = load();
    config.last_workspace = Some(root.to_owned());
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
