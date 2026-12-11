//! `container.list`, `container.inspect`, `container.start|stop|restart`,
//! `container.remove` and `container.run`.

use std::collections::BTreeMap;
use std::sync::Arc;

use dispatcher_core::action::{Action, ActionContext, ActionError, ProgressUpdate, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::images::pull_with_progress;
use super::{changed, invalid, require_confirm, resolve};
use crate::discovery::EngineCandidate;
use crate::engine::{
    ContainerEngine, ContainerSummary, EngineErrorKind, ListFilter, PortMapping, RunSpec,
};
use crate::mask::mask_inspect;
use crate::service::engine_error;

/// Label `container.run` puts on what it creates.
pub const CREATED_BY_LABEL: &str = "dev.dispatcher.created-by";

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListContainersInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Include stopped containers (like `docker ps -a`).
    #[serde(default)]
    pub all: bool,
    /// Only containers whose name contains this.
    #[serde(default)]
    pub name: Option<String>,
    /// Only containers with these labels: `key` or `key=value`. For a
    /// compose project: `com.docker.compose.project=<name>`.
    #[serde(default)]
    pub label: Vec<String>,
    /// Only containers in this state: `running`, `exited`, `created`,
    /// `paused`, `restarting`, `dead`.
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListContainersOutput {
    /// The engine that answered.
    pub engine: String,
    pub containers: Vec<ContainerSummary>,
}

/// `container.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListContainers;

impl Action for ListContainers {
    const ID: &'static str = "container.list";
    const TITLE: &'static str = "List Containers";
    const DESCRIPTION: &'static str = "List containers on a container engine (running only \
unless `all`), with image, state, status, published ports, labels and compose project/service. \
Filter by name substring, labels or state.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListContainersInput;
    type Output = ListContainersOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListContainersInput,
    ) -> BoxFuture<'static, Result<ListContainersOutput, ActionError>> {
        async move {
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let filter = ListFilter {
                all: input.all,
                name: input.name,
                labels: input.label,
                status: input.status,
            };
            let mut containers = client
                .list_containers(filter)
                .await
                .map_err(|e| engine_error(&engine, e))?;
            containers.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(ListContainersOutput {
                engine: engine.name,
                containers,
            })
        }
        .boxed()
    }
}

/// Names a container on an engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerRef {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Container id, unique id prefix or name.
    pub container: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct InspectOutput {
    pub engine: String,
    pub id: String,
    /// Without the leading `/`.
    pub name: String,
    /// `State.Status`: `running`, `exited`, ...
    pub state: String,
    /// The engine's inspect document, with credential-looking environment
    /// values masked as `••••`.
    pub container: Value,
}

/// `id`, `name` and `State.Status` of an inspect document.
fn identity(doc: &Value) -> (String, String, String) {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    (
        s(doc.get("Id")),
        s(doc.get("Name")).trim_start_matches('/').to_owned(),
        s(doc.get("State").and_then(|st| st.get("Status"))),
    )
}

/// Inspects and masks.
async fn inspect(
    engine: &EngineCandidate,
    client: &Arc<dyn ContainerEngine>,
    container: &str,
) -> Result<InspectOutput, ActionError> {
    let mut doc = client
        .inspect_container(container)
        .await
        .map_err(|e| engine_error(engine, e))?;
    mask_inspect(&mut doc);
    let (id, name, state) = identity(&doc);
    Ok(InspectOutput {
        engine: engine.name.clone(),
        id,
        name,
        state,
        container: doc,
    })
}

fn require_name(container: &str) -> Result<(), ActionError> {
    if container.trim().is_empty() {
        Err(invalid("/container", "container must not be empty"))
    } else {
        Ok(())
    }
}

/// `container.inspect`.
#[derive(Debug, Clone, Copy, Default)]
pub struct InspectContainer;

