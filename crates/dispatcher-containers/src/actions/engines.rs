//! `container.engines`.

use std::path::PathBuf;
use std::time::Duration;

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt, join_all};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::EngineKind;
use crate::discovery::EngineSource;
use crate::engine::EngineVersion;
use crate::service::Containers;

/// How long each engine gets to answer `/version`.
const PING_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListEnginesInput {
    /// Discover engines again (new sockets, changed contexts or config)
    /// and drop cached connections.
    #[serde(default)]
    pub refresh: bool,
}

/// One engine and whether it answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EngineStatus {
    pub name: String,
    pub host: String,
    pub source: EngineSource,
    /// Other names for the same socket (contexts, `docker`).
    pub aliases: Vec<String>,
    /// `docker` or `podman`; `null` if unknown (unreachable, no hint).
    pub kind: Option<EngineKind>,
    /// Used when an action names no engine.
    pub is_default: bool,
    /// The current Docker CLI context.
    pub current_context: bool,
    pub reachable: bool,
    pub version: Option<EngineVersion>,
    /// Why it isn't reachable.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListEnginesOutput {
    /// `containers.toml`.
    pub config_path: Option<PathBuf>,
    /// Why `containers.toml` was ignored, if it was.
    pub config_error: Option<String>,
    pub default: Option<String>,
    pub engines: Vec<EngineStatus>,
}

/// `container.engines`: the engines on this machine and whether they answer.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListEngines;

impl Action for ListEngines {
    const ID: &'static str = "container.engines";
    const TITLE: &'static str = "List Container Engines";
    const DESCRIPTION: &'static str = "List the Docker-compatible container engines on this \
machine (Docker Desktop, OrbStack, colima, Rancher Desktop, Podman, DOCKER_HOST, Docker \
contexts, containers.toml) with whether each answers, its version and which one is the \
default. Other container.* actions take an optional `engine` name from this list.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListEnginesInput;
    type Output = ListEnginesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListEnginesInput,
    ) -> BoxFuture<'static, Result<ListEnginesOutput, ActionError>> {
        async move {
            let service = cx.service::<Containers>()?;
            let snapshot = service.snapshot(input.refresh);
            let default = snapshot.discovered.default.clone();
            let pings = snapshot.discovered.engines.iter().map(|candidate| {
                let connected = service.engine(Some(&candidate.name));
                let candidate = candidate.clone();
                let is_default = default.as_deref() == Some(candidate.name.as_str());
                async move {
                    let result = match connected {
                        Err(e) => Err(e.message),
                        Ok(_) if !candidate.present => Err(format!(
                            "no socket at {}",
                            candidate.socket_path().map_or_else(
                                || candidate.host.clone(),
                                |p| p.display().to_string()
                            )
                        )),
                        Ok((_, client)) => {
                            match tokio::time::timeout(PING_TIMEOUT, client.version()).await {
                                Ok(Ok(version)) => Ok(version),
                                Ok(Err(e)) => Err(e.message),
                                Err(_) => {
                                    Err(format!("no answer within {} s", PING_TIMEOUT.as_secs()))
                                }
                            }
                        }
                    };
                    let (version, error) = match result {
                        Ok(v) => (Some(v), None),
                        Err(e) => (None, Some(e)),
                    };
                    let kind = match &version {
                        Some(v) if v.podman => Some(EngineKind::Podman),
                        Some(_) => Some(candidate.kind.unwrap_or(EngineKind::Docker)),
                        None => candidate.kind,
                    };
                    EngineStatus {
                        name: candidate.name,
                        host: candidate.host,
                        source: candidate.source,
                        aliases: candidate.aliases,
                        kind,
                        is_default,
                        current_context: candidate.current_context,
                        reachable: version.is_some(),
                        version,
                        error,
                    }
                }
            });
            let engines = join_all(pings).await;
            Ok(ListEnginesOutput {
                config_path: snapshot.config_path,
                config_error: snapshot.config_error,
                default,
                engines,
            })
        }
        .boxed()
    }
}
