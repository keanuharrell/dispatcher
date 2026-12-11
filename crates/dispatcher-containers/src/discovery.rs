//! Finding the engines on this machine (ARCHITECTURE.md §8c, "Engines and
//! discovery"). Pure file-system work: nothing here connects.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::{ContainersConfig, EngineKind};

/// Where an engine came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EngineSource {
    /// `[engines.<name>]` in `containers.toml`.
    Config,
    /// `$DOCKER_HOST`.
    DockerHost,
    /// A Docker CLI context.
    Context,
    /// A well-known socket path.
    Socket,
    /// Supplied by the host (tests).
    Fixed,
}

/// A discovered engine endpoint. Nothing has connected to it yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EngineCandidate {
    /// `orbstack`, `docker-desktop`, `podman`, a context or config name, ...
    pub name: String,
    /// `unix:///path`, `tcp://host:port`, ...
    pub host: String,
    pub source: EngineSource,
    /// Other names that point at the same socket.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// From the config, or guessed from the name or path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EngineKind>,
    /// Whether the socket file exists (always `true` for TCP).
    pub present: bool,
    /// The Docker context that is current (`DOCKER_CONTEXT`, else
    /// `currentContext`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub current_context: bool,
}

impl EngineCandidate {
    /// The Unix socket path, if `host` is one.
    pub fn socket_path(&self) -> Option<&Path> {
        socket_path(&self.host)
    }

    /// Whether `name` is this engine's name or an alias.
    pub fn answers_to(&self, name: &str) -> bool {
        self.name == name || self.aliases.iter().any(|a| a == name)
    }
}

fn socket_path(host: &str) -> Option<&Path> {
    if let Some(path) = host.strip_prefix("unix://") {
        Some(Path::new(path))
    } else if host.starts_with('/') {
        Some(Path::new(host))
    } else {
        None
    }
}

/// What discovery reads from the process: injected so tests don't see the
/// real machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryEnv {
    pub home: Option<PathBuf>,
    /// `$DOCKER_HOST`.
    pub docker_host: Option<String>,
    /// `$DOCKER_CONTEXT`.
    pub docker_context: Option<String>,
    /// `$DOCKER_CONFIG`, else `~/.docker`.
    pub docker_config: Option<PathBuf>,
    /// `$XDG_RUNTIME_DIR` (rootless Podman).
    pub xdg_runtime_dir: Option<PathBuf>,
    /// System-wide sockets to probe, as `(name, path)`: `/var/run/docker.sock`
    /// and `/run/podman/podman.sock` on Unix.
    pub system_sockets: Vec<(String, PathBuf)>,
}

fn non_empty(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

impl DiscoveryEnv {
    /// The real process environment.
    pub fn from_process() -> Self {
        let home = dirs::home_dir();
        let docker_config = non_empty("DOCKER_CONFIG")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|h| h.join(".docker")));
        let system_sockets = if cfg!(unix) {
            vec![
                ("docker".to_owned(), PathBuf::from("/var/run/docker.sock")),
                (
                    "podman-rootful".to_owned(),
                    PathBuf::from("/run/podman/podman.sock"),
                ),
            ]
        } else {
            Vec::new()
        };
        Self {
            home,
            docker_host: non_empty("DOCKER_HOST"),
            docker_context: non_empty("DOCKER_CONTEXT"),
            docker_config,
            xdg_runtime_dir: non_empty("XDG_RUNTIME_DIR").map(PathBuf::from),
            system_sockets,
        }
    }
}

/// Every engine, in priority order, and the default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovered {
    pub engines: Vec<EngineCandidate>,
    /// The engine an action without `engine` uses.
    pub default: Option<String>,
}

#[derive(Deserialize)]
struct ContextMeta {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Endpoints", default)]
    endpoints: HashMap<String, ContextEndpoint>,
}

#[derive(Deserialize)]
struct ContextEndpoint {
    #[serde(rename = "Host", default)]
    host: Option<String>,
}

#[derive(Deserialize)]
struct DockerCliConfig {
    #[serde(rename = "currentContext", default)]
    current_context: Option<String>,
}

