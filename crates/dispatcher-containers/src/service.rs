//! The [`Containers`] registry service: discovered engines and their cached
//! connections.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use dispatcher_core::action::ActionError;
use serde_json::json;

use crate::config::{self, ContainersConfig};
use crate::discovery::{Discovered, DiscoveryEnv, EngineCandidate, EngineSource, discover};
use crate::docker::DockerEngine;
use crate::engine::{ContainerEngine, EngineError, EngineErrorKind};

/// Opens a client for a candidate. The default connects with
/// [`DockerEngine`]; tests swap it.
pub type Connector =
    Arc<dyn Fn(&EngineCandidate) -> Result<Arc<dyn ContainerEngine>, EngineError> + Send + Sync>;

/// How the module finds engines.
#[derive(Clone, Default)]
pub struct ContainersOptions {
    /// `containers.toml`; `None` for [`config::default_config_path`].
    pub config_path: Option<PathBuf>,
    /// What discovery reads; `None` for the real process environment.
    pub env: Option<DiscoveryEnv>,
    /// Fixed engines instead of discovery (tests, embedding): the first is
    /// the default.
    pub fixed: Option<Vec<(String, Arc<dyn ContainerEngine>)>>,
    /// Overrides how candidates are connected.
    pub connector: Option<Connector>,
}

impl fmt::Debug for ContainersOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ContainersOptions")
            .field("config_path", &self.config_path)
            .field("env", &self.env)
            .field(
                "fixed",
                &self
                    .fixed
                    .as_ref()
                    .map(|f| f.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>()),
            )
            .field("custom_connector", &self.connector.is_some())
            .finish()
    }
}

impl ContainersOptions {
    /// Only these engines, no discovery; the first is the default.
    pub fn fixed(engines: Vec<(String, Arc<dyn ContainerEngine>)>) -> Self {
        Self {
            fixed: Some(engines),
            ..Self::default()
        }
    }
}

/// A discovery result plus the config that produced it.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub discovered: Discovered,
    pub config_path: Option<PathBuf>,
    /// Why `containers.toml` was ignored, if it was.
    pub config_error: Option<String>,
}

#[derive(Default)]
struct State {
    snapshot: Option<Snapshot>,
    clients: HashMap<String, Arc<dyn ContainerEngine>>,
}

/// The engines this host knows. Discovery runs on first use and again on
/// [`refresh`](Self::snapshot); connections are cached per engine.
pub struct Containers {
    options: ContainersOptions,
    state: Mutex<State>,
}

