//! [`FakeEngine`]: an in-memory [`ContainerEngine`] for tests (feature
//! `test-util`).
//!
//! - Containers are added with [`FakeEngine::add_container`]; start, stop,
//!   restart and remove change their state like an engine would (removing a
//!   running container without `force` is a conflict).
//! - Logs: [`FakeEngine::add_log`] adds history; a follow then waits for
//!   [`FakeEngine::push_log`] and ends when the container stops.
//! - `exec` echoes its command line on stdout; `false` exits 1; `sleep`
//!   never finishes (timeouts).
//! - `pull_image` reports two layers; an image starting with `missing/` is
//!   not found.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::{BoxFuture, FutureExt};
use futures::stream::{self, BoxStream, StreamExt};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::engine::{
    ContainerEngine, ContainerSummary, EngineError, EngineVersion, ExecOutput, ExecSpec,
    ImageSummary, ListFilter, LogChunk, LogOptions, LogStream, PullProgress, RunSpec, StatsSample,
};

#[derive(Debug, Clone)]
struct FakeContainer {
    summary: ContainerSummary,
    env: Vec<String>,
    logs: Vec<LogChunk>,
}

#[derive(Debug, Default)]
struct State {
    containers: Vec<FakeContainer>,
    images: Vec<ImageSummary>,
    calls: Vec<String>,
    next_id: u32,
}

/// An in-memory engine. Cheap to clone; clones share state.
#[derive(Debug, Clone)]
pub struct FakeEngine {
    state: Arc<Mutex<State>>,
    /// `(container id, chunk)`; `None` ends follows of that container.
    live: broadcast::Sender<(String, Option<LogChunk>)>,
    unreachable: bool,
    podman: bool,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new()
    }
}

fn id_for(n: u32) -> String {
    format!("c{n:0>3}{}", "a".repeat(60))
}

impl FakeEngine {
    pub fn new() -> Self {
        let (live, _) = broadcast::channel(256);
        Self {
            state: Arc::new(Mutex::new(State::default())),
            live,
            unreachable: false,
            podman: false,
        }
    }

    /// An engine whose every call fails as unreachable.
    pub fn unreachable() -> Self {
        Self {
            unreachable: true,
            ..Self::new()
        }
    }

