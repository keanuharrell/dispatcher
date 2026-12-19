//! The audit sink: step 6 of the invoke pipeline.

use serde::Serialize;
use serde_json::Value;

use super::SideEffect;
use super::context::Caller;
use super::error::ErrorCode;
use super::invocation::InvocationId;

/// One invocation, as recorded for audit. Every invocation that reaches the
/// pipeline is recorded, including unknown actions, invalid input and policy
/// denials.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditRecord {
    /// When the invocation started, in milliseconds since the Unix epoch.
    pub ts: u64,
    pub caller: Caller,
    /// The action id, as given (it may not exist).
    pub action: String,
    /// The input exactly as the caller sent it. The registry does not redact
    /// it; a sink that persists records is responsible for dropping or masking
    /// sensitive fields before writing them, e.g. with [`redact`](super::redact).
    pub input: Value,
    pub outcome: AuditOutcome,
    pub duration_ms: u64,
    /// The call's effective side effect: the stronger of the action's
    /// declared one and the one its resolved target reported
    /// ([`ApprovalTarget::with_effect`](super::ApprovalTarget::with_effect)).
    /// `None` when the action doesn't exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<SideEffect>,
    /// The call's id (`None` for records that aren't one invocation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invocation_id: Option<InvocationId>,
}

/// How an invocation ended. Serialized as `{ "status": "completed" }` or
/// `{ "status": "failed", "code": ..., "message": ... }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AuditOutcome {
    Completed,
    Failed { code: ErrorCode, message: String },
}

/// Receives one [`AuditRecord`] per invocation. Called synchronously on the
/// invoking task, so implementations should be quick (buffer, or hand off to
/// a writer).
pub trait AuditSink: Send + Sync {
    fn record(&self, record: &AuditRecord);
}

/// Discards every record. The M1 default.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopAudit;

impl AuditSink for NoopAudit {
    fn record(&self, _record: &AuditRecord) {}
}
