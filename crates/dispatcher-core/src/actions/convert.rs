//! Import and export: `import.curl`, `request.from_curl`, `request.to_curl`,
//! `import.har`, `import.http` and `export.http` (ARCHITECTURE.md §4,
//! "Import and export actions").
//!
//! The parsing lives in [`crate::convert`]; these handlers add workspaces,
//! credentials handling and the caller checks:
//!
//! - Credentials found in an import (`Authorization`, `Cookie`, API keys)
//!   become `{{variables}}` by default. `secret_env` stores their values in
//!   the secret store and declares them in that environment; `credentials:
//!   "keep"` writes them verbatim. Both are refused to agents and MCP
//!   clients, like `secret.*`: no agent can plant a stored credential.
//! - `request.to_curl` keeps `{{variables}}` by default. `resolve: true`
//!   interpolates with secret values masked; `reveal_secrets: true` shows
//!   them, and is refused to agents and MCP clients.

use std::collections::HashSet;
use std::path::Path;

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::request::{refresh, unique_id};
use super::send::{InlineRequest, prepare_error, scope_error};
use super::{request_changed, resolve};
use crate::action::{Action, ActionContext, ActionError, Caller, SideEffect};
use crate::convert::{
    self, CredentialMode, CredentialReport, CredentialScrubber, CurlError, Existing,
    ExtractedSecret, FileVariable, HarFilter, HttpDiagnostic,
};
use crate::id::RequestId;
use crate::interpolate::{Scope, prepare};
use crate::model::{Method, Request, SecretSpec};
use crate::secrets::SecretKey;
use crate::state::WorkspaceHandle;
use crate::workspace::Revision;

/// HAR imports create at most this many requests unless `limit` says otherwise.
const DEFAULT_HAR_LIMIT: usize = 200;

fn is_agent(caller: &Caller) -> bool {
    matches!(caller, Caller::Agent { .. } | Caller::Mcp { .. })
}

/// Refuses credential handling that only the user may ask for.
fn check_credentials(
    cx: &ActionContext,
    mode: CredentialMode,
    secret_env: Option<&str>,
) -> Result<(), ActionError> {
    if !is_agent(cx.caller()) {
        return Ok(());
    }
    if mode == CredentialMode::Keep {
        return Err(ActionError::denied(
            "agents and MCP clients can't write imported credentials verbatim \
             (credentials: \"keep\"); use \"variable\" or \"drop\"",
        ));
    }
    if secret_env.is_some() {
        return Err(ActionError::denied(
            "agents and MCP clients can't store imported credentials as secrets (secret_env); \
             the user can do it from the app or the CLI",
        ));
    }
    Ok(())
}

fn curl_error(err: CurlError) -> ActionError {
    ActionError::invalid_input(err.to_string()).with_details(json!([{
        "path": "/command",
        "message": err.to_string(),
    }]))
}

/// The workspace id, the names `env` already uses (so imported values never
/// replace them) and, of those, its declared secrets; `invalid_input` if the
/// environment doesn't exist.
fn environment_names(
    handle: &WorkspaceHandle,
    env: &str,
) -> Result<(String, Vec<String>, HashSet<String>), ActionError> {
    let ws = handle.read();
    let Some(environment) = ws.environment(env) else {
        let available: Vec<String> = ws.environments().map(|(k, _)| k.to_owned()).collect();
        return Err(ActionError::invalid_input(format!(
            "unknown environment {env:?} for secret_env (available: {})",
            available.join(", ")
        ))
        .with_details(json!({ "environment": env, "available": available })));
    };
    let names = environment
        .secrets
        .keys()
        .chain(environment.vars.keys())
        .cloned()
        .collect();
    let secrets = environment.secrets.keys().cloned().collect();
    Ok((ws.manifest().id.clone(), names, secrets))
}

/// A scrubber in `mode`. With a target environment (its key, then the
/// workspace id, the names it uses and its declared secrets), new variables
/// stay off those names, except that for the user's own clients a secret
/// already holding the same value, or declared without one, is reused.
/// Agents and MCP clients never get that comparison.
fn scrubber_for(
    cx: &ActionContext,
    mode: CredentialMode,
    target: Option<&(String, EnvironmentNames)>,
) -> Result<CredentialScrubber, ActionError> {
    let mut scrubber = CredentialScrubber::new(mode);
    if let Some((env, (workspace_id, names, secrets))) = target {
        scrubber.reserve(names.clone());
        // Comparing with stored values would let an agent test guesses
        // (`existing`, `token` vs `token_2`): agents get names only.
        if is_agent(cx.caller()) {
            return Ok(scrubber);
        }
        let store = cx.secret_store()?;
        let (workspace_id, env, secrets) = (workspace_id.clone(), env.clone(), secrets.clone());
        scrubber.reuse_existing(Box::new(move |name, value| {
            if !secrets.contains(name) {
                return Existing::Other;
            }
            match store.get(&SecretKey::new(&workspace_id, &env, name)) {
                Ok(Some(stored)) if stored.expose() == value => Existing::Same,
                Ok(None) => Existing::Unset,
                _ => Existing::Other,
            }
        }));
    }
    Ok(scrubber)
}

