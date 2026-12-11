//! [`DockerEngine`]: [`ContainerEngine`] over the Docker Engine API with
//! bollard. Podman's Docker-compatible API is the same code.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::time::Duration;

use bollard::Docker;
use bollard::container::{LogOutput, StartContainerResult, StopContainerResult};
use bollard::errors::Error as BollardError;
use bollard::exec::{CreateExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, ContainerStatsResponse, HostConfig, PortBinding, SystemVersion,
};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, InspectContainerOptions, ListContainersOptions,
    ListImagesOptions, LogsOptions, RemoveContainerOptions, RemoveImageOptions,
    RestartContainerOptions, StatsOptions, StopContainerOptions,
};
use futures::future::{BoxFuture, FutureExt};
use futures::stream::{BoxStream, StreamExt, TryStreamExt};
use serde_json::Value;

use crate::engine::{
    ContainerEngine, ContainerSummary, EngineError, EngineErrorKind, EngineVersion, ExecOutput,
    ExecSpec, ImageSummary, ListFilter, LogChunk, LogOptions, LogStream, Port, PullProgress,
    RunSpec, StatsSample,
};

/// How long a request may take to get its response headers. Streams (logs,
/// pulls) are not limited once they started.
const REQUEST_TIMEOUT_S: u64 = 120;

/// A Docker Engine API endpoint.
#[derive(Clone)]
pub struct DockerEngine {
    docker: Docker,
    host: String,
}

impl fmt::Debug for DockerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DockerEngine")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}

impl DockerEngine {
    /// A client for `host`: `unix:///path`, a bare socket path, `tcp://h:p`,
    /// `http://h:p` or (Windows) `npipe://...`. Connecting is lazy; this only
    /// fails for an unsupported scheme or a missing socket file.
    pub fn connect(host: &str) -> Result<Self, EngineError> {
        let normalized = if host.starts_with('/') {
            format!("unix://{host}")
        } else {
            host.to_owned()
        };
        let docker = Docker::connect_with_host(&normalized)
            .map_err(|e| map_error(&e))?
            .with_timeout(Duration::from_secs(REQUEST_TIMEOUT_S));
        Ok(Self {
            docker,
            host: normalized,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }
}

/// Maps a bollard error to an [`EngineError`]. Messages from the engine are
/// kept; transport errors say what failed.
pub(crate) fn map_error(error: &BollardError) -> EngineError {
    match error {
        BollardError::DockerResponseServerError {
            status_code,
            message,
        } => {
            let kind = match status_code {
                404 => EngineErrorKind::NotFound,
                409 => EngineErrorKind::Conflict,
                400 => EngineErrorKind::Invalid,
                _ => EngineErrorKind::Failed,
            };
            EngineError::new(kind, message.trim().to_owned())
        }
        BollardError::SocketNotFoundError(path) => {
            EngineError::unreachable(format!("no engine socket at {path}"))
        }
        BollardError::RequestTimeoutError => {
            EngineError::unreachable("the engine did not answer in time")
        }
        BollardError::HyperLegacyError { .. }
        | BollardError::IOError { .. }
        | BollardError::HttpClientError { .. }
        | BollardError::UnsupportedURISchemeError { .. } => {
            EngineError::unreachable(format!("cannot reach the engine: {error}"))
        }
        other => EngineError::failed(other.to_string()),
    }
}

fn not_found_hint(container: &str) -> impl Fn(EngineError) -> EngineError + '_ {
    move |e| {
        if e.kind == EngineErrorKind::NotFound {
            EngineError::not_found(format!("no container {container:?}: {}", e.message))
        } else {
            e
        }
    }
}

/// `image` with `:latest` added when it names neither a tag nor a digest
/// (the API pulls every tag of a repository without one).
pub(crate) fn with_default_tag(image: &str) -> String {
    if image.contains('@') {
        return image.to_owned();
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    if last.contains(':') {
        image.to_owned()
    } else {
        format!("{image}:latest")
    }
}

fn version_of(v: SystemVersion) -> EngineVersion {
    let podman = v
        .components
        .as_deref()
        .unwrap_or_default()
        .iter()
        .any(|c| c.name.to_ascii_lowercase().contains("podman"));
    EngineVersion {
        version: v.version,
        api_version: v.api_version,
        os: v.os,
        arch: v.arch,
        platform: v.platform.map(|p| p.name).filter(|n| !n.is_empty()),
        podman,
    }
}

fn enum_str<T: serde::Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        _ => String::new(),
    }
}

