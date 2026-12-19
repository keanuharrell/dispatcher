//! The core actions: workspaces, requests and responses (ARCHITECTURE.md §4,
//! "M1 actions"), approvals, secrets, and cURL/HAR/.http import and export.
//!
//! [`register`] installs the services they use ([`Workspaces`],
//! [`ResponseStore`], [`Transports`], `Arc<dyn SecretStore>`) and registers
//! every action. The host calls it first; modules registered after it (such as the HTTP transports)
//! fetch the shared services with
//! [`RegistryBuilder::get_service`](crate::action::RegistryBuilder::get_service).
//!
//! The handlers do synchronous file I/O on small files while holding a
//! workspace lock for one load or save. The host runs invocations on threads
//! where that is acceptable; see [`crate::state::workspaces`].

mod approval;
mod approval_schema;
mod capture;
mod convert;
mod environment;
mod network;
mod patch;
mod policy;
mod request;
mod response;
mod secret;
mod send;
mod workspace;

use crate::action::ActionContextExt;
use std::sync::Arc;

use serde_json::{Value, json};

pub use approval::{
    ListApprovals, ListApprovalsInput, ListApprovalsOutput, ListGrants, ListGrantsInput,
    ListGrantsOutput, RespondApproval, RespondApprovalInput, RespondApprovalOutput, RevokeGrant,
    RevokeGrantInput, RevokeGrantOutput,
};
pub use capture::{
    CaptureRunInput, ClearCaptures, ClearCapturesOutput, ListCaptures, ListCapturesOutput,
};
pub use convert::{
    ExportHttp, ExportHttpInput, ExportHttpOutput, FromCurl, FromCurlInput, FromCurlOutput,
    FromInline, FromInlineInput, FromInlineOutput, HarImported, HttpImported, ImportCurl,
    ImportCurlInput, ImportCurlOutput, ImportHar, ImportHarInput, ImportHarOutput, ImportHttp,
    ImportHttpInput, ImportHttpOutput, ToCurl, ToCurlInput, ToCurlOutput,
};
pub use environment::{
    EnvironmentOutput, GetEnvironment, GetEnvironmentInput, SecretDeclaration, UpdateEnvironment,
    UpdateEnvironmentInput,
};
pub use network::{DiagnoseNetwork, DiagnoseNetworkInput};
pub use patch::{KeyValueOp, RequestPatch, SettingsPatch};
pub use policy::{
    AddRule, AddRuleInput, ListRules, ListRulesInput, ListRulesOutput, RemoveRule, RemoveRuleInput,
    RuleChangeOutput, RuleView, TestPolicy, TestPolicyInput, TestPolicyOutput,
};
pub use request::{
    CreateRequest, CreateRequestInput, CreateRequestOutput, DeleteRequest, DeleteRequestInput,
    DeleteRequestOutput, GetRequest, GetRequestInput, RequestOutput, UpdateRequest,
    UpdateRequestInput,
};
pub use response::{
    BodyEncoding, BodyMode, DEFAULT_MAX_BODY_BYTES, GetResponse, GetResponseInput, ResponseView,
};
pub use secret::{
    DeleteSecret, DeleteSecretInput, DeleteSecretOutput, ListSecrets, ListSecretsInput,
    ListSecretsOutput, SecretEntry, SetSecret, SetSecretInput, SetSecretOutput,
};
pub use send::{
    CaptureOutput, InlineRequest, ListTransports, ListTransportsInput, ListTransportsOutput,
    SendRequest, SendRequestInput, SendRequestOutput, TransportInfo,
};
pub use workspace::{
    CreateWorkspace, CreateWorkspaceInput, EnvironmentSummary, ListWorkspaces, ListWorkspacesInput,
    ListWorkspacesOutput, OpenWorkspace, OpenWorkspaceInput, OpenWorkspaceOutput,
    WorkspaceListItem, WorkspaceSummary,
};

use crate::action::{ActionContext, ActionError, RegistryBuilder, RegistryError};
use crate::error::WorkspaceError;
use crate::events::Event;
use crate::id::RequestId;
use crate::policy::{KnownWorkspaces, PolicyService};
use crate::secrets::{MemorySecretStore, SecretStore};
use crate::state::{
    CaptureStore, ResponseStore, WorkspaceHandle, WorkspaceRef, Workspaces, WorkspacesError,
};
use crate::transport::Transports;