/// What [`environment_names`] returns.
type EnvironmentNames = (String, Vec<String>, HashSet<String>);

/// Stores `secrets` in the secret store under `env`, then declares them in
/// `environments/<env>.toml`. Values never appear in errors.
fn store_secrets(
    cx: &ActionContext,
    handle: &WorkspaceHandle,
    workspace_id: &str,
    env: &str,
    secrets: &[ExtractedSecret],
) -> Result<(), ActionError> {
    if secrets.is_empty() {
        return Ok(());
    }
    let store = cx.secret_store()?;
    if !store.is_writable() {
        return Err(ActionError::unsupported(
            "no writable secret store (keychain) is available to store imported credentials; \
             import without secret_env and set the variables yourself",
        ));
    }
    // Outside the workspace lock: a keychain may prompt.
    for secret in secrets {
        let key = SecretKey::new(workspace_id, env, &secret.variable);
        store.set(&key, &secret.value).map_err(|e| {
            ActionError::failed(format!(
                "cannot store {} ({}): {e}",
                secret.variable,
                key.account()
            ))
        })?;
    }
    let mut ws = handle.write();
    let mut environment = ws.environment(env).cloned().unwrap_or_default();
    for secret in secrets {
        environment
            .secrets
            .entry(secret.variable.clone())
            .or_insert_with(|| SecretSpec {
                description: Some(format!("Imported ({})", secret.source)),
            });
    }
    ws.save_environment(env, &environment)?;
    Ok(())
}

/// Hints for credentials that became variables but weren't stored.
fn variable_hint(reports: &[CredentialReport], stored_in: Option<&str>) -> Option<String> {
    let names: Vec<&str> = reports
        .iter()
        .filter(|r| !r.existing)
        .filter_map(|r| r.variable.as_deref())
        .collect();
    if names.is_empty() {
        return None;
    }
    let list = names
        .iter()
        .map(|n| format!("{{{{{n}}}}}"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(match stored_in {
        Some(env) => format!("credentials became {list}, stored as secrets of environment {env:?}"),
        None => format!(
            "credentials became {list}; their values were not saved. Define them in an \
             environment (or pass secret_env to store them in the keychain)"
        ),
    })
}

// ---- import.curl --------------------------------------------------------

/// Input of `import.curl`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportCurlInput {
    /// The cURL command, e.g. from a browser's "Copy as cURL (bash)".
    #[schemars(length(min = 1))]
    pub command: String,
    /// Display name. Default: the method and path, e.g. "POST /users".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What to do with credentials (Authorization, Cookie, API-key headers
    /// and parameters): "variable" (default) replaces each value with a
    /// {{variable}}, "drop" removes it, "keep" leaves it as is.
    #[serde(default)]
    pub credentials: CredentialMode,
}

/// Output of `import.curl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportCurlOutput {
    /// The parsed request (not saved).
    pub request: Request,
    /// What was ignored or approximated.
    pub warnings: Vec<String>,
    /// Credentials found, and what happened to them. Values are never shown.
    pub credentials: Vec<CredentialReport>,
}

/// `import.curl`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportCurl;

fn parse_curl(
    command: &str,
    name: Option<String>,
    mut scrubber: CredentialScrubber,
) -> Result<(Request, Vec<String>, CredentialScrubber), ActionError> {
    let parsed = convert::from_curl(command).map_err(curl_error)?;
    let mut request = parsed.request;
    if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
        request.name = name;
    }
    scrubber.scrub(&mut request);
    Ok((request, parsed.warnings, scrubber))
}

impl Action for ImportCurl {
    const ID: &'static str = "import.curl";
    const TITLE: &'static str = "Parse cURL Command";
    const DESCRIPTION: &'static str = "Parse a cURL command (bash syntax, e.g. a browser's \"Copy as cURL\") into a request \
without saving it; use request.from_curl to save one. Understands -X, -H, -d/--data/--data-raw/--data-binary, \
--data-urlencode, --json, -G, -I, -u, -b, -A, -e, --url, -m, -L, --compressed, quoting, $'...' strings and line \
continuations. Unsupported options (-F multipart, -k, @file data, proxies) become `warnings`, not errors. \
Credentials (Authorization, Cookie, API-key headers and parameters) become {{variables}} by default \
(`credentials`: \"variable\" | \"drop\" | \"keep\"); `credentials` in the output lists them, never their values. \
Shell variables ($TOKEN) become {{TOKEN}}.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ImportCurlInput;
    type Output = ImportCurlOutput;

