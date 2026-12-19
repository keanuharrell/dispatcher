//! `workspace.open`, `workspace.create` and `workspace.list`.

use crate::action::ActionContextExt;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::error::WorkspaceError;
use crate::events::Event;
use crate::id::validate_segment;
use crate::model::Environment;
use crate::policy::KnownWorkspaces;
use crate::state::{WorkspaceHandle, Workspaces};
use crate::store::FsStore;
use crate::workspace::{Diagnostic, MANIFEST_FILE, NewWorkspace, TreeNode, Workspace};

/// Input of `workspace.open`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenWorkspaceInput {
    /// Absolute path of the workspace root (the directory holding
    /// dispatcher.toml) or of any file or directory inside it.
    #[schemars(length(min = 1))]
    pub path: PathBuf,
}

/// A workspace environment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnvironmentSummary {
    /// Key to pass as `env` (the file stem, e.g. "dev").
    pub key: String,
    /// Display name; the key when the file sets none.
    pub name: String,
    /// Names of the environment's `[vars]`, sorted. Values are not
    /// included; read them from the file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<String>,
    /// Names of the secrets the environment declares, sorted. Their values
    /// live in the OS keychain and are never returned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
}

/// An open workspace, as `workspace.open` describes it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceSummary {
    /// Workspace id. Pass it (or `root`) as `workspace` to other actions.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Canonical absolute path of the workspace root.
    pub root: String,
    /// Environment used when none is given.
    pub default_environment: Option<String>,
    /// Environments, sorted by key.
    pub environments: Vec<EnvironmentSummary>,
    /// Names of the workspace-wide variables (dispatcher.toml `[vars]` and
    /// .dispatcher/local.toml `[vars]`), sorted. Values are not included. With an environment's `vars` and `secrets` these are the
    /// names `{{variables}}` can use (besides invocation vars).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vars: Vec<String>,
    /// Files that could not be loaded and were skipped.
    pub diagnostics: Vec<Diagnostic>,
}

impl WorkspaceSummary {
    fn of(handle: &WorkspaceHandle, ws: &Workspace) -> Self {
        let manifest = ws.manifest();
        Self {
            id: handle.id().to_owned(),
            name: manifest.name.clone(),
            root: handle.root().to_string_lossy().into_owned(),
            default_environment: manifest.default_environment.clone(),
            environments: ws
                .environments()
                .map(|(key, env)| EnvironmentSummary {
                    key: key.to_owned(),
                    name: env.name.clone().unwrap_or_else(|| key.to_owned()),
                    vars: sorted_names(env.vars.keys()),
                    secrets: sorted_names(env.secrets.keys()),
                })
                .collect(),
            vars: sorted_names(
                manifest
                    .vars
                    .keys()
                    .chain(ws.local().into_iter().flat_map(|l| l.vars.keys())),
            ),
            diagnostics: ws.diagnostics().to_vec(),
        }
    }
}

