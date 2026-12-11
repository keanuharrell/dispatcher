//! `container.exec`: a non-interactive command inside a container.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{invalid, resolve};
use crate::engine::ExecSpec;
use crate::service::engine_error;

/// Default and longest wait for a command.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TIMEOUT: Duration = Duration::from_secs(3600);
/// Default and largest output kept per stream.
const DEFAULT_MAX_OUTPUT: usize = 1024 * 1024;
const MAX_MAX_OUTPUT: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecInput {
    /// The engine (see `container.engines`); the default one if omitted.
    #[serde(default)]
    pub engine: Option<String>,
    /// Container id, unique id prefix or name. It must be running.
    pub container: String,
    /// The program and its arguments, e.g. `["psql", "-c", "select 1"]`.
    /// No shell: use `["sh", "-c", "..."]` for one.
    pub command: Vec<String>,
    /// Extra environment variables.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Working directory inside the container.
    #[serde(default)]
    pub workdir: Option<String>,
    /// `user`, `user:group` or a uid.
    #[serde(default)]
    pub user: Option<String>,
    /// Give up after this long (default 60 s, at most 1 h). The command may
    /// keep running inside the container.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Output kept per stream (default 1 MiB, at most 16 MiB).
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExecResult {
    pub engine: String,
    pub container: String,
    /// The command's exit code; `null` if the engine didn't report one.
    pub exit_code: Option<i64>,
    /// Lossy UTF-8.
    pub stdout: String,
    pub stderr: String,
    /// Output beyond `max_output_bytes` was dropped.
    pub truncated: bool,
    pub duration_ms: u64,
}

/// `container.exec`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExecContainer;

impl Action for ExecContainer {
    const ID: &'static str = "container.exec";
    const TITLE: &'static str = "Exec in Container";
    const DESCRIPTION: &'static str = "Run a command inside a running container (no TTY, no \
stdin) and return its exit code, stdout and stderr. `command` is an argv array, not a shell \
line. A non-zero exit code is a successful call; check `exit_code`.";
    // Arbitrary code inside the container, which may reach the network.
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = ExecInput;
    type Output = ExecResult;

    fn run(
        &self,
        cx: ActionContext,
        input: ExecInput,
    ) -> BoxFuture<'static, Result<ExecResult, ActionError>> {
        async move {
            if input.container.trim().is_empty() {
                return Err(invalid("/container", "container must not be empty"));
            }
            if input.command.first().is_none_or(|c| c.is_empty()) {
                return Err(invalid("/command", "command must name a program"));
            }
            if let Some((name, _)) = input
                .env
                .iter()
                .find(|(k, _)| k.is_empty() || k.contains('='))
            {
                return Err(invalid("/env", format!("bad variable name {name:?}")));
            }
            let timeout = input
                .timeout_ms
                .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
                .min(MAX_TIMEOUT);
            let spec = ExecSpec {
                command: input.command.clone(),
                env: input.env.iter().map(|(k, v)| format!("{k}={v}")).collect(),
                workdir: input.workdir.clone(),
                user: input.user.clone(),
                max_output_bytes: input
                    .max_output_bytes
                    .unwrap_or(DEFAULT_MAX_OUTPUT)
                    .min(MAX_MAX_OUTPUT),
            };
            let (engine, client) = resolve(&cx, input.engine.as_deref())?;
            let started = Instant::now();
            let output =
                match tokio::time::timeout(timeout, client.exec(&input.container, spec)).await {
                    Ok(result) => result.map_err(|e| engine_error(&engine, e))?,
                    Err(_) => {
                        return Err(ActionError::failed(format!(
                        "{} did not finish within {} ms (it may still be running in the container)",
                        input.command[0],
                        timeout.as_millis()
                    ))
                    .with_details(json!({ "kind": "timeout", "engine": engine.name })));
                    }
                };
            Ok(ExecResult {
                engine: engine.name,
                container: input.container,
                exit_code: output.exit_code,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                truncated: output.truncated,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            })
        }
        .boxed()
    }
}
