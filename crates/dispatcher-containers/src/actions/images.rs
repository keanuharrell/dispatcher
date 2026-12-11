//! `image.list`, `image.pull` and `image.remove`.

use std::collections::BTreeMap;
use std::sync::Arc;

use dispatcher_core::action::{Action, ActionContext, ActionError, ProgressUpdate, SideEffect};
use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{changed, invalid, require_confirm, resolve};
use crate::discovery::EngineCandidate;
use crate::docker::with_default_tag;
use crate::engine::{ContainerEngine, ImageSummary};
use crate::service::engine_error;

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListImagesInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListImagesOutput {
    pub engine: String,
    pub images: Vec<ImageSummary>,
}

/// `image.list`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListImages;

impl Action for ListImages {
    const ID: &'static str = "image.list";
    const TITLE: &'static str = "List Images";
    const DESCRIPTION: &'static str =
        "List the images on a container engine: id, tags, digests, size and creation time.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListImagesInput;
    type Output = ListImagesOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListImagesInput,
    ) -> BoxFuture<'static, Result<ListImagesOutput, ActionError>> {
        async move {
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let mut images = client
                .list_images()
                .await
                .map_err(|e| engine_error(&engine, e))?;
            images.sort_by(|a, b| b.created.cmp(&a.created).then(a.id.cmp(&b.id)));
            Ok(ListImagesOutput {
                engine: engine.name,
                images,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullImageInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// `name[:tag|@digest]`; `:latest` if neither.
    pub image: String,
    /// e.g. `linux/amd64`; the engine's own platform if omitted.
    #[serde(default)]
    pub platform: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PullImageOutput {
    pub engine: String,
    /// The reference pulled (with the default tag added).
    pub image: String,
    /// Layers the engine reported.
    pub layers: usize,
    /// The engine's last status line, e.g. `Status: Downloaded newer image
    /// for nginx:latest`.
    pub status: String,
}

#[derive(Default)]
struct Layer {
    current: i64,
    total: i64,
    done: bool,
}

/// Pulls `image`, reporting `JobProgress` as layers download. Returns the
/// layer count and the last status line.
pub(crate) async fn pull_with_progress(
    cx: &ActionContext,
    engine: &EngineCandidate,
    client: &Arc<dyn ContainerEngine>,
    image: &str,
    platform: Option<&str>,
) -> Result<(usize, String), ActionError> {
    let mut stream = client.pull_image(image, platform);
    let mut layers: BTreeMap<String, Layer> = BTreeMap::new();
    let mut last_status = String::new();
    let mut last_percent: Option<u32> = None;
    // Layers announce their size only when they start downloading, so the
    // raw fraction can drop; never report less than before.
    let mut high: f32 = 0.0;
    while let Some(item) = stream.next().await {
        let progress = item.map_err(|e| engine_error(engine, e))?;
        match &progress.layer {
            // Layer ids are 12 hex digits; other ids are the tag itself.
            Some(id) if id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()) => {
                let layer = layers.entry(id.clone()).or_default();
                let status = progress.status.as_str();
                if status == "Pull complete" || status == "Already exists" {
                    layer.done = true;
                    layer.current = layer.total;
                } else if status == "Downloading" {
                    layer.current = progress.current.unwrap_or(layer.current);
                    layer.total = progress.total.unwrap_or(layer.total);
                }
            }
            _ => last_status.clone_from(&progress.status),
        }
        let total: i64 = layers.values().map(|l| l.total.max(0)).sum();
        let current: i64 = layers
            .values()
            .map(|l| l.current.clamp(0, l.total.max(0)))
            .sum();
        let done = layers.values().filter(|l| l.done).count();
        let fraction = if layers.is_empty() {
            None
        } else if done == layers.len() {
            Some(1.0)
        } else if total > 0 {
            Some((current as f64 / total as f64).clamp(0.0, 0.99) as f32)
        } else {
            None
        };
        let fraction = fraction.map(|f| {
            high = high.max(f);
            high
        });
        let percent = fraction.map(|f| (f * 100.0) as u32);
        if percent != last_percent || progress.status.starts_with("Status:") {
            last_percent = percent;
            cx.progress(ProgressUpdate {
                message: Some(if layers.is_empty() {
                    progress.status.clone()
                } else {
                    format!("{done}/{} layers", layers.len())
                }),
                fraction,
            });
        }
    }
    Ok((layers.len(), last_status))
}

/// `image.pull`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PullImage;

impl Action for PullImage {
    const ID: &'static str = "image.pull";
    const TITLE: &'static str = "Pull Image";
    const DESCRIPTION: &'static str = "Pull an image from its registry (`:latest` if no tag), \
reporting layer progress when run as a job. No registry credentials are sent, so only \
public images (or registries the engine itself trusts) can be pulled.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = PullImageInput;
    type Output = PullImageOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PullImageInput,
    ) -> BoxFuture<'static, Result<PullImageOutput, ActionError>> {
        async move {
            if input.image.trim().is_empty() {
                return Err(invalid("/image", "image must not be empty"));
            }
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let (layers, status) = pull_with_progress(
                &cx,
                &engine,
                &client,
                &input.image,
                input.platform.as_deref(),
            )
            .await?;
            let image = with_default_tag(&input.image);
            changed(&cx, &engine, None, Some(image.clone()), "pulled");
            Ok(PullImageOutput {
                engine: engine.name,
                image,
                layers,
                status,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveImageInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Image reference or id.
    pub image: String,
    /// Must be `true`.
    #[serde(default)]
    pub confirm: bool,
    /// Remove it even if stopped containers use it, or it has several tags.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RemoveImageOutput {
    pub engine: String,
    pub image: String,
    /// Always `true` on success.
    pub removed: bool,
}

/// `image.remove`.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveImage;

impl Action for RemoveImage {
    const ID: &'static str = "image.remove";
    const TITLE: &'static str = "Remove Image";
    const DESCRIPTION: &'static str = "Delete an image (untag it, and delete its layers if \
nothing else uses them). Requires `confirm: true`. An image in use is a `conflict` unless \
`force` is set.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = RemoveImageInput;
    type Output = RemoveImageOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: RemoveImageInput,
    ) -> BoxFuture<'static, Result<RemoveImageOutput, ActionError>> {
        async move {
            if input.image.trim().is_empty() {
                return Err(invalid("/image", "image must not be empty"));
            }
            require_confirm(input.confirm, "removing an image")?;
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            client
                .remove_image(&input.image, input.force)
                .await
                .map_err(|e| engine_error(&engine, e))?;
            changed(
                &cx,
                &engine,
                None,
                Some(input.image.clone()),
                "image_removed",
            );
            Ok(RemoveImageOutput {
                engine: engine.name,
                image: input.image,
                removed: true,
            })
        }
        .boxed()
    }
}
