//! The [`ContainerEngine`] trait and the small types it speaks. Actions only
//! see this trait; [`DockerEngine`](crate::DockerEngine) implements it with
//! bollard and tests use `FakeEngine`.

use std::collections::BTreeMap;
use std::fmt;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What went wrong talking to an engine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EngineError {
    pub kind: EngineErrorKind,
    pub message: String,
}

/// The class of an [`EngineError`]; mapped to an action error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorKind {
    /// 404: no such container or image.
    NotFound,
    /// 409: e.g. removing a running container without `force`.
    Conflict,
    /// 400: the engine rejected the input.
    Invalid,
    /// No socket, connection refused, timeout.
    Unreachable,
    /// Anything else (5xx, a malformed answer).
    Failed,
}

impl EngineError {
    pub fn new(kind: EngineErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(EngineErrorKind::NotFound, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(EngineErrorKind::Conflict, message)
    }

    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(EngineErrorKind::Unreachable, message)
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(EngineErrorKind::Failed, message)
    }
}

/// `/version` of an engine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EngineVersion {
    /// The engine's version, e.g. `28.3.0` or `5.6.1` (Podman).
    pub version: Option<String>,
    pub api_version: Option<String>,
    pub os: Option<String>,
    pub arch: Option<String>,
    /// The platform name, e.g. `Docker Desktop 4.43.0 (199162)`.
    pub platform: Option<String>,
    /// Whether a component is `Podman Engine`.
    pub podman: bool,
}

/// Which containers [`ContainerEngine::list_containers`] returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    /// Include stopped containers.
    pub all: bool,
    /// Engine `name` filter (substring match).
    pub name: Option<String>,
    /// Engine `label` filters: `key` or `key=value`, all must match.
    pub labels: Vec<String>,
    /// Engine `status` filter: `running`, `exited`, `created`, `paused`, ...
    pub status: Option<String>,
}

/// A published or exposed port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Port {
    /// The port inside the container.
    pub private: u16,
    /// The host port, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public: Option<u16>,
    /// The host address, when published.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
    /// `tcp`, `udp` or `sctp`.
    pub protocol: String,
}

/// One container, as `container.list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ContainerSummary {
    /// The full id.
    pub id: String,
    /// The primary name, without the leading `/`.
    pub name: String,
    /// Every name, without the leading `/`.
    pub names: Vec<String>,
    pub image: String,
    pub command: String,
    /// Unix seconds.
    pub created: i64,
    /// `created`, `running`, `paused`, `restarting`, `exited`, `removing`
    /// or `dead`.
    pub state: String,
    /// The engine's human status, e.g. `Up 3 minutes (healthy)`.
    pub status: String,
    pub ports: Vec<Port>,
    pub labels: BTreeMap<String, String>,
    /// The `com.docker.compose.project` label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose_project: Option<String>,
    /// The `com.docker.compose.service` label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose_service: Option<String>,
}

/// Options of [`ContainerEngine::logs`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LogOptions {
    pub follow: bool,
    /// Lines from the end; `None` for all.
    pub tail: Option<u64>,
    /// Unix seconds; only newer lines.
    pub since: Option<i64>,
    pub timestamps: bool,
}

/// Which stream a [`LogChunk`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LogStream {
    Stdout,
    Stderr,
    /// A TTY container's single stream.
    Console,
}

impl LogStream {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
            Self::Console => "console",
        }
    }
}

/// A piece of container output: usually one line, with its newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogChunk {
    pub stream: LogStream,
    pub bytes: Vec<u8>,
}

/// One resource sample of a container.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StatsSample {
    pub id: String,
    pub name: String,
    /// CPU use since the previous sample, in percent of one CPU times the
    /// number of CPUs (like `docker stats`: 200% = two CPUs busy).
    pub cpu_percent: f64,
    /// Bytes, excluding the page cache.
    pub memory_usage: u64,
    pub memory_limit: u64,
    pub memory_percent: f64,
    pub net_rx_bytes: u64,
    pub net_tx_bytes: u64,
    pub block_read_bytes: u64,
    pub block_write_bytes: u64,
    pub pids: u64,
}

/// A command for [`ContainerEngine::exec`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecSpec {
    pub command: Vec<String>,
    /// `KEY=VALUE` pairs.
    pub env: Vec<String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    /// Stop collecting output after this many bytes per stream.
    pub max_output_bytes: usize,
}

/// What an exec printed and how it ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// `None` if the engine didn't report one.
    pub exit_code: Option<i64>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Output beyond `max_output_bytes` was dropped.
    pub truncated: bool,
}

/// One image, as `image.list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ImageSummary {
    pub id: String,
    /// `repo:tag` references; empty for dangling images.
    pub tags: Vec<String>,
    pub digests: Vec<String>,
    /// Bytes.
    pub size: i64,
    /// Unix seconds.
    pub created: i64,
    /// Containers using it; `-1` if the engine didn't count.
    pub containers: i64,
}

/// One update from [`ContainerEngine::pull_image`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullProgress {
    /// The layer id, if the update is about a layer.
    pub layer: Option<String>,
    /// `Pulling fs layer`, `Downloading`, `Pull complete`, `Digest: ...`, ...
    pub status: String,
    pub current: Option<i64>,
    pub total: Option<i64>,
}