    /// Reports itself as Podman in `version`.
    #[must_use]
    pub fn podman(mut self) -> Self {
        self.podman = true;
        self
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds a container named `name` running `image` in `state`
    /// (`running`, `exited`, ...) with `env` (`KEY=VALUE`). Returns its id.
    pub fn add_container(&self, name: &str, image: &str, state: &str, env: &[&str]) -> String {
        let mut s = self.lock();
        s.next_id += 1;
        let id = id_for(s.next_id);
        let mut labels = BTreeMap::new();
        labels.insert("com.docker.compose.project".to_owned(), "demo".to_owned());
        s.containers.push(FakeContainer {
            summary: ContainerSummary {
                id: id.clone(),
                name: name.to_owned(),
                names: vec![name.to_owned()],
                image: image.to_owned(),
                command: "run".to_owned(),
                created: 1_700_000_000,
                state: state.to_owned(),
                status: state.to_owned(),
                ports: Vec::new(),
                labels,
                compose_project: Some("demo".to_owned()),
                compose_service: None,
            },
            env: env.iter().map(|e| (*e).to_owned()).collect(),
            logs: Vec::new(),
        });
        id
    }

    /// Adds an image tagged `tag`.
    pub fn add_image(&self, tag: &str) {
        let mut s = self.lock();
        let n = s.images.len();
        s.images.push(ImageSummary {
            id: format!("sha256:{n:0>64}"),
            tags: vec![tag.to_owned()],
            digests: Vec::new(),
            size: 1000,
            created: 1_700_000_000 + i64::try_from(n).unwrap_or(0),
            containers: 0,
        });
    }

    /// Appends a log line (with newline) to a container's history.
    pub fn add_log(&self, container: &str, stream: LogStream, text: &str) {
        let mut s = self.lock();
        if let Some(c) = find(&mut s.containers, container) {
            c.logs.push(LogChunk {
                stream,
                bytes: format!("{text}\n").into_bytes(),
            });
        }
    }

    /// Sends a line to followers (and the history).
    pub fn push_log(&self, container: &str, stream: LogStream, text: &str) {
        self.add_log(container, stream, text);
        let id = self
            .id_of(container)
            .unwrap_or_else(|| container.to_owned());
        let _ = self.live.send((
            id,
            Some(LogChunk {
                stream,
                bytes: format!("{text}\n").into_bytes(),
            }),
        ));
    }

    /// Number of follows waiting for lines.
    pub fn followers(&self) -> usize {
        self.live.receiver_count()
    }

    /// The state of a container, if it exists.
    pub fn state_of(&self, container: &str) -> Option<String> {
        let mut s = self.lock();
        find(&mut s.containers, container).map(|c| c.summary.state.clone())
    }

    /// The full id of a container.
    pub fn id_of(&self, container: &str) -> Option<String> {
        let mut s = self.lock();
        find(&mut s.containers, container).map(|c| c.summary.id.clone())
    }

    /// Calls made so far, as `method target` strings.
    pub fn calls(&self) -> Vec<String> {
        self.lock().calls.clone()
    }

    pub fn images(&self) -> Vec<ImageSummary> {
        self.lock().images.clone()
    }

    fn record(&self, call: String) -> Result<(), EngineError> {
        self.lock().calls.push(call);
        if self.unreachable {
            Err(EngineError::unreachable("fake engine is down"))
        } else {
            Ok(())
        }
    }

    fn set_state(&self, container: &str, state: &str) -> Result<String, EngineError> {
        let mut s = self.lock();
        let c = find(&mut s.containers, container)
            .ok_or_else(|| EngineError::not_found(format!("No such container: {container}")))?;
        c.summary.state = state.to_owned();
        c.summary.status = state.to_owned();
        Ok(c.summary.id.clone())
    }
}

fn find<'a>(containers: &'a mut [FakeContainer], key: &str) -> Option<&'a mut FakeContainer> {
    let exact = containers
        .iter()
        .position(|c| c.summary.id == key || c.summary.names.iter().any(|n| n == key));
    let index = exact.or_else(|| {
        let matches: Vec<usize> = containers
            .iter()
            .enumerate()
            .filter(|(_, c)| key.len() >= 3 && c.summary.id.starts_with(key))
            .map(|(i, _)| i)
            .collect();
        (matches.len() == 1).then(|| matches[0])
    })?;
    containers.get_mut(index)
}

fn ready<T: Send + 'static>(
    value: Result<T, EngineError>,
) -> BoxFuture<'static, Result<T, EngineError>> {
    futures::future::ready(value).boxed()
}