impl Action for InspectContainer {
    const ID: &'static str = "container.inspect";
    const TITLE: &'static str = "Inspect Container";
    const DESCRIPTION: &'static str = "The engine's full inspect document for a container \
(config, state, mounts, networks, ...). Environment values that look like credentials \
(passwords, tokens, keys, URL passwords) are masked as ••••.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ContainerRef;
    type Output = InspectOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ContainerRef,
    ) -> BoxFuture<'static, Result<InspectOutput, ActionError>> {
        async move {
            require_name(&input.container)?;
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            inspect(&engine, &client, &input.container).await
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateChangeInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Container id, unique id prefix or name.
    pub container: String,
    /// Stop and restart: seconds to wait after SIGTERM before SIGKILL (the
    /// container's own default if omitted). Ignored by start.
    #[serde(default)]
    pub timeout_s: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StateChangeOutput {
    pub engine: String,
    pub id: String,
    pub name: String,
    /// The state afterwards (`running`, `exited`, ...; `removed` if the
    /// container removed itself).
    pub state: String,
    /// `false` if it already was in that state (start, stop).
    pub changed: bool,
}

#[derive(Clone, Copy)]
enum Op {
    Start,
    Stop,
    Restart,
}

fn change_state(
    cx: ActionContext,
    input: StateChangeInput,
    op: Op,
) -> BoxFuture<'static, Result<StateChangeOutput, ActionError>> {
    async move {
        require_name(&input.container)?;
        let (engine, client) = resolve(&cx, input.engine.as_deref())?;
        let timeout = input
            .timeout_s
            .map(|t| i32::try_from(t).unwrap_or(i32::MAX));
        // Resolve the full id first: events and outputs name it.
        let before = inspect(&engine, &client, &input.container).await?;
        let result = match op {
            Op::Start => client.start(&before.id).await,
            Op::Stop => client.stop(&before.id, timeout).await,
            Op::Restart => client.restart(&before.id, timeout).await,
        };
        let did_change = result.map_err(|e| engine_error(&engine, e))?;
        let state = match client.inspect_container(&before.id).await {
            Ok(doc) => identity(&doc).2,
            Err(e) if e.kind == EngineErrorKind::NotFound => "removed".to_owned(),
            Err(e) => return Err(engine_error(&engine, e)),
        };
        let change = match op {
            Op::Start => "started",
            Op::Stop => "stopped",
            Op::Restart => "restarted",
        };
        if did_change {
            changed(&cx, &engine, Some(before.id.clone()), None, change);
        }
        Ok(StateChangeOutput {
            engine: engine.name,
            id: before.id,
            name: before.name,
            state,
            changed: did_change,
        })
    }
    .boxed()
}

/// `container.start`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StartContainer;

impl Action for StartContainer {
    const ID: &'static str = "container.start";
    const TITLE: &'static str = "Start Container";
    const DESCRIPTION: &'static str =
        "Start a stopped container. Starting a running container does nothing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = StateChangeInput;
    type Output = StateChangeOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StateChangeInput,
    ) -> BoxFuture<'static, Result<StateChangeOutput, ActionError>> {
        change_state(cx, input, Op::Start)
    }
}

/// `container.stop`.
#[derive(Debug, Clone, Copy, Default)]
pub struct StopContainer;

impl Action for StopContainer {
    const ID: &'static str = "container.stop";
    const TITLE: &'static str = "Stop Container";
    const DESCRIPTION: &'static str = "Stop a running container (SIGTERM, then SIGKILL after \
`timeout_s`). Stopping a stopped container does nothing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = StateChangeInput;
    type Output = StateChangeOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StateChangeInput,
    ) -> BoxFuture<'static, Result<StateChangeOutput, ActionError>> {
        change_state(cx, input, Op::Stop)
    }
}

/// `container.restart`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RestartContainer;

impl Action for RestartContainer {
    const ID: &'static str = "container.restart";
    const TITLE: &'static str = "Restart Container";
    const DESCRIPTION: &'static str =
        "Restart a container (stop with `timeout_s`, then start), running or not.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = StateChangeInput;
    type Output = StateChangeOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StateChangeInput,
    ) -> BoxFuture<'static, Result<StateChangeOutput, ActionError>> {
        change_state(cx, input, Op::Restart)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveContainerInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Container id, unique id prefix or name.
    pub container: String,
    /// Must be `true`: removing a container deletes its writable layer.
    #[serde(default)]
    pub confirm: bool,
    /// Remove it even if it is running (kills it first).
    #[serde(default)]
    pub force: bool,
    /// Also remove its anonymous volumes.
    #[serde(default)]
    pub volumes: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RemoveContainerOutput {
    pub engine: String,
    pub id: String,
    pub name: String,
    /// Always `true` on success.
    pub removed: bool,
}

/// `container.remove`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveContainer;

