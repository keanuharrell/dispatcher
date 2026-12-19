//! `environment.get` and `environment.update`: read and edit an
//! environment file (`environments/<key>.toml`): its display name, its
//! `[vars]` and the names of its `[secrets]`. Secret values never pass
//! through here; they are written with `secret.set` (ARCHITECTURE.md §5).

use crate::action::ActionContextExt;
use std::path::Path;

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::resolve;
use crate::action::{Action, ActionContext, ActionError, REDACTED, SideEffect, is_sensitive_key};
use crate::events::Event;
use crate::id::validate_segment;
use crate::model::Environment;
use crate::state::WorkspaceHandle;
use crate::workspace::{ENVIRONMENTS_DIR, Workspace};

/// Input of `environment.get`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetEnvironmentInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Environment key (file stem under environments/, e.g. "dev").
    #[schemars(length(min = 1))]
    pub env: String,
}

/// Output of `environment.get` and `environment.update`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnvironmentOutput {
    /// The workspace id.
    pub workspace_id: String,
    /// The environment key.
    pub env: String,
    /// The environment: display name, `vars` with their values, and the
    /// `secrets` it declares (names and descriptions only; values live in
    /// the OS keychain and are never returned).
    pub environment: Environment,
}

/// `environment.get`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetEnvironment;

impl Action for GetEnvironment {
    const ID: &'static str = "environment.get";
    const TITLE: &'static str = "Get Environment";
    const DESCRIPTION: &'static str = "Read an environment (environments/<env>.toml): its name, its vars with \
their values, and the names of the secrets it declares. Secret values are never returned. Errors: invalid_input \
with details.available for an unknown environment.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = GetEnvironmentInput;
    type Output = EnvironmentOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: GetEnvironmentInput,
    ) -> BoxFuture<'static, Result<EnvironmentOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let mut ws = handle.write();
            reload(&mut ws, &input.env)?;
            let environment = ws
                .environment(&input.env)
                .cloned()
                .ok_or_else(|| unknown_environment(&ws, &input.env))?;
            Ok(EnvironmentOutput {
                workspace_id: handle.id().to_owned(),
                env: input.env,
                environment,
            })
        }
        .boxed()
    }
}

/// A secret declaration for `environment.update`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretDeclaration {
    /// What the secret is for. Omit it to keep an existing description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Input of `environment.update`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateEnvironmentInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Environment key (file stem under environments/, e.g. "dev").
    #[schemars(length(min = 1))]
    pub env: String,
    /// Create the environment file if it doesn't exist (default false: an
    /// unknown environment is an error).
    #[serde(default)]
    pub create: bool,
    /// New display name; null removes it (the key is shown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<Option<String>>,
    /// Vars to set (a string) or remove (null). Others are kept.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, Option<String>>,
    /// Secrets to declare (an object, `{}` or `{ "description": ... }`) or
    /// undeclare (null), by name. Only names are written; store values with
    /// the CLI (`dispatch secret set NAME`) or the app.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub secrets: IndexMap<String, Option<SecretDeclaration>>,
}

/// `environment.update`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpdateEnvironment;

impl Action for UpdateEnvironment {
    const ID: &'static str = "environment.update";
    const TITLE: &'static str = "Update Environment";
    const DESCRIPTION: &'static str = "Edit an environment file (environments/<env>.toml), keeping its comments: \
set or remove (null) `vars`, declare or undeclare (null) `secrets` by name, change its `name`. Secret values are \
never written to files; the user stores them in the OS keychain (`dispatch secret set NAME`). `create: true` creates \
the environment if needed. Returns the environment as environment.get does.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = UpdateEnvironmentInput;
    type Output = EnvironmentOutput;

    /// Changing where requests go (url/host-like vars) or which secrets an
    /// environment declares could redirect a stored secret to another
    /// host: agents and MCP clients are asked every time, shown each change.
    fn always_ask(&self, input: &UpdateEnvironmentInput) -> Option<String> {
        let mut changes = Vec::new();
        for (name, value) in &input.vars {
            let routes = is_route_var(name) || value.as_deref().is_some_and(|v| v.contains("://"));
            if !routes {
                continue;
            }
            changes.push(match value {
                Some(_) if is_sensitive_key(name) => format!("set var {name} = {REDACTED}"),
                Some(value) => format!("set var {name} = {value:?}"),
                None => format!("remove var {name}"),
            });
        }
        for (name, declaration) in &input.secrets {
            changes.push(match declaration {
                Some(_) => format!("declare secret {name}"),
                None => format!("undeclare secret {name}"),
            });
        }
        (!changes.is_empty()).then(|| {
            format!(
                "in environment {:?}: {} (asked every time: this decides where secrets are sent)",
                input.env,
                changes.join("; ")
            )
        })
    }

