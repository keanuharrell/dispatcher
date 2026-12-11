//! The `container.*` and `image.*` actions (ARCHITECTURE.md §8c).

mod containers;
mod engines;
mod exec;
mod images;
mod logs;
mod stats;

use std::sync::Arc;

use dispatcher_core::action::{ActionContext, ActionError};
use dispatcher_core::events::Event;

pub use containers::{
    ContainerRef, InspectContainer, InspectOutput, ListContainers, ListContainersInput,
    ListContainersOutput, RemoveContainer, RemoveContainerInput, RemoveContainerOutput,
    RestartContainer, RunContainer, RunContainerInput, RunContainerOutput, StartContainer,
    StateChangeInput, StateChangeOutput, StopContainer,
};
pub use engines::{EngineStatus, ListEngines, ListEnginesInput, ListEnginesOutput};
pub use exec::{ExecContainer, ExecInput, ExecResult};
pub use images::{
    ListImages, ListImagesInput, ListImagesOutput, PullImage, PullImageInput, PullImageOutput,
    RemoveImage, RemoveImageInput, RemoveImageOutput,
};
pub use logs::{ContainerLogs, LogsInput, LogsOutput, parse_since};
pub use stats::{ContainerStats, StatsInput, StatsOutput};

use crate::discovery::EngineCandidate;
use crate::engine::ContainerEngine;
use crate::service::Containers;

/// The engine an action names (or the default) and a client for it.
pub(crate) fn resolve(
    cx: &ActionContext,
    engine: Option<&str>,
) -> Result<(EngineCandidate, Arc<dyn ContainerEngine>), ActionError> {
    cx.service::<Containers>()?.engine(engine)
}

/// Announces a change so other windows refresh.
pub(crate) fn changed(
    cx: &ActionContext,
    engine: &EngineCandidate,
    container: Option<String>,
    image: Option<String>,
    change: &str,
) {
    cx.events().emit(Event::ContainerChanged {
        engine: engine.name.clone(),
        container,
        image,
        change: change.to_owned(),
    });
}

/// `invalid_input` with the usual `[{path, message}]` details.
pub(crate) fn invalid(path: &str, message: impl Into<String>) -> ActionError {
    let message = message.into();
    ActionError::invalid_input(message.clone())
        .with_details(serde_json::json!([{ "path": path, "message": message }]))
}

/// Requires `confirm: true` on destructive actions.
pub(crate) fn require_confirm(confirm: bool, what: &str) -> Result<(), ActionError> {
    if confirm {
        Ok(())
    } else {
        Err(invalid(
            "/confirm",
            format!("{what} is destructive: pass \"confirm\": true to go ahead"),
        ))
    }
}