fn summary_of(c: bollard::models::ContainerSummary) -> ContainerSummary {
    let names: Vec<String> = c
        .names
        .unwrap_or_default()
        .into_iter()
        .map(|n| n.trim_start_matches('/').to_owned())
        .collect();
    let labels: BTreeMap<String, String> = c.labels.unwrap_or_default().into_iter().collect();
    let mut ports: Vec<Port> = c
        .ports
        .unwrap_or_default()
        .into_iter()
        .map(|p| Port {
            private: p.private_port,
            public: p.public_port,
            ip: p.ip.filter(|ip| !ip.is_empty()),
            protocol: p
                .typ
                .as_ref()
                .map(enum_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "tcp".to_owned()),
        })
        .collect();
    ports.sort_by(|a, b| (a.private, a.public, &a.ip).cmp(&(b.private, b.public, &b.ip)));
    // Docker lists a port once per address family; keep one.
    ports.dedup_by(|a, b| {
        a.private == b.private && a.public == b.public && a.protocol == b.protocol
    });
    ContainerSummary {
        id: c.id.unwrap_or_default(),
        name: names.first().cloned().unwrap_or_default(),
        names,
        image: c.image.unwrap_or_default(),
        command: c.command.unwrap_or_default(),
        created: c.created.unwrap_or_default(),
        state: c.state.as_ref().map(enum_str).unwrap_or_default(),
        status: c.status.unwrap_or_default(),
        ports,
        compose_project: labels.get("com.docker.compose.project").cloned(),
        compose_service: labels.get("com.docker.compose.service").cloned(),
        labels,
    }
}

/// CPU, memory, network and block I/O like `docker stats` computes them.
pub(crate) fn stats_of(s: &ContainerStatsResponse) -> StatsSample {
    let cpu = s.cpu_stats.as_ref();
    let pre = s.precpu_stats.as_ref();
    let total = |c: Option<&bollard::models::ContainerCpuStats>| {
        c.and_then(|c| c.cpu_usage.as_ref())
            .and_then(|u| u.total_usage)
            .unwrap_or(0)
    };
    let system = |c: Option<&bollard::models::ContainerCpuStats>| {
        c.and_then(|c| c.system_cpu_usage).unwrap_or(0)
    };
    let cpu_delta = total(cpu).saturating_sub(total(pre)) as f64;
    let system_delta = system(cpu).saturating_sub(system(pre)) as f64;
    let online = cpu
        .and_then(|c| c.online_cpus)
        .map(f64::from)
        .or_else(|| {
            cpu.and_then(|c| c.cpu_usage.as_ref())
                .and_then(|u| u.percpu_usage.as_ref())
                .map(|p| p.len() as f64)
        })
        .unwrap_or(1.0);
    let cpu_percent = if system_delta > 0.0 && cpu_delta > 0.0 {
        cpu_delta / system_delta * online * 100.0
    } else {
        0.0
    };

    let memory = s.memory_stats.as_ref();
    let raw_usage = memory.and_then(|m| m.usage).unwrap_or(0);
    let cache = memory
        .and_then(|m| m.stats.as_ref())
        .and_then(|st| {
            st.get("inactive_file")
                .or_else(|| st.get("total_inactive_file"))
        })
        .copied()
        .unwrap_or(0);
    let memory_usage = if cache < raw_usage {
        raw_usage - cache
    } else {
        raw_usage
    };
    let memory_limit = memory.and_then(|m| m.limit).unwrap_or(0);
    let memory_percent = if memory_limit > 0 {
        memory_usage as f64 / memory_limit as f64 * 100.0
    } else {
        0.0
    };

    let (mut rx, mut tx) = (0, 0);
    for net in s.networks.iter().flat_map(HashMap::values) {
        rx += net.rx_bytes.unwrap_or(0);
        tx += net.tx_bytes.unwrap_or(0);
    }
    let (mut read, mut write) = (0, 0);
    for entry in s
        .blkio_stats
        .as_ref()
        .and_then(|b| b.io_service_bytes_recursive.as_ref())
        .into_iter()
        .flatten()
    {
        match entry.op.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("read") => read += entry.value.unwrap_or(0),
            Some("write") => write += entry.value.unwrap_or(0),
            _ => {}
        }
    }
    StatsSample {
        id: s.id.clone().unwrap_or_default(),
        name: s
            .name
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_owned(),
        cpu_percent,
        memory_usage,
        memory_limit,
        memory_percent,
        net_rx_bytes: rx,
        net_tx_bytes: tx,
        block_read_bytes: read,
        block_write_bytes: write,
        pids: s.pids_stats.as_ref().and_then(|p| p.current).unwrap_or(0),
    }
}

