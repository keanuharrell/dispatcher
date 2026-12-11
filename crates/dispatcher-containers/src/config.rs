//! `containers.toml`: the user's engine overrides (ARCHITECTURE.md §8e).
//!
//! ```toml
//! default = "orbstack"        # engine used when an action names none
//! discover = true             # also probe DOCKER_HOST, contexts and sockets
//!
//! [engines.builder]
//! host = "tcp://10.0.0.5:2375"
//! kind = "docker"             # optional: docker | podman
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Overrides the config path (tests, several setups side by side).
pub const CONFIG_ENV: &str = "DISPATCHER_CONTAINERS_CONFIG";

/// The engine family, which only changes labels and hints: both speak the
/// Docker Engine API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    Docker,
    Podman,
}

/// One `[engines.<name>]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    /// `unix:///path`, a bare socket path, `tcp://`, `http://` or `npipe://`.
    pub host: String,
    #[serde(default)]
    pub kind: Option<EngineKind>,
}

/// The parsed file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainersConfig {
    /// The engine an action without `engine` uses.
    #[serde(default)]
    pub default: Option<String>,
    /// Probe `DOCKER_HOST`, Docker contexts and well-known sockets (default
    /// `true`). With `false`, only `[engines]` exist.
    #[serde(default = "yes")]
    pub discover: bool,
    /// Extra or overriding engines, by name.
    #[serde(default)]
    pub engines: BTreeMap<String, EngineConfig>,
}

fn yes() -> bool {
    true
}

impl Default for ContainersConfig {
    fn default() -> Self {
        Self {
            default: None,
            discover: true,
            engines: BTreeMap::new(),
        }
    }
}

/// `$DISPATCHER_CONTAINERS_CONFIG`, else
/// `<config dir>/dispatcher/containers.toml`.
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CONFIG_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    dirs::config_dir().map(|d| d.join("dispatcher").join("containers.toml"))
}

/// Reads `path`. A missing file is the default config; a file that can't
/// be read or parsed is an error message (the caller logs it and uses the
/// default).
pub fn load(path: &Path) -> Result<ContainersConfig, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ContainersConfig::default());
        }
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    toml::from_str(&text).map_err(|e| format!("invalid {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("containers.toml");
        assert_eq!(load(&path).unwrap(), ContainersConfig::default());

        std::fs::write(
            &path,
            "default = \"b\"\ndiscover = false\n[engines.b]\nhost = \"tcp://h:1\"\nkind = \"podman\"\n",
        )
        .unwrap();
        let config = load(&path).unwrap();
        assert_eq!(config.default.as_deref(), Some("b"));
        assert!(!config.discover);
        assert_eq!(config.engines["b"].kind, Some(EngineKind::Podman));

        std::fs::write(&path, "[engines.b]\nhost = 1\n").unwrap();
        assert!(load(&path).unwrap_err().contains("invalid"));
        std::fs::write(&path, "unknown = 1\n").unwrap();
        assert!(load(&path).is_err());
    }
}