    fn run(
        &self,
        cx: ActionContext,
        input: UpdateEnvironmentInput,
    ) -> BoxFuture<'static, Result<EnvironmentOutput, ActionError>> {
        async move {
            if let Err(reason) = validate_segment(&input.env) {
                return Err(ActionError::invalid_input(format!(
                    "invalid environment key {:?}: {reason}",
                    input.env
                ))
                .with_details(json!([{ "path": "/env", "message": reason.to_string() }])));
            }
            for name in input.vars.keys().chain(input.secrets.keys()) {
                check_name(name)?;
            }
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let environment = {
                let mut ws = handle.write();
                reload(&mut ws, &input.env)?;
                let mut environment = match ws.environment(&input.env) {
                    Some(env) => env.clone(),
                    None if input.create => Environment::default(),
                    None => return Err(unknown_environment(&ws, &input.env)),
                };
                apply(&mut environment, &input);
                ws.save_environment(&input.env, &environment)?;
                environment
            };
            changed(&cx, &handle, &input.env);
            Ok(EnvironmentOutput {
                workspace_id: handle.id().to_owned(),
                env: input.env,
                environment,
            })
        }
        .boxed()
    }
}

/// Vars that say where requests go: `base_url`, `host`, `api_endpoint`, ...
fn is_route_var(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "url", "uri", "host", "domain", "endpoint", "origin", "server",
    ]
    .iter()
    .any(|f| lower.contains(f))
}

fn apply(environment: &mut Environment, input: &UpdateEnvironmentInput) {
    if let Some(name) = &input.name {
        environment.name = name.clone().filter(|n| !n.trim().is_empty());
    }
    for (name, value) in &input.vars {
        match value {
            Some(value) => {
                environment.vars.insert(name.clone(), value.clone());
            }
            None => {
                environment.vars.shift_remove(name);
            }
        }
    }
    for (name, declaration) in &input.secrets {
        match declaration {
            Some(declaration) => {
                let spec = environment.secrets.entry(name.clone()).or_default();
                if declaration.description.is_some() {
                    spec.description = declaration.description.clone();
                }
            }
            None => {
                environment.secrets.shift_remove(name);
            }
        }
    }
}

/// Variable and secret names follow the interpolation grammar
/// (`[A-Za-z_][A-Za-z0-9_.-]*`), so `{{name}}` can use them.
pub(super) fn check_name(name: &str) -> Result<(), ActionError> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        return Ok(());
    }
    // `token=VALUE` is a value pasted into a name: never echo past the `=`.
    let shown: String = name
        .split('=')
        .next()
        .unwrap_or_default()
        .chars()
        .take(64)
        .collect();
    let message = if name.contains('=') {
        format!("invalid name {shown:?}=…: a name can't contain `=` (values never go in names)")
    } else {
        format!(
            "invalid name {shown:?}: use letters, digits, `_`, `.` and `-`, starting with a \
             letter or `_` (it is used as {{{{{shown}}}}})"
        )
    };
    Err(ActionError::invalid_input(message)
        .with_details(json!([{ "path": format!("/{shown}"), "message": "invalid name" }])))
}

/// Re-reads the environment's file, so an edit made outside this process
/// (by hand, another client) isn't overwritten.
pub(super) fn reload(ws: &mut Workspace, env: &str) -> Result<(), ActionError> {
    if validate_segment(env).is_ok() {
        ws.reload_file(&Path::new(ENVIRONMENTS_DIR).join(format!("{env}.toml")))?;
    }
    Ok(())
}

/// `invalid_input` naming the environments there are.
pub(super) fn unknown_environment(ws: &Workspace, env: &str) -> ActionError {
    let available: Vec<String> = ws.environments().map(|(k, _)| k.to_owned()).collect();
    ActionError::invalid_input(format!(
        "unknown environment {env:?} (available: {})",
        if available.is_empty() {
            "none".to_owned()
        } else {
            available.join(", ")
        }
    ))
    .with_details(json!({ "environment": env, "available": available }))
}

/// Tells subscribers an environment file changed.
pub(super) fn changed(cx: &ActionContext, handle: &WorkspaceHandle, env: &str) {
    cx.events().emit(Event::WorkspaceChanged {
        workspace_id: handle.id().to_owned(),
        path: format!("{ENVIRONMENTS_DIR}/{env}.toml"),
    });
}