/// Docker CLI contexts as `(name, host)`, sorted by name. `default` is not
/// stored on disk (it is the platform socket).
fn docker_contexts(docker_config: &Path) -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(docker_config.join("contexts").join("meta")) else {
        return Vec::new();
    };
    let mut contexts: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let text = std::fs::read_to_string(entry.path().join("meta.json")).ok()?;
            let meta: ContextMeta = serde_json::from_str(&text).ok()?;
            let host = meta.endpoints.get("docker")?.host.clone()?;
            Some((meta.name, host))
        })
        .collect();
    contexts.sort();
    contexts
}

fn current_context(env: &DiscoveryEnv) -> Option<String> {
    if let Some(name) = &env.docker_context {
        return Some(name.clone());
    }
    let text = std::fs::read_to_string(env.docker_config.as_ref()?.join("config.json")).ok()?;
    serde_json::from_str::<DockerCliConfig>(&text)
        .ok()?
        .current_context
        .filter(|c| !c.is_empty())
}

/// Well-known per-user sockets, as `(name, path)`, whether or not they
/// exist.
fn user_sockets(env: &DiscoveryEnv) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if let Some(home) = &env.home {
        out.push((
            "docker-desktop".to_owned(),
            home.join(".docker/run/docker.sock"),
        ));
        out.push((
            "orbstack".to_owned(),
            home.join(".orbstack/run/docker.sock"),
        ));
        // colima: one directory per profile; `default` is plain `colima`.
        if let Ok(entries) = std::fs::read_dir(home.join(".colima")) {
            let mut profiles: Vec<String> = entries
                .flatten()
                .filter(|e| e.path().join("docker.sock").exists())
                .filter_map(|e| e.file_name().to_str().map(str::to_owned))
                .collect();
            profiles.sort();
            for profile in profiles {
                let name = if profile == "default" {
                    "colima".to_owned()
                } else {
                    format!("colima-{profile}")
                };
                out.push((
                    name,
                    home.join(".colima").join(&profile).join("docker.sock"),
                ));
            }
        }
        out.push(("rancher-desktop".to_owned(), home.join(".rd/docker.sock")));
    }
    if let Some(runtime) = &env.xdg_runtime_dir {
        out.push(("podman".to_owned(), runtime.join("podman/podman.sock")));
    }
    if let Some(home) = &env.home {
        // Podman machine (macOS): `.../machine/podman.sock` (shared) or
        // `.../machine/<provider>/podman.sock` / `.../machine/<vm>/podman.sock`.
        let machine = home.join(".local/share/containers/podman/machine");
        out.push(("podman-machine".to_owned(), machine.join("podman.sock")));
        if let Ok(entries) = std::fs::read_dir(&machine) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join("podman.sock").exists())
                .collect();
            dirs.sort();
            for dir in dirs {
                let suffix = dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("machine")
                    .to_owned();
                out.push((format!("podman-machine-{suffix}"), dir.join("podman.sock")));
            }
        }
    }
    out
}

fn kind_hint(name: &str, host: &str) -> Option<EngineKind> {
    (name.contains("podman") || host.contains("podman")).then_some(EngineKind::Podman)
}

fn unix_host(path: &Path) -> String {
    format!("unix://{}", path.display())
}