    fn run(
        &self,
        _cx: ActionContext,
        input: ImportCurlInput,
    ) -> BoxFuture<'static, Result<ImportCurlOutput, ActionError>> {
        async move {
            let (request, mut warnings, scrubber) = parse_curl(
                &input.command,
                input.name,
                CredentialScrubber::new(input.credentials),
            )?;
            let (credentials, _) = scrubber.finish();
            warnings.extend(variable_hint(&credentials, None));
            Ok(ImportCurlOutput {
                request,
                warnings,
                credentials,
            })
        }
        .boxed()
    }
}

// ---- request.from_curl --------------------------------------------------

/// Input of `request.from_curl`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FromCurlInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under requests/, e.g. "users". Created if missing. Omit for the
    /// top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// Display name (the id is derived from it). Default: the method and
    /// path, e.g. "POST /users".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The cURL command.
    #[schemars(length(min = 1))]
    pub command: String,
    /// "variable" (default), "drop" or "keep"; see import.curl.
    #[serde(default)]
    pub credentials: CredentialMode,
    /// Store the credential values as secrets of this environment (OS
    /// keychain) and declare them in its file, so the request works as
    /// imported. Not available to agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
}

/// Output of `request.from_curl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FromCurlOutput {
    /// The new request's id.
    pub id: RequestId,
    pub request: Request,
    pub revision: Revision,
    /// What was ignored or approximated.
    pub warnings: Vec<String>,
    /// Credentials found, and what happened to them. Values are never shown.
    pub credentials: Vec<CredentialReport>,
}

/// `request.from_curl`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FromCurl;

impl Action for FromCurl {
    const ID: &'static str = "request.from_curl";
    const TITLE: &'static str = "Import cURL Command";
    const DESCRIPTION: &'static str = "Save a cURL command (bash syntax, e.g. a browser's \"Copy as cURL\") as a new request. \
Parsing is import.curl's; the id is derived from `name` (default: method and path) like request.create's, so use the \
returned `id`. Credentials (Authorization, Cookie, API keys) are not written to the file: they become {{variables}} \
(listed in `credentials`, without values) unless `credentials` is \"drop\" or \"keep\". `secret_env` also stores \
the values as that environment's secrets (not available to agents). Unsupported cURL options are `warnings`.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = FromCurlInput;
    type Output = FromCurlOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: FromCurlInput,
    ) -> BoxFuture<'static, Result<FromCurlOutput, ActionError>> {
        async move {
            check_credentials(&cx, input.credentials, input.secret_env.as_deref())?;
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let env = match &input.secret_env {
                Some(env) => Some((env.clone(), environment_names(&handle, env)?)),
                None => None,
            };
            let scrubber = scrubber_for(&cx, input.credentials, env.as_ref())?;
            let (request, mut warnings, scrubber) =
                parse_curl(&input.command, input.name, scrubber)?;
            let (credentials, secrets) = scrubber.finish();
            if let Some((env, (workspace_id, _, _))) = &env {
                store_secrets(&cx, &handle, workspace_id, env, &secrets)?;
            }
            warnings.extend(variable_hint(
                &credentials,
                env.as_ref().map(|(e, _)| e.as_str()),
            ));

            let mut ws = handle.write();
            let id = unique_id(&ws, input.folder.as_deref(), &request.name)?;
            let revision = ws.save_request(&id, &request, None)?;
            drop(ws);
            request_changed(&cx, &handle, &id);
            Ok(FromCurlOutput {
                id,
                request,
                revision,
                warnings,
                credentials,
            })
        }
        .boxed()
    }
}

// ---- request.from_inline ------------------------------------------------

/// Input of `request.from_inline`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FromInlineInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under requests/ for the new request. Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// Display name; the id is derived from it like request.create's.
    /// Default: the request's `name`, else the method and path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The request, as request.send takes it inline.
    pub request: InlineRequest,
    /// "variable" (default), "drop" or "keep"; see import.curl.
    #[serde(default)]
    pub credentials: CredentialMode,
    /// The environment whose `base_url` and secrets are matched. Default:
    /// `secret_env`, else the workspace's default_environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Store the credential values as secrets of this environment (OS
    /// keychain) and declare them in its file. Not available to agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// Report what would be saved without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// Output of `request.from_inline`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FromInlineOutput {
    /// The new request's id (absent on a dry run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    /// The request as saved (credentials replaced, URL templated).
    pub request: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// The environment matched (`env`, `secret_env` or the default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// The URL now starts with this variable (`base_url`) instead of the
    /// environment's value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_variable: Option<String>,
    /// Credentials found, and what happened to them. Values are never shown.
    /// `existing` ones are secrets that already hold the value.
    pub credentials: Vec<CredentialReport>,
    pub warnings: Vec<String>,
}

/// `request.from_inline`.
#[derive(Debug, Clone, Copy, Default)]
pub struct FromInline;

