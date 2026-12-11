//! `container.stats`.

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt, join_all};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::resolve;
use crate::engine::{EngineErrorKind, ListFilter, StatsSample};
use crate::service::engine_error;

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatsInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// One container (id, prefix or name); every running one if omitted.
    #[serde(default)]
    pub container: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatsOutput {
    pub engine: String,
    pub stats: Vec<StatsSample>,
}

/// `container.stats`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ContainerStats;

impl Action for ContainerStats {
    const ID: &'static str = "container.stats";
    const TITLE: &'static str = "Container Stats";
    const DESCRIPTION: &'static str = "One resource sample per container (CPU %, memory use \
and limit, network and block I/O bytes, process count), for one container or every running \
one. Takes about a second: the engine measures CPU over an interval.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = StatsInput;
    type Output = StatsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: StatsInput,
    ) -> BoxFuture<'static, Result<StatsOutput, ActionError>> {
        async move {
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let stats = match input.container.filter(|c| !c.trim().is_empty()) {
                Some(container) => vec![
                    client
                        .stats(&container)
                        .await
                        .map_err(|e| engine_error(&engine, e))?,
                ],
                None => {
                    let running = client
                        .list_containers(ListFilter::default())
                        .await
                        .map_err(|e| engine_error(&engine, e))?;
                    let samples = join_all(running.iter().map(|c| {
                        let name = c.name.clone();
                        let fut = client.stats(&c.id);
                        async move {
                            fut.await.map(|mut s| {
                                if s.name.is_empty() {
                                    s.name = name;
                                }
                                s
                            })
                        }
                    }))
                    .await;
                    let mut stats = Vec::new();
                    for sample in samples {
                        match sample {
                            Ok(s) => stats.push(s),
                            // Stopped or removed since the list.
                            Err(e)
                                if matches!(
                                    e.kind,
                                    EngineErrorKind::NotFound | EngineErrorKind::Conflict
                                ) => {}
                            Err(e) => return Err(engine_error(&engine, e)),
                        }
                    }
                    stats.sort_by(|a, b| a.name.cmp(&b.name));
                    stats
                }
            };
            Ok(StatsOutput {
                engine: engine.name,
                stats,
            })
        }
        .boxed()
    }
}