/// Builds the engine list. `config` comes from `containers.toml`.
///
/// Order: `$DOCKER_HOST` (`env`), the current Docker context, the
/// well-known sockets that exist, `[engines]` from the config, then the
/// other Docker contexts. Unix sockets are deduplicated by canonical path
/// (the first name wins; later ones become aliases). A config entry
/// replaces a discovered engine of the same name. The default is the
/// config's `default`, else the first engine that is present.
pub fn discover(env: &DiscoveryEnv, config: &ContainersConfig) -> Discovered {
    let mut head: Vec<EngineCandidate> = Vec::new();
    let mut tail: Vec<EngineCandidate> = Vec::new();
    let candidate = |name: &str, host: String, source: EngineSource| EngineCandidate {
        kind: kind_hint(name, &host),
        name: name.to_owned(),
        present: socket_path(&host).is_none_or(Path::exists),
        host,
        source,
        aliases: Vec::new(),
        current_context: false,
    };

    if config.discover {
        if let Some(host) = &env.docker_host {
            head.push(candidate("env", host.clone(), EngineSource::DockerHost));
        }
        let contexts = env
            .docker_config
            .as_deref()
            .map(docker_contexts)
            .unwrap_or_default();
        let current = current_context(env).filter(|c| c != "default");
        if let Some(current) = &current
            && let Some((name, host)) = contexts.iter().find(|(n, _)| n == current)
        {
            let mut c = candidate(name, host.clone(), EngineSource::Context);
            c.current_context = true;
            head.push(c);
        }
        for (name, path) in env.system_sockets.iter().chain(&user_sockets(env)) {
            if path.exists() {
                head.push(candidate(name, unix_host(path), EngineSource::Socket));
            }
        }
        for (name, host) in &contexts {
            if Some(name) != current.as_ref() {
                tail.push(candidate(name, host.clone(), EngineSource::Context));
            }
        }
        // A config entry replaces a discovered engine of the same name.
        head.retain(|c| !config.engines.contains_key(&c.name));
        tail.retain(|c| !config.engines.contains_key(&c.name));
    }
    let raw = head
        .into_iter()
        .chain(configured(config))
        .chain(tail)
        .collect();

    let engines = dedupe(raw);
    let default = config
        .default
        .clone()
        .or_else(|| engines.iter().find(|e| e.present).map(|e| e.name.clone()));
    Discovered { engines, default }
}

fn configured(config: &ContainersConfig) -> Vec<EngineCandidate> {
    config
        .engines
        .iter()
        .map(|(name, e)| EngineCandidate {
            name: name.clone(),
            host: if e.host.starts_with('/') {
                format!("unix://{}", e.host)
            } else {
                e.host.clone()
            },
            source: EngineSource::Config,
            aliases: Vec::new(),
            kind: e.kind.or_else(|| kind_hint(name, &e.host)),
            present: socket_path(&e.host).is_none_or(Path::exists),
            current_context: false,
        })
        .collect()
}