/// Installs the [`Workspaces`], [`ResponseStore`], [`Transports`] and secret
/// store services (keeping any the host already inserted, e.g. a store with a
/// different history limit) and registers the core actions, including the
/// `approval.*` and `secret.*` actions. The `approval.*` ones need an
/// [`ApprovalBroker`](crate::action::ApprovalBroker) service, which is not
/// installed here (without one they fail with `unsupported`).
///
/// The secret store service is keyed by the type `Arc<dyn SecretStore>`:
/// install one with
/// `builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(store))` (the
/// annotation matters: without it the key would be `Arc<YourStore>`) and read
/// it with `cx.service::<Arc<dyn SecretStore>>()`. Without one, an empty
/// [`MemorySecretStore`] is installed so sends work headless; declared
/// secrets then don't resolve unless given in `vars`.
pub fn register(builder: &mut RegistryBuilder) -> Result<(), RegistryError> {
    if builder.get_service::<Workspaces>().is_none() {
        builder.insert_service(Workspaces::new());
    }
    if builder.get_service::<ResponseStore>().is_none() {
        builder.insert_service(ResponseStore::new());
    }
    if builder.get_service::<CaptureStore>().is_none() {
        builder.insert_service(CaptureStore::new());
    }
    if builder.get_service::<Transports>().is_none() {
        builder.insert_service(Transports::new());
    }
    if builder.get_service::<Arc<dyn SecretStore>>().is_none() {
        builder.insert_service::<Arc<dyn SecretStore>>(Arc::new(MemorySecretStore::new()));
    }
    if builder.get_service::<KnownWorkspaces>().is_none() {
        builder.insert_service(KnownWorkspaces::new());
    }
    if builder.get_service::<PolicyService>().is_none() {
        builder.insert_service(PolicyService::new());
    }
    if let (Some(policy), Some(workspaces)) = (
        builder.get_service::<PolicyService>(),
        builder.get_service::<Workspaces>(),
    ) {
        policy.bind_workspaces(workspaces);
    }
    if let (Some(policy), Some(captures)) = (
        builder.get_service::<PolicyService>(),
        builder.get_service::<CaptureStore>(),
    ) {
        policy.bind_captures(captures);
    }
    if let (Some(policy), Some(known)) = (
        builder.get_service::<PolicyService>(),
        builder.get_service::<KnownWorkspaces>(),
    ) {
        policy.bind_known(known);
    }
    builder
        .register(OpenWorkspace)?
        .register(CreateWorkspace)?
        .register(ListWorkspaces)?
        .register(GetRequest)?
        .register(CreateRequest)?
        .register(UpdateRequest)?
        .register(DeleteRequest)?
        .register(SendRequest)?
        .register(ListTransports)?
        .register(ListCaptures)?
        .register(ClearCaptures)?
        .register(DiagnoseNetwork)?
        .register(GetResponse)?
        .register(ListApprovals)?
        .register(RespondApproval)?
        .register(ListGrants)?
        .register(RevokeGrant)?
        .register(SetSecret)?
        .register(DeleteSecret)?
        .register(ListSecrets)?
        .register(GetEnvironment)?
        .register(UpdateEnvironment)?
        .register(ListRules)?
        .register(AddRule)?
        .register(RemoveRule)?
        .register(TestPolicy)?
        .register(ImportCurl)?
        .register(FromCurl)?
        .register(FromInline)?
        .register(ToCurl)?
        .register(ImportHar)?
        .register(ImportHttp)?
        .register(ExportHttp)?;
    Ok(())
}

/// The workspace an action targets (see [`Workspaces::resolve`]).
fn resolve(cx: &ActionContext, selector: Option<&str>) -> Result<WorkspaceHandle, ActionError> {
    Ok(cx.service::<Workspaces>()?.resolve(selector)?)
}

/// Tells subscribers a request was created, changed or deleted.
fn request_changed(cx: &ActionContext, handle: &WorkspaceHandle, id: &RequestId) {
    cx.events().emit(Event::RequestChanged {
        workspace_id: handle.id().to_owned(),
        id: id.to_string(),
    });
}

fn refs_json(refs: &[WorkspaceRef]) -> Value {
    Value::Array(
        refs.iter()
            .map(|r| json!({ "id": r.id, "root": r.root.to_string_lossy() }))
            .collect(),
    )
}

/// `invalid_input` details are a list of `{ path, message }`; the open
/// workspaces ride along so an agent can pick one.
fn workspace_selector_error(message: String, open: &[WorkspaceRef]) -> ActionError {
    let details = json!([{
        "path": "/workspace",
        "message": message,
        "open_workspaces": refs_json(open),
    }]);
    ActionError::invalid_input(message).with_details(details)
}

impl From<WorkspacesError> for ActionError {
    fn from(err: WorkspacesError) -> Self {
        let message = err.to_string();
        match err {
            WorkspacesError::Path { path, .. } | WorkspacesError::NoWorkspace(path) => {
                ActionError::not_found(message)
                    .with_details(json!({ "path": path.to_string_lossy() }))
            }
            WorkspacesError::Load { source, .. } => {
                let mut mapped = ActionError::from(source);
                mapped.message = message;
                mapped
            }
            WorkspacesError::NoneOpen => workspace_selector_error(message, &[]),
            WorkspacesError::Ambiguous { open } => workspace_selector_error(message, &open),
            WorkspacesError::AmbiguousId { matches, .. } => {
                workspace_selector_error(message, &matches)
            }
            WorkspacesError::NotOpen { open, .. } => ActionError::not_found(message)
                .with_details(json!({ "open_workspaces": refs_json(&open) })),
        }
    }
}

impl From<WorkspaceError> for ActionError {
    fn from(err: WorkspaceError) -> Self {
        let message = err.to_string();
        match err {
            WorkspaceError::RequestNotFound(id) => {
                ActionError::not_found(message).with_details(json!({ "id": id }))
            }
            WorkspaceError::Conflict { id, current } => ActionError::conflict(format!(
                "{message}; re-read it with request.get and retry with the new revision"
            ))
            .with_details(json!({ "id": id, "current_revision": current })),
            WorkspaceError::InvalidRequestId(e) => ActionError::invalid_input(message.clone())
                .with_details(json!([{
                    "path": "/id",
                    "message": e.to_string(),
                }])),
            WorkspaceError::ManifestMissing => ActionError::not_found(message),
            WorkspaceError::InvalidManifest(diagnostic) => {
                ActionError::failed(message).with_details(json!({ "diagnostic": diagnostic }))
            }
            WorkspaceError::UnsupportedFormat { .. } => ActionError::unsupported(message),
            WorkspaceError::AlreadyInitialized | WorkspaceError::Store(_) => {
                ActionError::failed(message)
            }
            WorkspaceError::Serialize { .. } => ActionError::internal(message),
        }
    }
}
