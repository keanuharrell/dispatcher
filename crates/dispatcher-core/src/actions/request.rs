//! `request.get`, `request.create`, `request.update` and `request.delete`.
//!
//! Every handler re-reads the request's file under the workspace write lock
//! before acting, so edits made outside Dispatcher (by hand, by `git pull`, or
//! by an agent editing files directly) are seen even before a file watcher
//! exists, and revision checks compare against what is really on disk.

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::patch::RequestPatch;
use super::{request_changed, resolve};
use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::error::WorkspaceError;
use crate::id::RequestId;
use crate::model::{Method, Request};
use crate::state::WorkspaceHandle;
use crate::workspace::{Revision, Workspace};

/// Upper bound on `-2`, `-3`, … suffixes tried when slugs collide.
const MAX_SLUG_SUFFIX: u32 = 10_000;

/// Re-reads the request file and returns the request and its revision.
/// Emits `RequestChanged` if the file changed on disk since it was loaded.
pub(super) fn refresh(
    cx: &ActionContext,
    handle: &WorkspaceHandle,
    ws: &mut Workspace,
    id: &RequestId,
) -> Result<(Request, Revision), ActionError> {
    let before = ws.request(id).map(|(_, rev)| rev);
    ws.reload_request(id)?;
    let after = ws.request(id).map(|(r, rev)| (r.clone(), rev));
    if before != after.as_ref().map(|(_, rev)| *rev) {
        request_changed(cx, handle, id);
    }
    after.ok_or_else(|| not_found(ws, id))
}

/// `not_found`, or `failed` with the parse error if the file exists but is
/// broken.
fn not_found(ws: &Workspace, id: &RequestId) -> ActionError {
    let path = id.to_workspace_path();
    match ws.diagnostics().iter().find(|d| d.path == path) {
        Some(diagnostic) => ActionError::failed(format!(
            "request {id} exists but could not be parsed: {diagnostic}"
        ))
        .with_details(json!({ "id": id, "diagnostic": diagnostic })),
        None => ActionError::from(WorkspaceError::RequestNotFound(id.clone())),
    }
}

fn conflict(id: &RequestId, current: Revision) -> ActionError {
    ActionError::from(WorkspaceError::Conflict {
        id: id.clone(),
        current: Some(current),
    })
}

/// A free id for a new request named `name` in `folder`:
/// `folder/slugify(name)`, with `-2`, `-3`, … appended on collision (a
/// broken file on disk counts too).
pub(super) fn unique_id(
    ws: &Workspace,
    folder: Option<&str>,
    name: &str,
) -> Result<RequestId, ActionError> {
    let folder = folder
        .map(|f| f.trim_matches('/'))
        .filter(|f| !f.is_empty());
    let slug = RequestId::slugify(name);
    let make_id = |stem: &str| {
        let raw = match folder {
            Some(folder) => format!("{folder}/{stem}"),
            None => stem.to_owned(),
        };
        RequestId::new(raw).map_err(|e| {
            ActionError::invalid_input(format!("invalid folder: {e}"))
                .with_details(json!([{ "path": "/folder", "message": e.to_string() }]))
        })
    };
    let mut id = make_id(&slug)?;
    let mut suffix = 1;
    while ws.request(&id).is_some()
        || ws
            .store()
            .exists(&id.to_workspace_path())
            .map_err(WorkspaceError::from)?
    {
        suffix += 1;
        if suffix > MAX_SLUG_SUFFIX {
            return Err(ActionError::failed(format!(
                "too many requests named like {slug:?}; pick another name"
            )));
        }
        id = make_id(&format!("{slug}-{suffix}"))?;
    }
    Ok(id)
}

/// A request and the revision of its file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RequestOutput {
    pub request: Request,
    /// Revision of the file now on disk. Pass it as `expected_revision` to
    /// request.update or request.delete to fail instead of overwriting
    /// someone else's change.
    pub revision: Revision,
}

/// Input of `request.get`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetRequestInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request id, e.g. "users/create-user".
    pub id: RequestId,
}

/// `request.get`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GetRequest;

impl Action for GetRequest {
    const ID: &'static str = "request.get";
    const TITLE: &'static str = "Get Request";
    const DESCRIPTION: &'static str = "Read a saved request: name, method, URL, query params, headers, body and settings, \
exactly as stored ({{variables}} are not resolved), plus its `revision`. \
Ids are paths under requests/ without .toml, e.g. \"users/create-user\"; workspace.open returns the full tree.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = GetRequestInput;
    type Output = RequestOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: GetRequestInput,
    ) -> BoxFuture<'static, Result<RequestOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let mut ws = handle.write();
            let (request, revision) = refresh(&cx, &handle, &mut ws, &input.id)?;
            Ok(RequestOutput { request, revision })
        }
        .boxed()
    }
}

/// Input of `request.create`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRequestInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under requests/, e.g. "users" or "admin/users". Created if
    /// missing. Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// Display name. The file name (and so the id) is derived from it.
    #[schemars(length(min = 1))]
    pub name: String,
    /// HTTP method. Defaults to GET.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<Method>,
    /// URL; may contain {{variables}}. Defaults to empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Output of `request.create`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreateRequestOutput {
    /// The new request's id.
    pub id: RequestId,
    pub request: Request,
    pub revision: Revision,
}