impl fmt::Debug for Containers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Containers")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl Containers {
    pub fn new(options: ContainersOptions) -> Self {
        let state = State {
            snapshot: None,
            clients: options
                .fixed
                .iter()
                .flatten()
                .map(|(name, engine)| (name.clone(), Arc::clone(engine)))
                .collect(),
        };
        Self {
            options,
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic while holding the lock leaves plain data behind; keep going.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn discover_now(&self) -> Snapshot {
        if let Some(fixed) = &self.options.fixed {
            let engines: Vec<EngineCandidate> = fixed
                .iter()
                .map(|(name, _)| EngineCandidate {
                    name: name.clone(),
                    host: format!("fixed://{name}"),
                    source: EngineSource::Fixed,
                    aliases: Vec::new(),
                    kind: None,
                    present: true,
                    current_context: false,
                })
                .collect();
            return Snapshot {
                discovered: Discovered {
                    default: engines.first().map(|e| e.name.clone()),
                    engines,
                },
                config_path: None,
                config_error: None,
            };
        }
        let config_path = self
            .options
            .config_path
            .clone()
            .or_else(config::default_config_path);
        let (config, config_error) = match config_path.as_deref().map(config::load) {
            Some(Ok(config)) => (config, None),
            Some(Err(error)) => {
                tracing::warn!(%error, "ignoring containers.toml");
                (ContainersConfig::default(), Some(error))
            }
            None => (ContainersConfig::default(), None),
        };
        let env = self
            .options
            .env
            .clone()
            .unwrap_or_else(DiscoveryEnv::from_process);
        let discovered = discover(&env, &config);
        tracing::debug!(
            engines = discovered.engines.len(),
            default = ?discovered.default,
            "discovered container engines"
        );
        Snapshot {
            discovered,
            config_path,
            config_error,
        }
    }

    /// The engines, discovering them on first use. With `refresh`, discovers
    /// again and drops cached connections.
    pub fn snapshot(&self, refresh: bool) -> Snapshot {
        if !refresh && let Some(snapshot) = &self.lock().snapshot {
            return snapshot.clone();
        }
        // Discovery reads files; don't hold the lock meanwhile.
        let snapshot = self.discover_now();
        let mut state = self.lock();
        if refresh && self.options.fixed.is_none() {
            state.clients.clear();
        }
        state.snapshot = Some(snapshot.clone());
        snapshot
    }

    /// The engine called `name` (or an alias), else the default one, with a
    /// client. Errors are action errors: `not_found` names the engines
    /// there are; `transport` when there are none at all.
    pub fn engine(
        &self,
        name: Option<&str>,
    ) -> Result<(EngineCandidate, Arc<dyn ContainerEngine>), ActionError> {
        let snapshot = self.snapshot(false);
        let engines = &snapshot.discovered.engines;
        let wanted = match name.filter(|n| !n.is_empty()) {
            Some(name) => name.to_owned(),
            None => snapshot.discovered.default.clone().ok_or_else(|| {
                let found = if engines.is_empty() {
                    "no container engine found".to_owned()
                } else {
                    // Configured or announced, but no socket on disk.
                    let names: Vec<&str> = engines.iter().map(|e| e.name.as_str()).collect();
                    format!(
                        "no container engine is running (no socket for: {})",
                        names.join(", ")
                    )
                };
                ActionError::transport(format!(
                    "{found}: start Docker Desktop, OrbStack, colima or Podman, set DOCKER_HOST, \
                     or add one to containers.toml"
                ))
                .with_details(json!({
                    "kind": "no_engine",
                    "config_path": snapshot.config_path,
                }))
            })?,
        };
        let candidate = engines
            .iter()
            .find(|e| e.answers_to(&wanted))
            .cloned()
            .ok_or_else(|| {
                let available: Vec<&str> = engines.iter().map(|e| e.name.as_str()).collect();
                ActionError::not_found(format!(
                    "no container engine {wanted:?}; known engines: {}",
                    if available.is_empty() {
                        "none".to_owned()
                    } else {
                        available.join(", ")
                    }
                ))
                .with_details(json!({ "engine": wanted, "available": available }))
            })?;
        if let Some(client) = self.lock().clients.get(&candidate.name) {
            return Ok((candidate, Arc::clone(client)));
        }
        let client = match &self.options.connector {
            Some(connect) => connect(&candidate),
            None => DockerEngine::connect(&candidate.host)
                .map(|e| Arc::new(e) as Arc<dyn ContainerEngine>),
        }
        .map_err(|e| engine_error(&candidate, e))?;
        self.lock()
            .clients
            .insert(candidate.name.clone(), Arc::clone(&client));
        Ok((candidate, client))
    }
}

/// An [`EngineError`] as an action error, naming the engine.
pub fn engine_error(engine: &EngineCandidate, error: EngineError) -> ActionError {
    let base = |e: ActionError| e.with_details(json!({ "engine": engine.name }));
    match error.kind {
        EngineErrorKind::NotFound => base(ActionError::not_found(error.message)),
        EngineErrorKind::Conflict => base(ActionError::conflict(error.message)),
        EngineErrorKind::Invalid => ActionError::invalid_input(error.message.clone())
            .with_details(json!([{ "path": "", "message": error.message }])),
        EngineErrorKind::Failed => base(ActionError::failed(error.message)),
        EngineErrorKind::Unreachable => ActionError::transport(format!(
            "container engine {} ({}) is not reachable: {}",
            engine.name, engine.host, error.message
        ))
        .with_details(json!({
            "kind": "engine_unreachable",
            "engine": engine.name,
            "host": engine.host,
        })),
    }
}
