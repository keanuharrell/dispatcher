//! `network.diagnose`: check the way to a URL (proxy, DNS, TCP, TLS, HTTP)
//! with an environment's `[network]` settings, and explain failures in
//! plain words (ARCHITECTURE.md §6, "Networks at work"). `dispatch doctor`
//! is its CLI.
//!
//! The checks themselves are the direct transport's
//! ([`Transport::diagnose`](crate::transport::Transport::diagnose)); this
//! action resolves the workspace, environment and URL like `request.send`
//! and masks secret values in the report.

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::resolve;
use super::send::{prepare_error, reload_scope_files, scope_error};
use crate::action::{Action, ActionContext, ActionError, ProgressUpdate, SideEffect};
use crate::interpolate::{Scope, prepare};
use crate::model::{Method, Request, SendMode};
use crate::network::Diagnosis;
use crate::transport::{PreparedRequest, TransportErrorKind, Transports};

/// How long each network step may take by default.
const DEFAULT_TIMEOUT_MS: u64 = 10_000;

/// A placeholder URL when only the configuration is checked.
const NO_URL: &str = "http://diagnose.invalid/";

/// Input of `network.diagnose`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiagnoseNetworkInput {
    /// The URL to check, e.g. "https://api.internal.example.com/health". May
    /// contain {{variables}}. Omit it to check only the configuration
    /// (proxy variables, the environment's [network] files).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Workspace id or root path, for its environments. Optional when
    /// exactly one workspace is open and `env` is given; without both, no
    /// environment is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Environment key whose [network] settings and variables are used.
    /// Defaults to the workspace's default_environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Variables for {{placeholders}} in `url`, over the environment's.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// Time limit for each step, in milliseconds. Default 10000.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// `network.diagnose`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiagnoseNetwork;

impl Action for DiagnoseNetwork {
    const ID: &'static str = "network.diagnose";
    const TITLE: &'static str = "Diagnose Network";
    const DESCRIPTION: &'static str = "Check why a URL can't be reached from Dispatcher, step by \
step: which proxy applies (HTTPS_PROXY/HTTP_PROXY/NO_PROXY, OS proxy settings, the environment's \
[network] proxy), DNS, TCP connect (or the proxy's CONNECT), the TLS handshake with the server's \
certificate chain, then a HEAD request. Also checks the environment's ca_file and client \
certificate. Each check is ok, warn, fail or skipped, with a plain-words hint on failures (an \
unknown certificate authority, a refused connection, a proxy asking for credentials, a server \
wanting a client certificate). Without `url`, only the configuration is checked. Secret values \
are masked.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    type Input = DiagnoseNetworkInput;
    type Output = Diagnosis;

    fn run(
        &self,
        cx: ActionContext,
        input: DiagnoseNetworkInput,
    ) -> BoxFuture<'static, Result<Diagnosis, ActionError>> {
        async move {
            let transports = cx.service::<Transports>()?;
            let template = input.url.clone().unwrap_or_else(|| NO_URL.to_owned());
            let request = Request::new("network.diagnose", Method::head(), template);
            let prepared = if input.workspace.is_some() || input.env.is_some() {
                let secrets = cx.secret_store()?;
                let handle = resolve(&cx, input.workspace.as_deref())?;
                let scope = {
                    let mut ws = handle.write();
                    reload_scope_files(&cx, &handle, &mut ws, input.env.as_deref())?;
                    Scope::for_workspace(&ws, input.env.as_deref(), input.vars, &*secrets)
                        .map_err(scope_error)?
                        .with_root(handle.root())
                };
                let environment = scope.environment().map(str::to_owned);
                let prepared = prepare(&request, &scope).map_err(prepare_error)?;
                (prepared, environment)
            } else {
                let scope = Scope::from_vars(input.vars);
                (prepare(&request, &scope).map_err(prepare_error)?, None)
            };
            let (mut prepared, environment) = prepared;
            if input.url.is_none() {
                prepared.url = String::new();
            }
            prepared.mode = SendMode::Direct;
            prepared.timeout_ms = Some(input.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).max(1));

            cx.progress(ProgressUpdate::message("checking the network"));
            let transport = transports.get(SendMode::Direct).map_err(|e| {
                ActionError::unsupported(e.message).with_details(json!({ "kind": e.kind }))
            })?;
            let mut diagnosis = transport
                .diagnose(prepared.clone(), cx.cancellation().clone())
                .await
                .map_err(|e| {
                    let message = prepared.redact(&e.message);
                    match e.kind {
                        TransportErrorKind::Cancelled => ActionError::cancelled(message),
                        TransportErrorKind::UnsupportedMode => ActionError::unsupported(message),
                        kind => ActionError::transport(format!("{kind}: {message}"))
                            .with_details(json!({ "kind": kind })),
                    }
                })?;
            diagnosis.url = input.url.as_ref().map(|_| prepared.url.clone());
            diagnosis.environment = environment;
            Ok(redact(&prepared, diagnosis))
        }
        .boxed()
    }
}

/// Masks the request's secret values in every string of the report.
/// (Should the round trip ever fail, an empty report is returned rather
/// than an unmasked one.)
fn redact(prepared: &PreparedRequest, diagnosis: Diagnosis) -> Diagnosis {
    fn walk(prepared: &PreparedRequest, value: &mut Value) {
        match value {
            Value::String(s) => *s = prepared.redact(s),
            Value::Array(items) => items.iter_mut().for_each(|v| walk(prepared, v)),
            Value::Object(map) => map.values_mut().for_each(|v| walk(prepared, v)),
            _ => {}
        }
    }
    if prepared.secret_values.is_empty() {
        return diagnosis;
    }
    let Ok(mut value) = serde_json::to_value(&diagnosis) else {
        return diagnosis;
    };
    walk(prepared, &mut value);
    serde_json::from_value(value).unwrap_or_default()
}