impl Action for FromInline {
    const ID: &'static str = "request.from_inline";
    const TITLE: &'static str = "Save Inline Request";
    const DESCRIPTION: &'static str = "Save an inline request (request.send's `request` shape) as a new request file, \
with known credentials (Authorization, Cookie, API-key headers and parameters, URL userinfo, credential-like keys in \
JSON and form bodies) turned into {{variables}} as in request.from_curl, and a URL starting with \
the environment's `base_url` becomes {{base_url}}/... `secret_env` also stores new credential values as that \
environment's secrets (not available to agents). `dry_run` reports the result without writing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = FromInlineInput;
    type Output = FromInlineOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: FromInlineInput,
    ) -> BoxFuture<'static, Result<FromInlineOutput, ActionError>> {
        async move {
            check_credentials(&cx, input.credentials, input.secret_env.as_deref())?;
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let env_key = {
                let ws = handle.read();
                input
                    .env
                    .clone()
                    .or_else(|| input.secret_env.clone())
                    .or_else(|| ws.manifest().default_environment.clone())
            };
            if let (Some(env), Some(secret_env)) = (&input.env, &input.secret_env)
                && env != secret_env
            {
                return Err(ActionError::invalid_input(format!(
                    "env {env:?} and secret_env {secret_env:?} differ; give one environment"
                ))
                .with_details(
                    json!([{ "path": "/secret_env", "message": "differs from `env`" }]),
                ));
            }
            let target = match &env_key {
                Some(env) => Some((env.clone(), environment_names(&handle, env)?)),
                None => None,
            };

            let mut request = Request::from(input.request);
            if let Some(name) = input.name.filter(|n| !n.trim().is_empty()) {
                request.name = name;
            }
            if request.name.trim().is_empty() {
                request.name = default_name(&request.method, &request.url);
            }
            let url_variable = {
                let ws = handle.read();
                let base = env_key
                    .as_deref()
                    .and_then(|e| ws.environment(e))
                    .and_then(|e| e.vars.get(BASE_URL))
                    .or_else(|| ws.manifest().vars.get(BASE_URL));
                base.and_then(|base| template_base_url(&request.url, base))
            };
            if let Some(url) = url_variable {
                request.url = url;
            }

            let mut scrubber = scrubber_for(&cx, input.credentials, target.as_ref())?;
            scrubber.scrub(&mut request);
            let (credentials, secrets) = scrubber.finish();
            let stored_in = input.secret_env.as_deref();
            let mut warnings = Vec::new();
            warnings.extend(variable_hint(&credentials, stored_in));

            let output = |id, revision| FromInlineOutput {
                id,
                request: request.clone(),
                revision,
                env: env_key.clone(),
                url_variable: request
                    .url
                    .starts_with("{{base_url}}")
                    .then(|| BASE_URL.to_owned()),
                credentials: credentials.clone(),
                warnings: warnings.clone(),
            };
            if input.dry_run {
                return Ok(output(None, None));
            }
            if let (Some(env), Some((_, (workspace_id, _, _)))) = (stored_in, &target) {
                store_secrets(&cx, &handle, workspace_id, env, &secrets)?;
            }
            let mut ws = handle.write();
            let id = unique_id(&ws, input.folder.as_deref(), &request.name)?;
            let revision = ws.save_request(&id, &request, None)?;
            drop(ws);
            request_changed(&cx, &handle, &id);
            Ok(output(Some(id), Some(revision)))
        }
        .boxed()
    }
}

/// The variable a saved URL's scheme and host are taken from.
const BASE_URL: &str = "base_url";

/// `{{base_url}}/rest` when `url` starts with `base` at a path boundary.
fn template_base_url(url: &str, base: &str) -> Option<String> {
    let base_trimmed = base.trim_end_matches('/');
    if base_trimmed.is_empty() || base.contains("{{") || url.contains("{{") {
        return None;
    }
    let rest = url.strip_prefix(base_trimmed)?;
    if !(rest.is_empty() || rest.starts_with(['/', '?', '#'])) {
        return None;
    }
    // Keep the slash where the variable's value has none.
    let rest = if base.ends_with('/') {
        rest.strip_prefix('/').unwrap_or(rest)
    } else {
        rest
    };
    Some(format!("{{{{{BASE_URL}}}}}{rest}"))
}

/// "GET /users/1" from the method and the URL's path.
fn default_name(method: &Method, url: &str) -> String {
    let path = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    let path = path.find('/').map_or("/", |i| &path[i..]);
    format!("{} {path}", method.as_str())
}

// ---- request.to_curl ----------------------------------------------------

