//! Dispatcher's containers module (ARCHITECTURE.md §8c): the Docker and
//! Podman engines on this machine as actions.
//!
//! - [`ContainerEngine`] is the small interface the actions use;
//!   [`DockerEngine`] implements it over the Docker Engine API with bollard
//!   (Podman's compatible API included), `FakeEngine` (feature `test-util`)
//!   in memory.
//! - [`discovery`] finds engines: `DOCKER_HOST`, Docker contexts,
//!   well-known sockets (Docker Desktop, OrbStack, colima, Rancher Desktop,
//!   Podman) and `containers.toml` ([`config`]).
//! - [`register`] installs the [`Containers`] service and the actions:
//!   `container.engines|list|inspect|start|stop|restart|remove|logs|stats|exec|run`
//!   and `image.list|pull|remove`.
//!
//! Depends only on `dispatcher-core`; the host installs it.

pub mod actions;
pub mod config;
pub mod discovery;
mod docker;
mod engine;
#[cfg(any(test, feature = "test-util"))]
pub mod fake;
pub mod mask;
mod service;

use dispatcher_core::action::{RegistryBuilder, RegistryError};

pub use config::{CONFIG_ENV, ContainersConfig, EngineConfig, EngineKind, default_config_path};
pub use discovery::{DiscoveryEnv, EngineCandidate, EngineSource};
pub use docker::DockerEngine;
pub use engine::{
    ContainerEngine, ContainerSummary, EngineError, EngineErrorKind, EngineVersion, ExecOutput,
    ExecSpec, ImageSummary, ListFilter, LogChunk, LogOptions, LogStream, Port, PortMapping,
    PullProgress, RunSpec, StatsSample,
};
pub use service::{Connector, Containers, ContainersOptions, Snapshot, engine_error};

/// Installs the [`Containers`] service (unless one is already there) and
/// registers every `container.*` and `image.*` action. Does no I/O:
/// engines are discovered on first use.
pub fn register(
    builder: &mut RegistryBuilder,
    options: ContainersOptions,
) -> Result<(), RegistryError> {
    use actions::*;
    if builder.get_service::<Containers>().is_none() {
        builder.insert_service(Containers::new(options));
    }
    builder
        .register(ListEngines)?
        .register(ListContainers)?
        .register(InspectContainer)?
        .register(StartContainer)?
        .register(StopContainer)?
        .register(RestartContainer)?
        .register(RemoveContainer)?
        .register(ContainerLogs)?
        .register(ContainerStats)?
        .register(ExecContainer)?
        .register(RunContainer)?
        .register(ListImages)?
        .register(PullImage)?
        .register(RemoveImage)?;
    Ok(())
}