/// A container to create and start ([`ContainerEngine::run`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSpec {
    pub image: String,
    pub name: Option<String>,
    /// Overrides the image's command.
    pub command: Option<Vec<String>>,
    /// `KEY=VALUE` pairs.
    pub env: Vec<String>,
    /// Published ports.
    pub ports: Vec<PortMapping>,
    pub labels: BTreeMap<String, String>,
    /// Remove the container when it exits.
    pub auto_remove: bool,
}

/// `[ip:]host:container[/protocol]`, parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMapping {
    pub host_ip: Option<String>,
    pub host_port: Option<u16>,
    pub container_port: u16,
    pub protocol: String,
}

impl PortMapping {
    /// Parses `8080:80`, `127.0.0.1:8080:80`, `80`, `5353:53/udp`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let (ports, protocol) = match spec.rsplit_once('/') {
            Some((ports, proto)) if matches!(proto, "tcp" | "udp" | "sctp") => (ports, proto),
            Some((_, proto)) => return Err(format!("unknown protocol {proto:?} in {spec:?}")),
            None => (spec, "tcp"),
        };
        let parts: Vec<&str> = ports.split(':').collect();
        let port = |s: &str| {
            s.parse::<u16>()
                .map_err(|_| format!("bad port {s:?} in {spec:?}"))
        };
        let (host_ip, host_port, container_port) = match parts.as_slice() {
            [c] => (None, None, port(c)?),
            [h, c] => (None, Some(port(h)?), port(c)?),
            [ip, h, c] => (
                Some((*ip).to_owned()),
                if h.is_empty() { None } else { Some(port(h)?) },
                port(c)?,
            ),
            _ => return Err(format!("bad port mapping {spec:?}")),
        };
        Ok(Self {
            host_ip,
            host_port,
            container_port,
            protocol: protocol.to_owned(),
        })
    }
}

/// A container engine speaking (a subset of) the Docker Engine API.
///
/// Every method returns a `'static` future or stream, so implementations
/// clone what they need (bollard's client is a cheap `Arc`). Containers are
/// named by id, unique id prefix or name; images by reference or id.
pub trait ContainerEngine: Send + Sync + 'static {
    /// `/version`; also the reachability check.
    fn version(&self) -> BoxFuture<'static, Result<EngineVersion, EngineError>>;

    fn list_containers(
        &self,
        filter: ListFilter,
    ) -> BoxFuture<'static, Result<Vec<ContainerSummary>, EngineError>>;

    /// The engine's inspect JSON, unchanged (secrets are masked by the
    /// action, not here).
    fn inspect_container(&self, container: &str) -> BoxFuture<'static, Result<Value, EngineError>>;

    /// Starts a container; `false` if it was already running.
    fn start(&self, container: &str) -> BoxFuture<'static, Result<bool, EngineError>>;

    /// Stops with SIGTERM, then SIGKILL after `timeout_s` (the engine's
    /// default if `None`); `false` if it was already stopped.
    fn stop(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>>;

    /// Restarts a container (always a change).
    fn restart(
        &self,
        container: &str,
        timeout_s: Option<i32>,
    ) -> BoxFuture<'static, Result<bool, EngineError>>;

    fn remove(
        &self,
        container: &str,
        force: bool,
        volumes: bool,
    ) -> BoxFuture<'static, Result<(), EngineError>>;

    /// Output chunks; with `follow`, until the container stops or the stream
    /// is dropped.
    fn logs(
        &self,
        container: &str,
        options: LogOptions,
    ) -> BoxStream<'static, Result<LogChunk, EngineError>>;

    /// One sample (the engine waits about a second to compute CPU use).
    fn stats(&self, container: &str) -> BoxFuture<'static, Result<StatsSample, EngineError>>;

    /// Runs a command without a TTY or stdin and collects its output.
    /// Dropping the future stops collecting; the process may keep running
    /// in the container.
    fn exec(
        &self,
        container: &str,
        spec: ExecSpec,
    ) -> BoxFuture<'static, Result<ExecOutput, EngineError>>;

    fn list_images(&self) -> BoxFuture<'static, Result<Vec<ImageSummary>, EngineError>>;

    /// Pulls `image` (`name[:tag|@digest]`).
    fn pull_image(
        &self,
        image: &str,
        platform: Option<&str>,
    ) -> BoxStream<'static, Result<PullProgress, EngineError>>;

    fn remove_image(&self, image: &str, force: bool)
    -> BoxFuture<'static, Result<(), EngineError>>;

    /// Whether `image` exists locally.
    fn has_image(&self, image: &str) -> BoxFuture<'static, Result<bool, EngineError>>;

    /// Creates and starts a container; returns its id and the engine's
    /// warnings.
    fn run(&self, spec: RunSpec) -> BoxFuture<'static, Result<(String, Vec<String>), EngineError>>;
}

impl fmt::Debug for dyn ContainerEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ContainerEngine")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_mappings_parse() {
        assert_eq!(
            PortMapping::parse("8080:80").unwrap(),
            PortMapping {
                host_ip: None,
                host_port: Some(8080),
                container_port: 80,
                protocol: "tcp".into()
            }
        );
        let full = PortMapping::parse("127.0.0.1:5353:53/udp").unwrap();
        assert_eq!(full.host_ip.as_deref(), Some("127.0.0.1"));
        assert_eq!(full.host_port, Some(5353));
        assert_eq!(full.protocol, "udp");
        assert_eq!(PortMapping::parse("80").unwrap().host_port, None);
        assert!(PortMapping::parse("a:80").is_err());
        assert!(PortMapping::parse("80/xyz").is_err());
        assert!(PortMapping::parse("1:2:3:4").is_err());
    }
}