/// Input of `request.to_curl`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToCurlInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request id, e.g. "users/create-user".
    pub id: RequestId,
    /// Resolve {{variables}} (default false: they are kept as written).
    /// Secret values are masked as "••••".
    #[serde(default)]
    pub resolve: bool,
    /// Environment for `resolve`. Default: the workspace's default_environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Variables for `resolve`, highest precedence (as in request.send).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// With `resolve`, show secret values instead of "••••". Only the user's
    /// own clients (app, CLI) may ask; agents and MCP clients are refused.
    #[serde(default)]
    pub reveal_secrets: bool,
}

/// Output of `request.to_curl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToCurlOutput {
    /// The cURL command (bash quoting, one option per line).
    pub command: String,
    /// What cURL can't express (a send mode), or that secrets are masked.
    pub warnings: Vec<String>,
}

/// `request.to_curl`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ToCurl;

impl Action for ToCurl {
    const ID: &'static str = "request.to_curl";
    const TITLE: &'static str = "Copy as cURL";
    const DESCRIPTION: &'static str = "Render a saved request as a cURL command (bash quoting). By default {{variables}} \
stay as written; `resolve: true` interpolates them with `env` and `vars` like request.send (missing variables are an \
invalid_input error with details.missing) and masks secret values as ••••. Only enabled headers, query params and \
form fields are included.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ToCurlInput;
    type Output = ToCurlOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ToCurlInput,
    ) -> BoxFuture<'static, Result<ToCurlOutput, ActionError>> {
        async move {
            if input.reveal_secrets && is_agent(cx.caller()) {
                return Err(ActionError::denied(
                    "agents and MCP clients can't reveal secret values (reveal_secrets)",
                ));
            }
            let handle = resolve(&cx, input.workspace.as_deref())?;
            if !input.resolve {
                let mut ws = handle.write();
                let (request, _) = refresh(&cx, &handle, &mut ws, &input.id)?;
                drop(ws);
                let (command, warnings) = convert::to_curl(&request);
                return Ok(ToCurlOutput { command, warnings });
            }
            let secrets = cx.secret_store()?;
            let (request, scope) = {
                let mut ws = handle.write();
                let (request, _) = refresh(&cx, &handle, &mut ws, &input.id)?;
                let scope = Scope::for_workspace(&ws, input.env.as_deref(), input.vars, &*secrets)
                    .map_err(scope_error)?
                    .with_root(handle.root());
                (request, scope)
            };
            let prepared = prepare(&request, &scope).map_err(prepare_error)?;
            let (command, warnings) = convert::prepared_to_curl(&prepared, input.reveal_secrets);
            Ok(ToCurlOutput { command, warnings })
        }
        .boxed()
    }
}

// ---- import.har ---------------------------------------------------------

/// Input of `import.har`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportHarInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Absolute path of the .har file. Give this or `content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The HAR JSON itself. Give this or `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Folder under requests/ for the new requests. Default "imported".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// Only these hosts ("example.com" also matches subdomains).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// Only these methods, e.g. ["GET", "POST"].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub methods: Vec<String>,
    /// Only entries whose response content type contains one of these,
    /// e.g. ["json"].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content_types: Vec<String>,
    /// Also import scripts, styles, images, fonts and media (skipped by default).
    #[serde(default)]
    pub include_static: bool,
    /// Also import exact repeats (same method, URL and body; skipped by default).
    #[serde(default)]
    pub keep_duplicates: bool,
    /// Create at most this many requests (default 200).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub limit: Option<usize>,
    /// "variable" (default), "drop" or "keep"; see import.curl.
    #[serde(default)]
    pub credentials: CredentialMode,
    /// Store credential values as secrets of this environment; see
    /// request.from_curl. Not available to agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// Report what would be imported without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// One request created (or, with `dry_run`, that would be).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HarImported {
    /// The new request's id (absent with `dry_run`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    pub name: String,
    pub method: Method,
    pub url: String,
    /// The entry's index in the HAR log.
    pub entry: usize,
}

/// Output of `import.har`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportHarOutput {
    pub imported: Vec<HarImported>,
    /// Entries in the HAR log.
    pub total: usize,
    /// Skipped entries by reason (static, scheme, websocket, host, method,
    /// content_type, duplicate, invalid, limit).
    pub skipped: IndexMap<String, usize>,
    pub warnings: Vec<String>,
    /// Credentials found, and what happened to them. Values are never shown.
    pub credentials: Vec<CredentialReport>,
    pub dry_run: bool,
}

/// `import.har`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportHar;