/// `request.create`.
#[derive(Debug, Clone, Copy, Default)]
pub struct CreateRequest;

impl Action for CreateRequest {
    const ID: &'static str = "request.create";
    const TITLE: &'static str = "New Request";
    const DESCRIPTION: &'static str = "Create a new saved request file. The id is `folder/slug-of-name` \
(\"Create user\" in folder \"users\" becomes \"users/create-user\"); if that id is taken, `-2`, `-3`, … is appended, \
so always use the returned `id`. Only name, method and URL are set here; add headers, query params, a body or settings \
afterwards with request.update.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = CreateRequestInput;
    type Output = CreateRequestOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CreateRequestInput,
    ) -> BoxFuture<'static, Result<CreateRequestOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let request = Request::new(
                input.name,
                input.method.unwrap_or_default(),
                input.url.unwrap_or_default(),
            );

            let mut ws = handle.write();
            let id = unique_id(&ws, input.folder.as_deref(), &request.name)?;
            let revision = ws.save_request(&id, &request, None)?;
            drop(ws);
            request_changed(&cx, &handle, &id);
            Ok(CreateRequestOutput {
                id,
                request,
                revision,
            })
        }
        .boxed()
    }
}

/// Input of `request.update`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequestInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request id, e.g. "users/create-user".
    pub id: RequestId,
    /// The fields to change.
    pub patch: RequestPatch,
    /// If set, the update fails with code `conflict` unless the file still
    /// has this revision (from request.get or a previous update). Omit it to
    /// apply the patch on top of whatever is on disk now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>,
}

/// `request.update`.
#[derive(Debug, Clone, Copy, Default)]
pub struct UpdateRequest;

impl Action for UpdateRequest {
    const ID: &'static str = "request.update";
    const TITLE: &'static str = "Update Request";
    const DESCRIPTION: &'static str = "Change some fields of a saved request and save it, keeping the file's comments and formatting. \
`patch` fields are all optional: name, method, url and mode replace the value; `body` replaces the whole body \
(e.g. {\"type\":\"json\",\"content\":\"{...}\"}, or {\"type\":\"none\"}); `settings` merges field by field (null resets a setting). \
`headers` and `query` are lists of operations applied in order: \
{\"op\":\"set\",\"name\":\"Accept\",\"value\":\"application/json\"} replaces every entry with that name (headers match case-insensitively) or appends one; \
{\"op\":\"remove\",\"name\":\"X-Debug\"} removes every entry with that name; \
{\"op\":\"replace_all\",\"items\":[{\"name\":\"page\",\"value\":\"1\"}]} replaces the list. \
Pass `expected_revision` to get a `conflict` error (with details.current_revision) instead of overwriting a concurrent change. \
Returns the saved request and its new revision.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = UpdateRequestInput;
    type Output = RequestOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: UpdateRequestInput,
    ) -> BoxFuture<'static, Result<RequestOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let mut ws = handle.write();
            let (current, revision) = refresh(&cx, &handle, &mut ws, &input.id)?;
            if let Some(expected) = input.expected_revision
                && expected != revision
            {
                return Err(conflict(&input.id, revision));
            }
            let mut request = current.clone();
            input.patch.apply(&mut request);
            if request == current {
                return Ok(RequestOutput { request, revision });
            }
            let revision = ws.save_request(&input.id, &request, Some(revision))?;
            drop(ws);
            request_changed(&cx, &handle, &input.id);
            Ok(RequestOutput { request, revision })
        }
        .boxed()
    }
}

/// Input of `request.delete`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequestInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Request id, e.g. "users/create-user".
    pub id: RequestId,
    /// If set, the delete fails with code `conflict` unless the file still has
    /// this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>,
}

/// Output of `request.delete`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteRequestOutput {
    /// The deleted request's id.
    pub id: RequestId,
}

/// `request.delete`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeleteRequest;

impl Action for DeleteRequest {
    const ID: &'static str = "request.delete";
    const TITLE: &'static str = "Delete Request";
    const DESCRIPTION: &'static str = "Delete a saved request's file. This cannot be undone from Dispatcher (use version control). \
Pass `expected_revision` to fail with `conflict` if the file changed since you read it.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = DeleteRequestInput;
    type Output = DeleteRequestOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: DeleteRequestInput,
    ) -> BoxFuture<'static, Result<DeleteRequestOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let mut ws = handle.write();
            let (_, revision) = refresh(&cx, &handle, &mut ws, &input.id)?;
            if let Some(expected) = input.expected_revision
                && expected != revision
            {
                return Err(conflict(&input.id, revision));
            }
            ws.delete_request(&input.id, Some(revision))?;
            drop(ws);
            request_changed(&cx, &handle, &input.id);
            Ok(DeleteRequestOutput { id: input.id })
        }
        .boxed()
    }
}
