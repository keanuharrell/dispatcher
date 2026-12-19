//! The schemas the `approval.*` actions publish, written out with the
//! descriptions Dispatcher has always shown. The values are the Windlass
//! kernel's types ([`windlass_core::action::PendingApproval`], ...), whose
//! descriptions are product-neutral; these mirrors keep Dispatcher's
//! action schemas (and site/generated/actions.json) exactly as they were.
//! Never constructed: only their `JsonSchema` is used.
#![allow(dead_code)]

use schemars::JsonSchema;
use serde_json::Value;

use crate::policy::RequestTarget;

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

/// Who is invoking an action. Recorded in events and the audit log, and the
/// main input of the approval policy.
///
/// Every variant carries the identity of the connected client, because one
/// long-lived daemon serves many GUI windows, CLI processes and MCP clients.
///
/// Serialized as `{ "kind": "agent", "session": "..." }`.
#[derive(JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CallerSchema {
    /// The desktop app (palette, keybinding, button); `client` identifies
    /// the window or app connection.
    Ui { client: String },
    /// The `dispatch` CLI; `client` identifies the CLI process/connection.
    Cli { client: String },
    /// The built-in agent, in a given chat session.
    Agent { session: String },
    /// An external MCP client, identified by its client name.
    Mcp { client: String },
    /// A coding agent running `dispatch` through its shell tool, detected
    /// by the CLI from the environment its harness sets (`CLAUDECODE`,
    /// `CODEX_SANDBOX`, `CURSOR_AGENT`, `DISPATCHER_CALLER=agent`, ...;
    /// ARCHITECTURE.md §8b, "Agent-driven CLI calls"). `harness` names it
    /// (`claude-code`, `codex`, `cursor`, ...). Gets the same policy as an
    /// MCP client; one harness's CLI calls share session grants. Detection
    /// is best effort: this is a label, not authentication.
    AgentCli { harness: String },
}

/// Why an approval asks, beyond its one-line prompt: the deciding rule and
/// the resolved request. Carried by [`PendingApproval`] and
/// [`Event::ApprovalRequested`].
#[derive(JsonSchema)]
pub struct ApprovalContextSchema {
    /// The rule that asked, `<source>:<id>` (e.g. `builtin:ask`).
    pub rule: String,
    /// Why, in words.
    pub reason: String,
    /// What would be sent, for `request.send`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestTarget>,
}

/// An invocation waiting for a human. What `approval.list` returns and
/// [`Event::ApprovalRequested`] carries.
#[derive(JsonSchema)]
pub struct PendingApprovalSchema {
    /// Pass this to `approval.respond`.
    pub approval_id: String,
    /// Who wants to run the action.
    pub caller: CallerSchema,
    /// The action id, such as `request.send`.
    pub action: String,
    /// The policy's prompt, a one-line description for the user.
    pub summary: String,
    /// The invocation input, with credentials masked
    /// ([`redact_action_input`](super::redact_action_input)).
    pub input: Value,
    /// Unix milliseconds.
    pub created_ms: u64,
    /// Unix milliseconds; the approval is denied as expired after this.
    pub expires_ms: u64,
    /// Whether `allow_session` is remembered; when `false` it counts as
    /// `allow_once` (the action asks every time).
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub grantable: bool,
    /// What an `allow_session` grant covers besides the caller and the
    /// action, e.g. a host; `None`: every call of the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_scope: Option<String>,
    /// The deciding rule and the resolved request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Box<ApprovalContextSchema>>,
    /// The invocation waiting for the answer: its events and audit record
    /// carry the same id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<windlass_core::action::InvocationId>,
}

/// A remembered `allow_session` answer.
#[derive(JsonSchema)]
pub struct SessionGrantSchema {
    /// Pass this to `approval.revoke`.
    pub grant_id: String,
    /// The caller the grant applies to (exactly: one agent session or one
    /// MCP client).
    pub caller: CallerSchema,
    /// The action id the grant applies to.
    pub action: String,
    /// Only calls with this key (e.g. a host) are covered; `None`: every
    /// call of the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Who answered `allow_session`.
    pub granted_by: CallerSchema,
    /// Unix milliseconds.
    pub granted_ms: u64,
}

/// Output of `approval.list`.
#[derive(JsonSchema)]
pub struct ListApprovalsOutput {
    /// Pending approvals, oldest first.
    pub approvals: Vec<PendingApprovalSchema>,
}

/// Output of `approval.respond`.
#[derive(JsonSchema)]
pub struct RespondApprovalOutput {
    /// The approval that was answered.
    pub approval_id: String,
    pub decision: windlass_core::action::ApprovalDecision,
    /// Who was waiting.
    pub caller: CallerSchema,
    /// The action that was waiting.
    pub action: String,
}

/// Output of `approval.grants`.
#[derive(JsonSchema)]
pub struct ListGrantsOutput {
    /// Session grants, oldest first.
    pub grants: Vec<SessionGrantSchema>,
}

/// Output of `approval.revoke`.
#[derive(JsonSchema)]
pub struct RevokeGrantOutput {
    /// The grant that was removed.
    pub grant: SessionGrantSchema,
}