/// Names, sorted and without duplicates.
fn sorted_names<'a>(names: impl Iterator<Item = &'a String>) -> Vec<String> {
    names
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Output of `workspace.open`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OpenWorkspaceOutput {
    pub workspace: WorkspaceSummary,
    /// The request tree. In each folder, the children its folder.toml
    /// `order` lists come first, in that order; then folders, then
    /// requests, each sorted by name. Folders show their folder.toml `name`.
    pub tree: Vec<TreeNode>,
    /// The top-level `order` from requests/folder.toml (child slugs), which
    /// the tree's roots follow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
}

/// `workspace.open`: open (or re-attach to) a workspace.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenWorkspace;

impl Action for OpenWorkspace {
    const ID: &'static str = "workspace.open";
    const TITLE: &'static str = "Open Workspace";
    const DESCRIPTION: &'static str = "Open a Dispatcher workspace (a directory with a dispatcher.toml) and return its summary and request tree. \
`path` may be the root or any path inside it. Opening an already open workspace is cheap and returns the same workspace. \
The returned `workspace.id` (or root) is what other actions take as `workspace`; when only one workspace is open you can omit it. \
The tree lists every request id (e.g. \"users/create-user\"); read one with request.get.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = OpenWorkspaceInput;
    type Output = OpenWorkspaceOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: OpenWorkspaceInput,
    ) -> BoxFuture<'static, Result<OpenWorkspaceOutput, ActionError>> {
        async move {
            let workspaces = cx.service::<Workspaces>()?;
            let (handle, opened) = workspaces.open_tracked(&input.path)?;
            // The user opened it, or the policy let an agent (ARCHITECTURE.md
            // §5, "Secrets").
            if let Some(known) = cx.services().get::<KnownWorkspaces>() {
                known.record(handle.root(), handle.id());
            }
            let output = {
                let ws = handle.read();
                OpenWorkspaceOutput {
                    workspace: WorkspaceSummary::of(&handle, &ws),
                    tree: ws.tree(),
                    order: ws.root_order().to_vec(),
                }
            };
            if opened {
                cx.events().emit(Event::WorkspaceOpened {
                    workspace_id: handle.id().to_owned(),
                    root: output.workspace.root.clone(),
                });
            }
            Ok(output)
        }
        .boxed()
    }
}

/// Input of `workspace.create`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateWorkspaceInput {
    /// Absolute path of the directory to create the workspace in. It is
    /// created if missing; it must not already hold a dispatcher.toml.
    #[schemars(length(min = 1))]
    pub path: PathBuf,
    /// Display name. Defaults to the directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub name: Option<String>,
    /// Workspace-wide variables (the manifest's `[vars]`).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// Environments by key (the file stem, e.g. "dev"), in order. Defaults
    /// to one `dev` environment named "Development".
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub environments: IndexMap<String, Environment>,
    /// Key of the environment used when none is given. Defaults to the first
    /// environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_environment: Option<String>,
}

/// `workspace.create`: create a workspace and open it.
#[derive(Debug, Clone, Copy, Default)]
pub struct CreateWorkspace;

impl Action for CreateWorkspace {
    const ID: &'static str = "workspace.create";
    const TITLE: &'static str = "Create Workspace";
    const DESCRIPTION: &'static str = "Create a new Dispatcher workspace in a directory (created if missing) and open it: \
dispatcher.toml with a new id, one file per environment under environments/, an empty requests/ and a .gitignore for .dispatcher/. \
`path` must be absolute and must not already be a workspace (`conflict`). Without `environments`, one `dev` environment is created. \
Returns the same summary and tree as workspace.open; add requests with request.create.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = CreateWorkspaceInput;
    type Output = OpenWorkspaceOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CreateWorkspaceInput,
    ) -> BoxFuture<'static, Result<OpenWorkspaceOutput, ActionError>> {
        async move {
            validate_create(&input)?;
            let dir = &input.path;
            std::fs::create_dir_all(dir).map_err(|e| {
                ActionError::failed(format!("cannot create {}: {e}", dir.display()))
                    .with_details(json!({ "path": dir.to_string_lossy() }))
            })?;
            let dir = std::fs::canonicalize(dir).map_err(|e| {
                ActionError::failed(format!("cannot resolve {}: {e}", dir.display()))
            })?;
            let spec = NewWorkspace {
                name: input.name.clone().unwrap_or_else(|| {
                    dir.file_name().map_or_else(
                        || "My API".to_owned(),
                        |n| n.to_string_lossy().into_owned(),
                    )
                }),
                default_environment: input.default_environment,
                vars: input.vars,
                environments: input.environments,
            };
            match Workspace::create(Arc::new(FsStore::new(&dir)), &spec) {
                Ok(_) => {}
                Err(WorkspaceError::AlreadyInitialized) => {
                    return Err(ActionError::conflict(format!(
                        "{} is already a Dispatcher workspace (it has a {MANIFEST_FILE}); open it with workspace.open",
                        dir.display()
                    ))
                    .with_details(json!({ "path": dir.to_string_lossy() })));
                }
                Err(e) => return Err(e.into()),
            }
            let workspaces = cx.service::<Workspaces>()?;
            let (handle, opened) = workspaces.open_tracked(&dir)?;
            if let Some(known) = cx.services().get::<KnownWorkspaces>() {
                known.record(handle.root(), handle.id());
            }
            let output = {
                let ws = handle.read();
                OpenWorkspaceOutput {
                    workspace: WorkspaceSummary::of(&handle, &ws),
                    tree: ws.tree(),
                    order: ws.root_order().to_vec(),
                }
            };
            if opened {
                cx.events().emit(Event::WorkspaceOpened {
                    workspace_id: handle.id().to_owned(),
                    root: output.workspace.root.clone(),
                });
            }
            Ok(output)
        }
        .boxed()
    }
}