/// Merges candidates whose socket resolves to the same file, and drops
/// repeated names.
fn dedupe(raw: Vec<EngineCandidate>) -> Vec<EngineCandidate> {
    let mut out: Vec<EngineCandidate> = Vec::new();
    let mut by_path: HashMap<PathBuf, usize> = HashMap::new();
    for c in raw {
        if out.iter().any(|e| e.answers_to(&c.name)) {
            continue;
        }
        let key = c
            .socket_path()
            .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
        if let Some(key) = &key
            && let Some(&i) = by_path.get(key)
        {
            let existing = &mut out[i];
            existing.aliases.push(c.name);
            existing.current_context |= c.current_context;
            if existing.kind.is_none() {
                existing.kind = c.kind;
            }
            continue;
        }
        if let Some(key) = key {
            by_path.insert(key, out.len());
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use crate::config::EngineConfig;

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    fn context(docker: &Path, dir: &str, name: &str, host: &str) {
        let meta = docker.join("contexts/meta").join(dir).join("meta.json");
        std::fs::create_dir_all(meta.parent().unwrap()).unwrap();
        std::fs::write(
            meta,
            serde_json::json!({"Name": name, "Metadata": {}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": false}}})
                .to_string(),
        )
        .unwrap();
    }

    fn names(d: &Discovered) -> Vec<&str> {
        d.engines.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn finds_sockets_contexts_and_dedupes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let docker = home.join(".docker");
        let orb = home.join(".orbstack/run/docker.sock");
        let desktop = home.join(".docker/run/docker.sock");
        touch(&orb);
        touch(&desktop);
        touch(&home.join(".colima/default/docker.sock"));
        touch(&home.join(".colima/work/docker.sock"));
        let runtime = tmp.path().join("run");
        touch(&runtime.join("podman/podman.sock"));
        // The system socket is a symlink to OrbStack's.
        let system = tmp.path().join("var/docker.sock");
        std::fs::create_dir_all(system.parent().unwrap()).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&orb, &system).unwrap();
        context(&docker, "a", "orbstack", &unix_host(&orb));
        context(&docker, "b", "desktop-linux", &unix_host(&desktop));
        context(&docker, "c", "remote", "tcp://10.0.0.9:2375");
        std::fs::write(
            docker.join("config.json"),
            r#"{"currentContext":"orbstack"}"#,
        )
        .unwrap();

        let env = DiscoveryEnv {
            home: Some(home.clone()),
            docker_host: None,
            docker_context: None,
            docker_config: Some(docker.clone()),
            xdg_runtime_dir: Some(runtime),
            system_sockets: vec![
                ("docker".into(), system.clone()),
                ("podman-rootful".into(), tmp.path().join("missing.sock")),
            ],
        };
        let d = discover(&env, &ContainersConfig::default());
        assert_eq!(
            names(&d),
            [
                "orbstack",
                "docker-desktop",
                "colima",
                "colima-work",
                "podman",
                "remote"
            ]
        );
        let orbstack = &d.engines[0];
        assert!(orbstack.current_context);
        assert_eq!(orbstack.source, EngineSource::Context);
        #[cfg(unix)]
        assert_eq!(orbstack.aliases, ["docker"]);
        assert_eq!(d.engines[1].aliases, ["desktop-linux"]);
        assert_eq!(d.engines[4].kind, Some(EngineKind::Podman));
        assert_eq!(d.default.as_deref(), Some("orbstack"));

        // DOCKER_HOST and DOCKER_CONTEXT win, like for the docker CLI.
        let env2 = DiscoveryEnv {
            docker_host: Some("tcp://127.0.0.1:2375".into()),
            docker_context: Some("desktop-linux".into()),
            ..env.clone()
        };
        let d = discover(&env2, &ContainersConfig::default());
        assert_eq!(&names(&d)[..2], ["env", "desktop-linux"]);
        assert_eq!(d.default.as_deref(), Some("env"));
        assert!(d.engines[1].current_context);
        assert_eq!(d.engines[1].aliases, ["docker-desktop"]);

        // Config entries replace and add; `default` picks.
        let mut engines = BTreeMap::new();
        engines.insert(
            "orbstack".to_owned(),
            EngineConfig {
                host: "tcp://127.0.0.1:1".into(),
                kind: None,
            },
        );
        engines.insert(
            "builder".to_owned(),
            EngineConfig {
                host: "http://10.1.1.1:2375".into(),
                kind: Some(EngineKind::Podman),
            },
        );
        let config = ContainersConfig {
            default: Some("builder".into()),
            discover: true,
            engines,
        };
        let d = discover(&env, &config);
        assert_eq!(d.default.as_deref(), Some("builder"));
        let orbstack = d.engines.iter().find(|e| e.name == "orbstack").unwrap();
        assert_eq!(orbstack.source, EngineSource::Config);
        assert_eq!(orbstack.host, "tcp://127.0.0.1:1");
        // The context-provided orbstack is gone; the symlinked system socket
        // keeps its own name now.
        #[cfg(unix)]
        assert!(d.engines.iter().any(|e| e.name == "docker"));

        // discover = false: only the config.
        let d = discover(
            &env,
            &ContainersConfig {
                discover: false,
                default: None,
                ..config
            },
        );
        assert_eq!(names(&d), ["builder", "orbstack"]);
        assert_eq!(d.default.as_deref(), Some("builder"));
    }

    #[test]
    fn nothing_found_means_no_default() {
        let tmp = tempfile::tempdir().unwrap();
        let env = DiscoveryEnv {
            home: Some(tmp.path().to_path_buf()),
            ..DiscoveryEnv::default()
        };
        let d = discover(&env, &ContainersConfig::default());
        assert!(d.engines.is_empty());
        assert_eq!(d.default, None);
    }

    #[test]
    fn podman_machine_sockets() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        touch(&home.join(".local/share/containers/podman/machine/applehv/podman.sock"));
        let env = DiscoveryEnv {
            home: Some(home.to_path_buf()),
            ..DiscoveryEnv::default()
        };
        let d = discover(&env, &ContainersConfig::default());
        assert_eq!(names(&d), ["podman-machine-applehv"]);
        assert_eq!(d.engines[0].kind, Some(EngineKind::Podman));
    }
}
