//! `workspace.open` and `workspace.list`.

use std::path::PathBuf;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::events::Event;
use crate::state::{WorkspaceHandle, Workspaces};
use crate::workspace::{Diagnostic, TreeNode, Workspace};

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
                })
                .collect(),
            diagnostics: ws.diagnostics().to_vec(),
        }
    }
}

/// Output of `workspace.open`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct OpenWorkspaceOutput {
    pub workspace: WorkspaceSummary,
    /// The request tree: folders first, then requests, each sorted by name.
    pub tree: Vec<TreeNode>,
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
            let output = {
                let ws = handle.read();
                OpenWorkspaceOutput {
                    workspace: WorkspaceSummary::of(&handle, &ws),
                    tree: ws.tree(),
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