impl Action for ImportHar {
    const ID: &'static str = "import.har";
    const TITLE: &'static str = "Import HAR File";
    const DESCRIPTION: &'static str = "Create one request per entry of a HAR file (browser devtools \"Save all as HAR\") \
under `folder` (default \"imported\"). Give `path` (absolute) or `content`. By default static assets, non-HTTP URLs, \
WebSockets and exact duplicates are skipped; filter further with `hosts`, `methods` and `content_types` (response \
type substrings such as \"json\"). Credentials (Cookie, Authorization, API keys) become {{variables}} shared across \
entries with the same value, never written to files (`credentials`, `secret_env` as in request.from_curl). \
`dry_run: true` reports what would be created without writing.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = ImportHarInput;
    type Output = ImportHarOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ImportHarInput,
    ) -> BoxFuture<'static, Result<ImportHarOutput, ActionError>> {
        async move {
            check_credentials(&cx, input.credentials, input.secret_env.as_deref())?;
            let text = path_or_content(input.path.as_deref(), input.content.as_deref())?;
            let filter = HarFilter {
                hosts: input.hosts,
                methods: input.methods,
                content_types: input.content_types,
                include_static: input.include_static,
                keep_duplicates: input.keep_duplicates,
            };
            let parsed = convert::from_har(&text, &filter).map_err(|e| {
                ActionError::invalid_input(e.to_string())
                    .with_details(json!([{ "path": "/content", "message": e.to_string() }]))
            })?;
            drop(text);

            let handle = resolve(&cx, input.workspace.as_deref())?;
            let env = match &input.secret_env {
                Some(env) => Some((env.clone(), environment_names(&handle, env)?)),
                None => None,
            };
            let mut scrubber = scrubber_for(&cx, input.credentials, env.as_ref())?;

            let limit = input.limit.unwrap_or(DEFAULT_HAR_LIMIT);
            let mut skipped: IndexMap<String, usize> = parsed.skipped.into_iter().collect();
            let mut warnings = parsed.warnings;
            let over = parsed.entries.len().saturating_sub(limit);
            if over > 0 {
                skipped.insert("limit".into(), over);
                warnings.push(format!(
                    "only the first {limit} entries were imported; raise `limit` or filter by host, method or content type"
                ));
            }
            let mut entries = parsed.entries;
            entries.truncate(limit);
            for entry in &mut entries {
                scrubber.scrub(&mut entry.request);
            }
            let (credentials, secrets) = scrubber.finish();

            let folder = input.folder.as_deref().unwrap_or("imported");
            let mut imported = Vec::with_capacity(entries.len());
            if input.dry_run {
                for entry in entries {
                    imported.push(HarImported {
                        id: None,
                        name: entry.request.name,
                        method: entry.request.method,
                        url: entry.request.url,
                        entry: entry.index,
                    });
                }
            } else {
                if let Some((env, (workspace_id, _, _))) = &env {
                    store_secrets(&cx, &handle, workspace_id, env, &secrets)?;
                }
                for entry in entries {
                    if cx.is_cancelled() {
                        return Err(ActionError::cancelled(format!(
                            "cancelled after importing {} requests",
                            imported.len()
                        )));
                    }
                    let mut ws = handle.write();
                    let id = unique_id(&ws, Some(folder), &entry.request.name)?;
                    ws.save_request(&id, &entry.request, None)?;
                    drop(ws);
                    request_changed(&cx, &handle, &id);
                    imported.push(HarImported {
                        id: Some(id),
                        name: entry.request.name,
                        method: entry.request.method,
                        url: entry.request.url,
                        entry: entry.index,
                    });
                }
            }
            let stored = env
                .as_ref()
                .filter(|_| !input.dry_run)
                .map(|(e, _)| e.as_str());
            warnings.extend(variable_hint(&credentials, stored));
            Ok(ImportHarOutput {
                imported,
                total: parsed.total,
                skipped,
                warnings,
                credentials,
                dry_run: input.dry_run,
            })
        }
        .boxed()
    }
}

// ---- import.http --------------------------------------------------------

/// Input of `import.http`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportHttpInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Absolute path of the .http file. Give this or `content`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The .http text itself. Give this or `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Folder under requests/ for the new requests, e.g. "users". Created if
    /// missing. Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// "variable" (default), "drop" or "keep"; see import.curl.
    #[serde(default)]
    pub credentials: CredentialMode,
    /// Store credential values as secrets of this environment; see
    /// request.from_curl. Not available to agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// Report what would be imported without writing anything.
    #[serde(default)]
    pub dry_run: bool,
}

/// One request created (or, with `dry_run`, that would be).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct HttpImported {
    /// The new request's id (absent with `dry_run`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RequestId>,
    pub name: String,
    pub method: Method,
    pub url: String,
    /// 1-based line of its request line in the file.
    pub line: usize,
}

/// Output of `import.http`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ImportHttpOutput {
    pub imported: Vec<HttpImported>,
    /// `@name = value` file variables. They are not imported: define them
    /// in an environment or pass them as `vars` when sending. Values whose
    /// name looks like a credential are left out.
    pub variables: Vec<FileVariable>,
    /// What was skipped or approximated, with line numbers: file variables,
    /// directives, scripts and response handlers, file bodies, output
    /// redirects, unsupported requests and variables.
    pub diagnostics: Vec<HttpDiagnostic>,
    pub warnings: Vec<String>,
    /// Credentials found, and what happened to them. Values are never shown.
    pub credentials: Vec<CredentialReport>,
    pub dry_run: bool,
}