/// The checks `workspace.create` makes before touching the disk:
/// `invalid_input` with `[{ path, message }]` details.
fn validate_create(input: &CreateWorkspaceInput) -> Result<(), ActionError> {
    let invalid = |path: &str, message: String| {
        ActionError::invalid_input(message.clone())
            .with_details(json!([{ "path": path, "message": message }]))
    };
    if !input.path.is_absolute() {
        return Err(invalid(
            "/path",
            format!("path must be absolute, got {:?}", input.path),
        ));
    }
    if let Some(name) = &input.name
        && name.trim().is_empty()
    {
        return Err(invalid("/name", "name must not be empty".to_owned()));
    }
    for key in input.environments.keys() {
        if let Err(reason) = validate_segment(key) {
            return Err(invalid(
                &format!("/environments/{key}"),
                format!("invalid environment key {key:?}: {reason}"),
            ));
        }
    }
    if let Some(key) = &input.default_environment {
        let known = if input.environments.is_empty() {
            key == crate::workspace::DEFAULT_ENVIRONMENT
        } else {
            input.environments.contains_key(key)
        };
        if !known {
            return Err(invalid(
                "/default_environment",
                format!("default_environment {key:?} is not one of the environments"),
            ));
        }
    }
    Ok(())
}

/// Input of `workspace.list` (no parameters).
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListWorkspacesInput {}

/// One open workspace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct WorkspaceListItem {
    /// Workspace id; pass it as `workspace` to other actions.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Canonical absolute path of the workspace root.
    pub root: String,
    /// Number of loaded requests.
    pub request_count: usize,
}

/// Output of `workspace.list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ListWorkspacesOutput {
    /// Open workspaces, sorted by root.
    pub workspaces: Vec<WorkspaceListItem>,
}

/// `workspace.list`: the workspaces open in this Dispatcher.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListWorkspaces;

impl Action for ListWorkspaces {
    const ID: &'static str = "workspace.list";
    const TITLE: &'static str = "List Open Workspaces";
    const DESCRIPTION: &'static str = "List the workspaces currently open in Dispatcher (by any client), with their id, name, root and request count. \
Use it to find the `workspace` value other actions need when several workspaces are open. Cheap; takes no input.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListWorkspacesInput;
    type Output = ListWorkspacesOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: ListWorkspacesInput,
    ) -> BoxFuture<'static, Result<ListWorkspacesOutput, ActionError>> {
        async move {
            let workspaces = cx
                .service::<Workspaces>()?
                .list()
                .into_iter()
                .map(|handle| {
                    let ws = handle.read();
                    WorkspaceListItem {
                        id: handle.id().to_owned(),
                        name: ws.manifest().name.clone(),
                        root: handle.root().to_string_lossy().into_owned(),
                        request_count: ws.requests().count(),
                    }
                })
                .collect();
            Ok(ListWorkspacesOutput { workspaces })
        }
        .boxed()
    }
}