fn chunk_of(output: LogOutput) -> Option<LogChunk> {
    let (stream, message) = match output {
        LogOutput::StdOut { message } => (LogStream::Stdout, message),
        LogOutput::StdErr { message } => (LogStream::Stderr, message),
        LogOutput::Console { message } => (LogStream::Console, message),
        LogOutput::StdIn { .. } => return None,
    };
    Some(LogChunk {
        stream,
        bytes: message.to_vec(),
    })
}

impl ContainerEngine for DockerEngine {
    fn version(&self) -> BoxFuture<'static, Result<EngineVersion, EngineError>> {
        let docker = self.docker.clone();
        async move {
            docker
                .version()
                .await
                .map(version_of)
                .map_err(|e| map_error(&e))
        }
        .boxed()
    }

    fn list_containers(
        &self,
        filter: ListFilter,
    ) -> BoxFuture<'static, Result<Vec<ContainerSummary>, EngineError>> {
        let docker = self.docker.clone();
        async move {
            let mut filters: HashMap<String, Vec<String>> = HashMap::new();
            if let Some(name) = filter.name {
                filters.insert("name".into(), vec![name]);
            }
            if !filter.labels.is_empty() {
                filters.insert("label".into(), filter.labels);
            }
            if let Some(status) = filter.status {
                filters.insert("status".into(), vec![status]);
            }
            let options = ListContainersOptions {
                all: filter.all,
                filters: (!filters.is_empty()).then_some(filters),
                ..Default::default()
            };
            let list = docker
                .list_containers(Some(options))
                .await
                .map_err(|e| map_error(&e))?;
            Ok(list.into_iter().map(summary_of).collect())
        }
        .boxed()
    }

    fn inspect_container(&self, container: &str) -> BoxFuture<'static, Result<Value, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let details = docker
                .inspect_container(&container, None::<InspectContainerOptions>)
                .await
                .map_err(|e| not_found_hint(&container)(map_error(&e)))?;
            serde_json::to_value(details)
                .map_err(|e| EngineError::failed(format!("cannot encode the inspect output: {e}")))
        }
        .boxed()
    }

    fn start(&self, container: &str) -> BoxFuture<'static, Result<bool, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            docker
                .start_container(&container, None)
                .await
                .map(|r| r == StartContainerResult::Started)
                .map_err(|e| not_found_hint(&container)(map_error(&e)))
        }
        .boxed()
    }

    fn stop(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let options = StopContainerOptions {
                t: timeout_s,
                ..Default::default()
            };
            docker
                .stop_container(&container, Some(options))
                .await
                .map(|r| r == StopContainerResult::Stopped)
                .map_err(|e| not_found_hint(&container)(map_error(&e)))
        }
        .boxed()
    }

    fn restart(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let options = RestartContainerOptions {
                t: timeout_s,
                ..Default::default()
            };
            docker
                .restart_container(&container, Some(options))
                .await
                .map(|()| true)
                .map_err(|e| not_found_hint(&container)(map_error(&e)))
        }
        .boxed()
    }

    fn remove(
        &self,
        container: &str,
        force: bool,
        volumes: bool,
    ) -> BoxFuture<'static, Result<(), EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let options = RemoveContainerOptions {
                force,
                v: volumes,
                ..Default::default()
            };
            docker
                .remove_container(&container, Some(options))
                .await
                .map_err(|e| not_found_hint(&container)(map_error(&e)))
        }
        .boxed()
    }

    fn logs(
        &self,
        container: &str,
        options: LogOptions,
    ) -> BoxStream<'static, Result<LogChunk, EngineError>> {
        let container_name = container.to_owned();
        let options = LogsOptions {
            follow: options.follow,
            stdout: true,
            stderr: true,
            since: options
                .since
                .map_or(0, |s| i32::try_from(s).unwrap_or(i32::MAX)),
            timestamps: options.timestamps,
            tail: options
                .tail
                .map_or_else(|| "all".to_owned(), |n| n.to_string()),
            ..Default::default()
        };
        self.docker
            .logs(container, Some(options))
            .map_err(move |e| not_found_hint(&container_name)(map_error(&e)))
            .try_filter_map(|output| futures::future::ready(Ok(chunk_of(output))))
            .boxed()
    }

    fn stats(&self, container: &str) -> BoxFuture<'static, Result<StatsSample, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let options = StatsOptions {
                stream: false,
                one_shot: false,
            };
            let mut stream = docker.stats(&container, Some(options));
            match stream.next().await {
                Some(Ok(sample)) => {
                    let mut sample = stats_of(&sample);
                    if sample.name.is_empty() {
                        sample.name.clone_from(&container);
                    }
                    Ok(sample)
                }
                Some(Err(e)) => Err(not_found_hint(&container)(map_error(&e))),
                None => Err(EngineError::failed(format!(
                    "the engine sent no stats for {container:?}"
                ))),
            }
        }
        .boxed()
    }

    fn exec(
        &self,
        container: &str,
        spec: ExecSpec,
    ) -> BoxFuture<'static, Result<ExecOutput, EngineError>> {
        let docker = self.docker.clone();
        let container = container.to_owned();
        async move {
            let create = CreateExecOptions {
                attach_stdout: Some(true),
                attach_stderr: Some(true),
                attach_stdin: Some(false),
                tty: Some(false),
                cmd: Some(spec.command.clone()),
                env: (!spec.env.is_empty()).then(|| spec.env.clone()),
                working_dir: spec.workdir.clone(),
                user: spec.user.clone(),
                ..Default::default()
            };
            let exec = docker
                .create_exec(&container, create)
                .await
                .map_err(|e| not_found_hint(&container)(map_error(&e)))?;
            let started = docker
                .start_exec(
                    &exec.id,
                    Some(StartExecOptions {
                        detach: false,
                        tty: false,
                        output_capacity: None,
                    }),
                )
                .await
                .map_err(|e| map_error(&e))?;
            let mut out = ExecOutput::default();
            if let StartExecResults::Attached { mut output, .. } = started {
                while let Some(chunk) = output.next().await {
                    let chunk = chunk.map_err(|e| map_error(&e))?;
                    let Some(chunk) = chunk_of(chunk) else {
                        continue;
                    };
                    let target = match chunk.stream {
                        LogStream::Stderr => &mut out.stderr,
                        LogStream::Stdout | LogStream::Console => &mut out.stdout,
                    };
                    let room = spec.max_output_bytes.saturating_sub(target.len());
                    if chunk.bytes.len() > room {
                        out.truncated = true;
                    }
                    target.extend_from_slice(&chunk.bytes[..chunk.bytes.len().min(room)]);
                }
            }
            let inspect = docker
                .inspect_exec(&exec.id)
                .await
                .map_err(|e| map_error(&e))?;
            out.exit_code = inspect.exit_code;
            Ok(out)
        }
        .boxed()
    }

    fn list_images(&self) -> BoxFuture<'static, Result<Vec<ImageSummary>, EngineError>> {
        let docker = self.docker.clone();
        async move {
            let images = docker
                .list_images(Some(ListImagesOptions::default()))
                .await
                .map_err(|e| map_error(&e))?;
            Ok(images
                .into_iter()
                .map(|i| ImageSummary {
                    id: i.id,
                    tags: i
                        .repo_tags
                        .into_iter()
                        .filter(|t| t != "<none>:<none>")
                        .collect(),
                    digests: i
                        .repo_digests
                        .into_iter()
                        .filter(|d| d != "<none>@<none>")
                        .collect(),
                    size: i.size,
                    created: i.created,
                    containers: i.containers,
                })
                .collect())
        }
        .boxed()
    }

    fn pull_image(
        &self,
        image: &str,
        platform: Option<&str>,
    ) -> BoxStream<'static, Result<PullProgress, EngineError>> {
        let options = CreateImageOptions {
            from_image: Some(with_default_tag(image)),
            platform: platform.unwrap_or_default().to_owned(),
            ..Default::default()
        };
        let image = image.to_owned();
        self.docker
            .create_image(Some(options), None, None)
            .map(move |item| match item {
                Ok(info) => {
                    if let Some(error) = info.error_detail.and_then(|d| d.message) {
                        return Err(EngineError::failed(format!("cannot pull {image}: {error}")));
                    }
                    let detail = info.progress_detail.unwrap_or_default();
                    Ok(PullProgress {
                        layer: info.id,
                        status: info.status.unwrap_or_default(),
                        current: detail.current,
                        total: detail.total,
                    })
                }
                Err(e) => {
                    let e = map_error(&e);
                    if e.kind == EngineErrorKind::NotFound {
                        Err(EngineError::not_found(format!(
                            "cannot pull {image}: {}",
                            e.message
                        )))
                    } else {
                        Err(e)
                    }
                }
            })
            .boxed()
    }

    fn remove_image(
        &self,
        image: &str,
        force: bool,
    ) -> BoxFuture<'static, Result<(), EngineError>> {
        let docker = self.docker.clone();
        let image = image.to_owned();
        async move {
            let options = RemoveImageOptions {
                force,
                ..Default::default()
            };
            docker
                .remove_image(&image, Some(options), None)
                .await
                .map(drop)
                .map_err(|e| {
                    let e = map_error(&e);
                    if e.kind == EngineErrorKind::NotFound {
                        EngineError::not_found(format!("no image {image:?}: {}", e.message))
                    } else {
                        e
                    }
                })
        }
        .boxed()
    }

    fn has_image(&self, image: &str) -> BoxFuture<'static, Result<bool, EngineError>> {
        let docker = self.docker.clone();
        let image = with_default_tag(image);
        async move {
            match docker
                .inspect_image(
                    &image,
                    None::<bollard::query_parameters::InspectImageOptions>,
                )
                .await
            {
                Ok(_) => Ok(true),
                Err(e) => {
                    let e = map_error(&e);
                    if e.kind == EngineErrorKind::NotFound {
                        Ok(false)
                    } else {
                        Err(e)
                    }
                }
            }
        }
        .boxed()
    }

    fn run(&self, spec: RunSpec) -> BoxFuture<'static, Result<(String, Vec<String>), EngineError>> {
        let docker = self.docker.clone();
        async move {
            let mut bindings: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
            let mut exposed = Vec::new();
            for p in &spec.ports {
                let key = format!("{}/{}", p.container_port, p.protocol);
                exposed.push(key.clone());
                bindings
                    .entry(key)
                    .or_insert_with(|| Some(Vec::new()))
                    .get_or_insert_with(Vec::new)
                    .push(PortBinding {
                        host_ip: p.host_ip.clone(),
                        host_port: p.host_port.map(|h| h.to_string()),
                    });
            }
            let body = ContainerCreateBody {
                image: Some(with_default_tag(&spec.image)),
                cmd: spec.command.clone(),
                env: (!spec.env.is_empty()).then(|| spec.env.clone()),
                labels: (!spec.labels.is_empty())
                    .then(|| spec.labels.clone().into_iter().collect()),
                exposed_ports: (!exposed.is_empty()).then_some(exposed),
                host_config: Some(HostConfig {
                    port_bindings: (!bindings.is_empty()).then_some(bindings),
                    auto_remove: spec.auto_remove.then_some(true),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let options = CreateContainerOptions {
                name: spec.name.clone(),
                ..Default::default()
            };
            let created = docker
                .create_container(Some(options), body)
                .await
                .map_err(|e| map_error(&e))?;
            docker
                .start_container(&created.id, None)
                .await
                .map_err(|e| map_error(&e))?;
            Ok((created.id, created.warnings))
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_tags() {
        assert_eq!(with_default_tag("nginx"), "nginx:latest");
        assert_eq!(with_default_tag("nginx:1.27"), "nginx:1.27");
        assert_eq!(
            with_default_tag("localhost:5000/app"),
            "localhost:5000/app:latest"
        );
        assert_eq!(
            with_default_tag("ghcr.io/o/app@sha256:abc"),
            "ghcr.io/o/app@sha256:abc"
        );
    }

    #[test]
    fn stats_like_docker() {
        let raw: ContainerStatsResponse = serde_json::from_value(json!({
            "id": "abc", "name": "/web",
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 2000, "online_cpus": 2},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 1000, "limit": 4000, "stats": {"inactive_file": 200}},
            "networks": {"eth0": {"rx_bytes": 10, "tx_bytes": 20}, "eth1": {"rx_bytes": 1, "tx_bytes": 2}},
            "blkio_stats": {"io_service_bytes_recursive": [
                {"major": 8, "minor": 0, "op": "read", "value": 5},
                {"major": 8, "minor": 0, "op": "Write", "value": 7}
            ]},
            "pids_stats": {"current": 3}
        }))
        .unwrap();
        let s = stats_of(&raw);
        assert_eq!(s.name, "web");
        assert!((s.cpu_percent - 40.0).abs() < 1e-9, "{}", s.cpu_percent);
        assert_eq!(s.memory_usage, 800);
        assert!((s.memory_percent - 20.0).abs() < 1e-9);
        assert_eq!((s.net_rx_bytes, s.net_tx_bytes), (11, 22));
        assert_eq!((s.block_read_bytes, s.block_write_bytes), (5, 7));
        assert_eq!(s.pids, 3);
    }

    #[test]
    fn bare_socket_paths_become_unix_urls() {
        let dir = tempfile::tempdir().unwrap();
        // Missing socket: bollard checks the file exists.
        let missing = dir.path().join("nope.sock");
        let err = DockerEngine::connect(missing.to_str().unwrap()).unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::Unreachable);
        assert!(err.message.contains("nope.sock"), "{}", err.message);
        let err = DockerEngine::connect("ftp://x").unwrap_err();
        assert_eq!(err.kind, EngineErrorKind::Unreachable);
        assert_eq!(
            DockerEngine::connect("tcp://127.0.0.1:1").unwrap().host(),
            "tcp://127.0.0.1:1"
        );
    }
}