/// `import.http`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ImportHttp;

impl Action for ImportHttp {
    const ID: &'static str = "import.http";
    const TITLE: &'static str = "Import .http File";
    const DESCRIPTION: &'static str = "Create one request per request in an .http file (JetBrains HTTP Client, VS Code \
REST Client) under `folder` (default: the top level). Give `path` (absolute) or `content`. Requests are separated by \
`###` lines and named by `### Name` or `# @name`; each is a `METHOD URL [HTTP/x]` line (no method: GET), headers, a \
blank line and the body. `# Name: value` headers become disabled headers; {{variables}} are kept as written. File \
variables (`@name = value`, listed in `variables`), scripts and response handlers (`< {% %}`, `> {% %}`), file \
bodies (`< ./file`) and output redirects (`>> file`) are skipped and reported in `diagnostics` with line numbers. \
Credentials become {{variables}} as in request.from_curl. `dry_run: true` reports what would be created.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = ImportHttpInput;
    type Output = ImportHttpOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ImportHttpInput,
    ) -> BoxFuture<'static, Result<ImportHttpOutput, ActionError>> {
        async move {
            check_credentials(&cx, input.credentials, input.secret_env.as_deref())?;
            let text = path_or_content(input.path.as_deref(), input.content.as_deref())?;
            let parsed = convert::from_http(&text);
            drop(text);
            if parsed.requests.is_empty() {
                return Err(ActionError::invalid_input(
                    "no requests found: an .http file needs at least one `METHOD URL` line",
                )
                .with_details(json!([{
                    "path": "/content",
                    "message": "no request line",
                    "diagnostics": parsed.diagnostics,
                }])));
            }

            let handle = resolve(&cx, input.workspace.as_deref())?;
            let env = match &input.secret_env {
                Some(env) => Some((env.clone(), environment_names(&handle, env)?)),
                None => None,
            };
            let mut scrubber = scrubber_for(&cx, input.credentials, env.as_ref())?;
            let mut requests = parsed.requests;
            for entry in &mut requests {
                scrubber.scrub(&mut entry.request);
            }
            let (credentials, secrets) = scrubber.finish();

            let mut imported = Vec::with_capacity(requests.len());
            if !input.dry_run
                && let Some((env, (workspace_id, _, _))) = &env
            {
                store_secrets(&cx, &handle, workspace_id, env, &secrets)?;
            }
            for entry in requests {
                let id = if input.dry_run {
                    None
                } else {
                    if cx.is_cancelled() {
                        return Err(ActionError::cancelled(format!(
                            "cancelled after importing {} requests",
                            imported.len()
                        )));
                    }
                    let mut ws = handle.write();
                    let id = unique_id(&ws, input.folder.as_deref(), &entry.request.name)?;
                    ws.save_request(&id, &entry.request, None)?;
                    drop(ws);
                    request_changed(&cx, &handle, &id);
                    Some(id)
                };
                imported.push(HttpImported {
                    id,
                    name: entry.request.name,
                    method: entry.request.method,
                    url: entry.request.url,
                    line: entry.line,
                });
            }

            let mut warnings = Vec::new();
            if !parsed.variables.is_empty() {
                let mut names: Vec<&str> = Vec::new();
                for variable in &parsed.variables {
                    if !names.contains(&variable.name.as_str()) {
                        names.push(&variable.name);
                    }
                }
                warnings.push(format!(
                    "the file defines variables ({}) that were not imported; define them in an \
                     environment, or pass them when sending (`vars`, or --var NAME=VALUE)",
                    names.join(", ")
                ));
            }
            let stored = env
                .as_ref()
                .filter(|_| !input.dry_run)
                .map(|(e, _)| e.as_str());
            warnings.extend(variable_hint(&credentials, stored));
            Ok(ImportHttpOutput {
                imported,
                variables: parsed.variables,
                diagnostics: parsed.diagnostics,
                warnings,
                credentials,
                dry_run: input.dry_run,
            })
        }
        .boxed()
    }
}

// ---- export.http --------------------------------------------------------

/// Input of `export.http`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportHttpInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request ids to export, in this order. Give this or `folder`, or
    /// neither for every request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<RequestId>,
    /// Export every request under this folder (and its subfolders), e.g.
    /// "users".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
}

/// Output of `export.http`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExportHttpOutput {
    /// The .http text, one `### Name` section per request.
    pub content: String,
    /// The requests exported, in order.
    pub ids: Vec<RequestId>,
    /// What .http can't express (disabled query parameters and form fields,
    /// send modes, browser cookies).
    pub warnings: Vec<String>,
}

/// `export.http`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExportHttp;

