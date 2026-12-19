//! Errors at the action boundary ([`ActionError`]) and at registration time
//! ([`RegistryError`]).

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::id::InvalidActionId;

/// Stable, machine-readable error code. Serialized in `snake_case`.
///
/// Agents, MCP clients and the CLI see these exact strings, so treat them as a
/// public contract: add codes, don't rename them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// No action (or no target object) with that id.
    NotFound,
    /// The input failed schema validation or could not be deserialized.
    /// `details` is a list of `{ "path", "message" }` objects.
    InvalidInput,
    /// The approval policy refused the call.
    Denied,
    /// The approval policy wants a human to confirm the call first.
    ApprovalRequired,
    /// The handler ran and failed.
    Failed,
    /// The invocation was cancelled.
    Cancelled,
    /// A transport (network, another process, ...) failed.
    Transport,
    /// A bug or misconfiguration inside the app (missing service, output
    /// that doesn't match its schema, ...).
    Internal,
    /// The action exists but doesn't support this call.
    Unsupported,
    /// The target changed since the caller read it (optimistic concurrency).
    /// `details.current_revision` is the revision now on disk (`null` if the
    /// target was deleted); re-read and retry.
    Conflict,
}

impl ErrorCode {
    /// The wire name, e.g. `"invalid_input"`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::InvalidInput => "invalid_input",
            Self::Denied => "denied",
            Self::ApprovalRequired => "approval_required",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Transport => "transport",
            Self::Internal => "internal",
            Self::Unsupported => "unsupported",
            Self::Conflict => "conflict",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The structured error every caller (UI, CLI, agent, MCP) gets back from an
/// action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ActionError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ActionError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// Attaches machine-readable details.
    #[must_use]
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, message)
    }
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message)
    }
    pub fn denied(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Denied, message)
    }
    pub fn approval_required(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::ApprovalRequired, message)
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Failed, message)
    }
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Cancelled, message)
    }
    pub fn transport(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Transport, message)
    }
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unsupported, message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, message)
    }
}

/// Errors raised while building the registry. These are programming or
/// plugin errors, not user errors, so they never reach an action caller.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error(transparent)]
    InvalidId(#[from] InvalidActionId),
    #[error("action {0} is already registered")]
    Duplicate(String),
    #[error("action {id}: invalid {which} schema: {message}")]
    InvalidSchema {
        id: String,
        which: &'static str,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serializes_with_snake_case_code() {
        let err = ActionError::approval_required("confirm?").with_details(json!({"a": 1}));
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({"code": "approval_required", "message": "confirm?", "details": {"a": 1}})
        );
        assert_eq!(err.to_string(), "approval_required: confirm?");
        let plain = serde_json::to_value(ActionError::failed("x")).unwrap();
        assert_eq!(plain, json!({"code": "failed", "message": "x"}));
    }

    #[test]
    fn as_str_matches_serde() {
        for code in [
            ErrorCode::NotFound,
            ErrorCode::InvalidInput,
            ErrorCode::Denied,
            ErrorCode::ApprovalRequired,
            ErrorCode::Failed,
            ErrorCode::Cancelled,
            ErrorCode::Transport,
            ErrorCode::Internal,
            ErrorCode::Unsupported,
            ErrorCode::Conflict,
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), json!(code.as_str()));
        }
    }
}
