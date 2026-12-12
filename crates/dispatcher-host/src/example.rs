//! The sample workspace for the public demo API (`dispatch init --example`).
//!
//! The files of `examples/demo-workspace/` are embedded in the binary and
//! replayed through actions, like any other client would create them:
//! `workspace.create` with the manifest's variables and the environments,
//! then `request.create` and `request.update` for each request. Nothing is
//! copied byte for byte; a test checks that the result is identical to the
//! example directory (apart from the new workspace id), so the example files
//! stay in the form the actions write.

use std::path::Path;

use dispatcher_core::RequestId;
use dispatcher_core::action::{ActionError, Caller, Invocation};
use dispatcher_core::actions::OpenWorkspaceOutput;
use dispatcher_core::model::{Body, Environment, Manifest, Request};
use dispatcher_protocol::Backend;
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

macro_rules! demo_files {
    ($($path:literal),* $(,)?) => {
        /// The demo workspace's files, `(path relative to the root, content)`,
        /// in a stable order.
        pub const DEMO_FILES: &[(&str, &str)] = &[
            $(($path, include_str!(concat!("../../../examples/demo-workspace/", $path)))),*
        ];
    };
}

demo_files![
    ".gitignore",
    "dispatcher.toml",
    "environments/demo.toml",
    "environments/local.toml",
    "requests/auth/log-in.toml",
    "requests/auth/me.toml",
    "requests/health.toml",
    "requests/playground/echo.toml",
    "requests/playground/gzip.toml",
    "requests/playground/redirect.toml",
    "requests/playground/slow.toml",
    "requests/playground/status.toml",
    "requests/session/session-log-in.toml",
    "requests/session/session-me.toml",
    "requests/todos/complete-todo.toml",
    "requests/todos/create-todo.toml",
    "requests/todos/list-todos.toml",
    "requests/users/create-user.toml",
    "requests/users/delete-user.toml",
    "requests/users/get-user.toml",
    "requests/users/list-users.toml",
    "requests/users/update-user.toml",
];

/// The parsed demo workspace.
#[derive(Debug, Clone)]
pub struct DemoWorkspace {
    pub manifest: Manifest,
    pub environments: IndexMap<String, Environment>,
    /// Requests by id, in path order.
    pub requests: Vec<(RequestId, Request)>,
}

/// Parses [`DEMO_FILES`]. Fails only if an embedded file is broken, which
/// the tests rule out.
pub fn demo_workspace() -> Result<DemoWorkspace, ActionError> {
    let broken = |path: &str, e: &dyn std::fmt::Display| {
        ActionError::internal(format!("embedded example file {path} is invalid: {e}"))
    };
    let mut manifest = None;
    let mut environments = IndexMap::new();
    let mut requests = Vec::new();
    for (path, content) in DEMO_FILES {
        if *path == "dispatcher.toml" {
            manifest = Some(toml::from_str::<Manifest>(content).map_err(|e| broken(path, &e))?);
        } else if let Some(key) = path
            .strip_prefix("environments/")
            .and_then(|p| p.strip_suffix(".toml"))
        {
            let environment =
                toml::from_str::<Environment>(content).map_err(|e| broken(path, &e))?;
            environments.insert(key.to_owned(), environment);
        } else if let Some(id) = path
            .strip_prefix("requests/")
            .and_then(|p| p.strip_suffix(".toml"))
        {
            let request = toml::from_str::<Request>(content).map_err(|e| broken(path, &e))?;
            let id = RequestId::new(id).map_err(|e| broken(path, &e))?;
            requests.push((id, request));
        }
    }
    let manifest = manifest.ok_or_else(|| broken("dispatcher.toml", &"missing"))?;
    Ok(DemoWorkspace {
        manifest,
        environments,
        requests,
    })
}

/// Creates the demo workspace in `dir` (absolute; created if missing) through
/// `backend`'s actions, and returns `workspace.open`'s view of it. `name`
/// overrides the example's name.
pub async fn create_demo_workspace(
    backend: &dyn Backend,
    caller: Caller,
    dir: &Path,
    name: Option<&str>,
) -> Result<OpenWorkspaceOutput, ActionError> {
    let demo = demo_workspace()?;
    let invoke =
        |action: &str, input: Value| backend.invoke(Invocation::new(action, input, caller.clone()));
    let created = invoke(
        "workspace.create",
        json!({
            "path": dir,
            "name": name.unwrap_or(&demo.manifest.name),
            "vars": demo.manifest.vars,
            "environments": demo.environments,
            "default_environment": demo.manifest.default_environment,
        }),
    )
    .await?;
    let workspace = created["workspace"]["id"].clone();
    for (id, request) in &demo.requests {
        let (folder, _) = id.as_str().rsplit_once('/').unwrap_or_default();
        let mut input = json!({
            "workspace": workspace,
            "name": request.name,
            "method": request.method,
            "url": request.url,
        });
        if !folder.is_empty() {
            input["folder"] = json!(folder);
        }
        let out = invoke("request.create", input).await?;
        let patch = patch_for(request)?;
        if !patch.is_empty() {
            invoke(
                "request.update",
                json!({ "workspace": workspace, "id": out["id"], "patch": patch }),
            )
            .await?;
        }
    }
    let opened = invoke(
        "workspace.open",
        json!({ "path": created["workspace"]["root"] }),
    )
    .await?;
    serde_json::from_value(opened)
        .map_err(|e| ActionError::internal(format!("unexpected workspace.open output: {e}")))
}

/// The `request.update` patch that turns a fresh `request.create` result
/// (name, method and URL) into `request`.
fn patch_for(request: &Request) -> Result<Map<String, Value>, ActionError> {
    let mut patch = Map::new();
    if !request.mode.is_direct() {
        patch.insert("mode".into(), to_json(&request.mode)?);
    }
    if let Some(profile) = &request.profile {
        patch.insert("profile".into(), json!(profile));
    }
    if !request.cookies.is_none() {
        patch.insert("cookies".into(), to_json(&request.cookies)?);
    }
    if !request.query.is_empty() {
        patch.insert(
            "query".into(),
            json!([{ "op": "replace_all", "items": to_json(&request.query)? }]),
        );
    }
    if !request.headers.is_empty() {
        patch.insert(
            "headers".into(),
            json!([{ "op": "replace_all", "items": to_json(&request.headers)? }]),
        );
    }
    if !matches!(request.body, Body::None) {
        patch.insert("body".into(), to_json(&request.body)?);
    }
    if !request.settings.is_default() {
        patch.insert("settings".into(), to_json(&request.settings)?);
    }
    if !request.expect.is_empty() {
        patch.insert("expect".into(), to_json(&request.expect)?);
    }
    if !request.capture.is_empty() {
        patch.insert("capture".into(), to_json(&request.capture)?);
    }
    Ok(patch)
}

fn to_json(value: &impl serde::Serialize) -> Result<Value, ActionError> {
    serde_json::to_value(value).map_err(|e| ActionError::internal(e.to_string()))
}