impl Action for ExportHttp {
    const ID: &'static str = "export.http";
    const TITLE: &'static str = "Export as .http File";
    const DESCRIPTION: &'static str = "Render saved requests as one .http file (JetBrains HTTP Client, VS Code REST \
Client): `ids` in that order, every request under `folder`, or the whole workspace. {{variables}} stay as written; \
disabled headers are written commented out (`# Name: value`), the body's Content-Type is written as a header, and \
`# @no-redirect` / `# @timeout` carry the settings. What .http can't express (disabled query parameters and form \
fields, send modes, browser cookies) is in `warnings`. import.http reads the result back.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ExportHttpInput;
    type Output = ExportHttpOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ExportHttpInput,
    ) -> BoxFuture<'static, Result<ExportHttpOutput, ActionError>> {
        async move {
            if !input.ids.is_empty() && input.folder.is_some() {
                return Err(ActionError::invalid_input("give ids or folder, not both")
                    .with_details(
                        json!([{ "path": "/folder", "message": "give ids or folder, not both" }]),
                    ));
            }
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let mut ws = handle.write();
            let ids: Vec<RequestId> = if input.ids.is_empty() {
                let folder = input
                    .folder
                    .as_deref()
                    .map(|f| f.trim_matches('/'))
                    .filter(|f| !f.is_empty());
                let ids: Vec<RequestId> = ws
                    .requests()
                    .map(|(id, _)| id.clone())
                    .filter(|id| {
                        folder.is_none_or(|f| {
                            id.as_str()
                                .strip_prefix(f)
                                .is_some_and(|rest| rest.starts_with('/'))
                        })
                    })
                    .collect();
                if ids.is_empty() {
                    let message = match folder {
                        Some(f) => format!("no requests under folder {f:?}"),
                        None => "the workspace has no requests".to_owned(),
                    };
                    return Err(ActionError::not_found(message));
                }
                ids
            } else {
                input.ids
            };
            let mut requests = Vec::with_capacity(ids.len());
            for id in &ids {
                let (request, _) = refresh(&cx, &handle, &mut ws, id)?;
                requests.push(request);
            }
            drop(ws);
            let refs: Vec<&Request> = requests.iter().collect();
            let (content, warnings) = convert::to_http(&refs);
            Ok(ExportHttpOutput {
                content,
                ids,
                warnings,
            })
        }
        .boxed()
    }
}

/// The text of an import: read from an absolute `path`, or `content` as is.
fn path_or_content(path: Option<&str>, content: Option<&str>) -> Result<String, ActionError> {
    match (path, content) {
        (Some(path), None) => read_import_file(path),
        (None, Some(content)) => Ok(content.to_owned()),
        _ => Err(
            ActionError::invalid_input("give exactly one of path or content").with_details(
                json!([{ "path": "", "message": "give exactly one of path or content" }]),
            ),
        ),
    }
}

fn read_import_file(path: &str) -> Result<String, ActionError> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err(ActionError::invalid_input(format!(
            "path must be absolute (the action may run in the daemon): {}",
            path.display()
        ))
        .with_details(json!([{ "path": "/path", "message": "not an absolute path" }])));
    }
    std::fs::read_to_string(path).map_err(|e| {
        let message = format!("cannot read {}: {e}", path.display());
        if e.kind() == std::io::ErrorKind::NotFound {
            ActionError::not_found(message)
        } else {
            ActionError::failed(message)
        }
    })
}

#[cfg(test)]
mod from_inline_tests {
    use super::*;

    #[test]
    fn base_url_templates_only_at_a_boundary() {
        let t = |url, base| template_base_url(url, base);
        assert_eq!(
            t("https://api.x.io/users", "https://api.x.io").as_deref(),
            Some("{{base_url}}/users")
        );
        assert_eq!(
            t("https://api.x.io/users", "https://api.x.io/").as_deref(),
            Some("{{base_url}}users")
        );
        assert_eq!(
            t("https://api.x.io", "https://api.x.io").as_deref(),
            Some("{{base_url}}")
        );
        assert_eq!(
            t("https://api.x.io?a=1", "https://api.x.io").as_deref(),
            Some("{{base_url}}?a=1")
        );
        assert_eq!(t("https://api.x.io.evil/users", "https://api.x.io"), None);
        assert_eq!(t("https://other.io/users", "https://api.x.io"), None);
        assert_eq!(t("{{host}}/users", "https://api.x.io"), None);
        assert_eq!(
            t("https://api.x.io/v1/a", "https://api.x.io/v1").as_deref(),
            Some("{{base_url}}/a")
        );
    }

    #[test]
    fn default_names() {
        assert_eq!(
            default_name(&Method::get(), "https://x.io/users/1?a=b"),
            "GET /users/1"
        );
        assert_eq!(
            default_name(&Method::post(), "http://localhost:3000"),
            "POST /"
        );
    }
}