impl Action for RemoveContainer {
    const ID: &'static str = "container.remove";
    const TITLE: &'static str = "Remove Container";
    const DESCRIPTION: &'static str = "Delete a container and its writable layer. Requires \
`confirm: true`. A running container is a `conflict` unless `force` is set; `volumes` also \
deletes its anonymous volumes.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = RemoveContainerInput;
    type Output = RemoveContainerOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RemoveContainerInput,
    ) -> BoxFuture<'static, Result<RemoveContainerOutput, ActionError>> {
        async move {
            require_name(&input.container)?;
            require_confirm(input.confirm, "removing a container")?;
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let before = inspect(&engine, &client, &input.container).await?;
            client
                .remove(&before.id, input.force, input.volumes)
                .await
                .map_err(|e| {
                    let mut error = engine_error(&engine, e);
                    if error.code == dispatcher_core::action::ErrorCode::Conflict && !input.force {
                        error.message = format!(
                            "{} (pass \"force\": true to remove a running container)",
                            error.message
                        );
                    }
                    error
                })?;
            changed(&cx, &engine, Some(before.id.clone()), None, "removed");
            Ok(RemoveContainerOutput {
                engine: engine.name,
                id: before.id,
                name: before.name,
                removed: true,
            })
        }
        .boxed()
    }
}

/// When `container.run` pulls the image.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullPolicy {
    /// Pull only if the image isn't there (the default).
    #[default]
    Missing,
    Always,
    Never,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunContainerInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Image reference, e.g. `postgres:17` (`:latest` if no tag).
    pub image: String,
    /// Container name; the engine picks one if omitted.
    #[serde(default)]
    pub name: Option<String>,
    /// Overrides the image's command.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Environment variables.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Published ports: `8080:80`, `127.0.0.1:5432:5432`, `5353:53/udp`.
    #[serde(default)]
    pub ports: Vec<String>,
    /// Extra labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub pull: PullPolicy,
    /// Remove the container when it exits (`docker run --rm`).
    #[serde(default)]
    pub auto_remove: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunContainerOutput {
    pub engine: String,
    pub id: String,
    pub name: String,
    /// Whether the image was pulled first.
    pub pulled: bool,
    /// Warnings from the engine.
    pub warnings: Vec<String>,
}

/// `container.run`: compose-lite, one container from a spec.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunContainer;

impl Action for RunContainer {
    const ID: &'static str = "container.run";
    const TITLE: &'static str = "Run Container";
    const DESCRIPTION: &'static str = "Create and start a detached container from an image \
(pulling it if missing), with optional name, command, env, published ports and labels. Like \
`docker run -d`. The container is labelled dev.dispatcher.created-by=dispatcher.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = RunContainerInput;
    type Output = RunContainerOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RunContainerInput,
    ) -> BoxFuture<'static, Result<RunContainerOutput, ActionError>> {
        async move {
            if input.image.trim().is_empty() {
                return Err(invalid("/image", "image must not be empty"));
            }
            let ports = input
                .ports
                .iter()
                .enumerate()
                .map(|(i, p)| PortMapping::parse(p).map_err(|e| invalid(&format!("/ports/{i}"), e)))
                .collect::<Result<Vec<_>, _>>()?;
            if let Some((name, _)) = input
                .env
                .iter()
                .find(|(k, _)| k.is_empty() || k.contains('='))
            {
                return Err(invalid("/env", format!("bad variable name {name:?}")));
            }
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let pull = match input.pull {
                PullPolicy::Always => true,
                PullPolicy::Never => false,
                PullPolicy::Missing => !client
                    .has_image(&input.image)
                    .await
                    .map_err(|e| engine_error(&engine, e))?,
            };
            if pull {
                cx.progress(ProgressUpdate::message(format!("pulling {}", input.image)));
                pull_with_progress(&cx, &engine, &client, &input.image, None).await?;
            }
            let mut labels = input.labels.clone();
            labels.insert(CREATED_BY_LABEL.to_owned(), "dispatcher".to_owned());
            let spec = RunSpec {
                image: input.image.clone(),
                name: input.name.clone(),
                command: input.command.clone(),
                env: input.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                ports,
                labels,
                auto_remove: input.auto_remove,
            };
            cx.progress(ProgressUpdate::message("starting"));
            let (id, warnings) = client
                .run(spec)
                .await
                .map_err(|e| engine_error(&engine, e))?;
            let name = match client.inspect_container(&id).await {
                Ok(doc) => identity(&doc).1,
                Err(_) => input.name.unwrap_or_default(),
            };
            changed(&cx, &engine, Some(id.clone()), None, "created");
            Ok(RunContainerOutput {
                engine: engine.name,
                id,
                name,
                pulled: pull,
                warnings,
            })
        }
        .boxed()
    }
}