impl ContainerEngine for FakeEngine {
    fn version(&self) -> BoxFuture<'static, Result<EngineVersion, EngineError>> {
        let result = self.record("version".into()).map(|()| EngineVersion {
            version: Some(if self.podman { "5.6.0" } else { "28.0.0" }.into()),
            api_version: Some("1.48".into()),
            os: Some("linux".into()),
            arch: Some("arm64".into()),
            platform: Some("Fake Engine".into()),
            podman: self.podman,
        });
        ready(result)
    }

    fn list_containers(
        &self,
        filter: ListFilter,
    ) -> BoxFuture<'static, Result<Vec<ContainerSummary>, EngineError>> {
        let result = self.record("list".into()).map(|()| {
            self.lock()
                .containers
                .iter()
                .map(|c| c.summary.clone())
                .filter(|c| filter.all || c.state == "running")
                .filter(|c| {
                    filter
                        .name
                        .as_ref()
                        .is_none_or(|n| c.name.contains(n.as_str()))
                })
                .filter(|c| filter.status.as_ref().is_none_or(|s| &c.state == s))
                .filter(|c| {
                    filter.labels.iter().all(|l| match l.split_once('=') {
                        Some((k, v)) => c.labels.get(k).is_some_and(|x| x == v),
                        None => c.labels.contains_key(l),
                    })
                })
                .collect()
        });
        ready(result)
    }

    fn inspect_container(&self, container: &str) -> BoxFuture<'static, Result<Value, EngineError>> {
        let result = self.record(format!("inspect {container}")).and_then(|()| {
            let mut s = self.lock();
            let c = find(&mut s.containers, container)
                .ok_or_else(|| EngineError::not_found(format!("No such container: {container}")))?;
            Ok(json!({
                "Id": c.summary.id,
                "Name": format!("/{}", c.summary.name),
                "State": {"Status": c.summary.state, "Running": c.summary.state == "running"},
                "Config": {"Image": c.summary.image, "Env": c.env, "Labels": c.summary.labels},
            }))
        });
        ready(result)
    }

    fn start(&self, container: &str) -> BoxFuture<'static, Result<bool, EngineError>> {
        let result = self.record(format!("start {container}")).and_then(|()| {
            let was = self.state_of(container);
            self.set_state(container, "running")
                .map(|_| was.as_deref() != Some("running"))
        });
        ready(result)
    }

    fn stop(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>> {
        let result = self
            .record(format!("stop {container} {timeout_s:?}"))
            .and_then(|()| {
                let was = self.state_of(container);
                self.set_state(container, "exited")
                    .map(|id| (id, was.as_deref() == Some("running")))
            })
            .map(|(id, changed)| {
                let _ = self.live.send((id, None));
                changed
            });
        ready(result)
    }

    fn restart(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>> {
        let result = self
            .record(format!("restart {container} {timeout_s:?}"))
            .and_then(|()| self.set_state(container, "running").map(|_| true));
        ready(result)
    }

    fn remove(
        &self,
        container: &str,
        force: bool,
        volumes: bool,
    ) -> BoxFuture<'static, Result<(), EngineError>> {
        let result = self
            .record(format!("remove {container} force={force} volumes={volumes}"))
            .and_then(|()| {
                let mut s = self.lock();
                let c = find(&mut s.containers, container).ok_or_else(|| {
                    EngineError::not_found(format!("No such container: {container}"))
                })?;
                if c.summary.state == "running" && !force {
                    return Err(EngineError::conflict(format!(
                        "cannot remove container \"/{}\": container is running: stop the container before removing or force remove",
                        c.summary.name
                    )));
                }
                let id = c.summary.id.clone();
                s.containers.retain(|c| c.summary.id != id);
                Ok(())
            });
        ready(result)
    }

    fn logs(
        &self,
        container: &str,
        options: LogOptions,
    ) -> BoxStream<'static, Result<LogChunk, EngineError>> {
        if let Err(e) = self.record(format!("logs {container} follow={}", options.follow)) {
            return stream::once(async move { Err(e) }).boxed();
        }
        let (id, history, running) = {
            let mut s = self.lock();
            match find(&mut s.containers, container) {
                Some(c) => (
                    c.summary.id.clone(),
                    c.logs.clone(),
                    c.summary.state == "running",
                ),
                None => {
                    let e = EngineError::not_found(format!("No such container: {container}"));
                    return stream::once(async move { Err(e) }).boxed();
                }
            }
        };
        let tail = options
            .tail
            .map_or(history.len(), |t| usize::try_from(t).unwrap_or(usize::MAX));
        let start = history.len().saturating_sub(tail);
        let past = stream::iter(history.into_iter().skip(start).map(Ok));
        if !options.follow || !running {
            return past.boxed();
        }
        let rx = self.live.subscribe();
        let live = stream::unfold(rx, move |mut rx| {
            let id = id.clone();
            async move {
                loop {
                    match rx.recv().await {
                        Ok((target, Some(chunk))) if target == id => return Some((Ok(chunk), rx)),
                        Ok((target, None)) if target == id => return None,
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return None,
                    }
                }
            }
        });
        past.chain(live).boxed()
    }

    fn stats(&self, container: &str) -> BoxFuture<'static, Result<StatsSample, EngineError>> {
        let result = self.record(format!("stats {container}")).and_then(|()| {
            let mut s = self.lock();
            let c = find(&mut s.containers, container)
                .ok_or_else(|| EngineError::not_found(format!("No such container: {container}")))?;
            if c.summary.state != "running" {
                return Err(EngineError::conflict("container is not running"));
            }
            Ok(StatsSample {
                id: c.summary.id.clone(),
                name: c.summary.name.clone(),
                cpu_percent: 12.5,
                memory_usage: 50 * 1024 * 1024,
                memory_limit: 1024 * 1024 * 1024,
                memory_percent: 4.8828125,
                net_rx_bytes: 1000,
                net_tx_bytes: 2000,
                block_read_bytes: 0,
                block_write_bytes: 4096,
                pids: 4,
            })
        });
        ready(result)
    }

    fn exec(
        &self,
        container: &str,
        spec: ExecSpec,
    ) -> BoxFuture<'static, Result<ExecOutput, EngineError>> {
        let result = self
            .record(format!("exec {container} {}", spec.command.join(" ")))
            .and_then(|()| {
                let mut s = self.lock();
                let c = find(&mut s.containers, container).ok_or_else(|| {
                    EngineError::not_found(format!("No such container: {container}"))
                })?;
                if c.summary.state != "running" {
                    return Err(EngineError::conflict(format!(
                        "container {} is not running",
                        c.summary.id
                    )));
                }
                Ok(())
            });
        if let Err(e) = result {
            return ready(Err(e));
        }
        match spec.command.first().map(String::as_str) {
            Some("sleep") => futures::future::pending().boxed(),
            Some("false") => ready(Ok(ExecOutput {
                exit_code: Some(1),
                stdout: Vec::new(),
                stderr: b"failed\n".to_vec(),
                truncated: false,
            })),
            _ => {
                let mut line = spec.command.join(" ");
                for e in &spec.env {
                    line.push(' ');
                    line.push_str(e);
                }
                line.push('\n');
                let mut stdout = line.into_bytes();
                let truncated = stdout.len() > spec.max_output_bytes;
                stdout.truncate(spec.max_output_bytes);
                ready(Ok(ExecOutput {
                    exit_code: Some(0),
                    stdout,
                    stderr: Vec::new(),
                    truncated,
                }))
            }
        }
    }

    fn list_images(&self) -> BoxFuture<'static, Result<Vec<ImageSummary>, EngineError>> {
        let result = self.record("images".into()).map(|()| self.images());
        ready(result)
    }

    fn pull_image(
        &self,
        image: &str,
        _platform: Option<&str>,
    ) -> BoxStream<'static, Result<PullProgress, EngineError>> {
        if let Err(e) = self.record(format!("pull {image}")) {
            return stream::once(async move { Err(e) }).boxed();
        }
        if image.starts_with("missing/") {
            let e = EngineError::not_found(format!("pull access denied for {image}"));
            return stream::once(async move { Err(e) }).boxed();
        }
        let tag = crate::docker::with_default_tag(image);
        self.add_image(&tag);
        let layer =
            |id: &str, status: &str, current: Option<i64>, total: Option<i64>| PullProgress {
                layer: Some(id.to_owned()),
                status: status.to_owned(),
                current,
                total,
            };
        let events = vec![
            layer("aaaaaaaaaaaa", "Pulling fs layer", None, None),
            layer("bbbbbbbbbbbb", "Pulling fs layer", None, None),
            layer("aaaaaaaaaaaa", "Downloading", Some(50), Some(100)),
            layer("bbbbbbbbbbbb", "Downloading", Some(100), Some(300)),
            layer("aaaaaaaaaaaa", "Pull complete", None, None),
            layer("bbbbbbbbbbbb", "Pull complete", None, None),
            PullProgress {
                layer: None,
                status: format!("Status: Downloaded newer image for {tag}"),
                current: None,
                total: None,
            },
        ];
        stream::iter(events.into_iter().map(Ok)).boxed()
    }

    fn remove_image(
        &self,
        image: &str,
        force: bool,
    ) -> BoxFuture<'static, Result<(), EngineError>> {
        let result = self
            .record(format!("remove_image {image} force={force}"))
            .and_then(|()| {
                let mut s = self.lock();
                let before = s.images.len();
                s.images
                    .retain(|i| i.id != image && !i.tags.iter().any(|t| t == image));
                if s.images.len() == before {
                    Err(EngineError::not_found(format!("No such image: {image}")))
                } else {
                    Ok(())
                }
            });
        ready(result)
    }

    fn has_image(&self, image: &str) -> BoxFuture<'static, Result<bool, EngineError>> {
        let tag = crate::docker::with_default_tag(image);
        let result = self
            .record(format!("has_image {tag}"))
            .map(|()| self.images().iter().any(|i| i.tags.contains(&tag)));
        ready(result)
    }

    fn run(&self, spec: RunSpec) -> BoxFuture<'static, Result<(String, Vec<String>), EngineError>> {
        let result = self.record(format!("run {}", spec.image)).map(|()| {
            let name = spec
                .name
                .clone()
                .unwrap_or_else(|| "brave_turing".to_owned());
            let env: Vec<&str> = spec.env.iter().map(String::as_str).collect();
            let id = self.add_container(&name, &spec.image, "running", &env);
            let mut s = self.lock();
            if let Some(c) = find(&mut s.containers, &id) {
                c.summary.labels.extend(spec.labels.clone());
            }
            (id, Vec::new())
        });
        ready(result)
    }
}
