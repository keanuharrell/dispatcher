//! The event bus: a broadcast channel the app (and later the agent and MCP
//! server) subscribe to so they can refresh whatever an action changed.
//!
//! The bus is the Windlass kernel's ([`windlass_core::events`]); [`Event`]
//! is Dispatcher's item type: the kernel's events (actions, jobs,
//! approvals) and Dispatcher's own (workspaces, requests, responses, the
//! browser bridge, the agent) in one flat enum.
//!
//! Ids are plain strings here so this module doesn't depend on the workspace
//! model types.

use serde::{Deserialize, Serialize};

use serde_json::Value;
pub use windlass_core::events::{EVENT_BUS_CAPACITY, EventSink};

use crate::action::{ApprovalOutcome, Caller, ErrorCode, InvocationId, JobId, JobStatus, LogLevel};

/// Something that happened. Serialized as `{ "type": "action_completed", ... }`
/// for the wire (daemon clients), and deserialized by them. Non-exhaustive:
/// new events are added freely, so match with a wildcard arm (and a client
/// should skip a `type` it doesn't know).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Event {
    /// An action ran to completion.
    ActionCompleted {
        id: String,
        caller: Caller,
        duration_ms: u64,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// An invocation failed at any stage (lookup, validation, policy, handler).
    ActionFailed {
        id: String,
        caller: Caller,
        code: ErrorCode,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// Runtime actions were added, removed or changed (MCP client tools;
    /// `Registry::register_runtime` and friends). Re-fetch the action list.
    /// A changed action is listed under both `removed` and `added`.
    ActionsChanged {
        added: Vec<String>,
        removed: Vec<String>,
    },
    /// A workspace was opened (not emitted when an already open workspace is
    /// opened again).
    WorkspaceOpened {
        /// The workspace id (the manifest `id`).
        workspace_id: String,
        /// Canonical root directory.
        root: String,
    },
    /// A request was created, updated or deleted. Re-fetch it with
    /// `request.get`; `not_found` means it was deleted.
    RequestChanged {
        /// The workspace id (the manifest `id`).
        workspace_id: String,
        /// The request id, such as `users/create-user`.
        id: String,
    },
    /// A workspace file other than a request changed on disk: the manifest
    /// (`dispatcher.toml`) or an environment (`environments/<key>.toml`).
    /// Emitted by the daemon's file watcher; re-fetch the workspace with
    /// `workspace.open`.
    WorkspaceChanged {
        /// The workspace id (the manifest `id`, as it was when opened).
        workspace_id: String,
        /// The changed file, relative to the workspace root, with `/`
        /// separators, such as `environments/dev.toml`.
        path: String,
    },
    /// `request.send` stored a response. Fetch it with `response.get`.
    ResponseReceived {
        /// The workspace id (the manifest `id`).
        workspace_id: String,
        /// The request id, such as `users/create-user`.
        request_id: String,
        /// The stored response's id.
        response_id: String,
    },
    /// A background job began running.
    JobStarted {
        job_id: JobId,
        action: String,
        caller: Caller,
    },
    /// Progress reported by a job's handler.
    JobProgress {
        job_id: JobId,
        message: Option<String>,
        fraction: Option<f32>,
    },
    /// A log line from a job's handler.
    JobLog {
        job_id: JobId,
        level: LogLevel,
        message: String,
    },
    /// A job ended. Fetch its result with `JobManager::job`.
    JobFinished {
        job_id: JobId,
        status: JobStatus,
        /// Set when the job failed or was cancelled.
        error_code: Option<ErrorCode>,
    },
    /// An invocation is waiting for the user's approval. Answer it with
    /// `approval.respond { approval_id, decision }`; `approval.list` shows
    /// every pending one.
    ApprovalRequested {
        approval_id: String,
        /// Who wants to run the action.
        caller: Caller,
        /// The action id.
        action: String,
        /// One line for the user, from the policy.
        summary: String,
        /// The input, with credentials masked.
        input: Value,
        /// Unix milliseconds.
        created_ms: u64,
        /// Unix milliseconds; denied as expired after this.
        expires_ms: u64,
        /// Whether `allow_session` is remembered (else it counts as
        /// `allow_once`).
        #[serde(
            default = "crate::events::yes",
            skip_serializing_if = "crate::events::is_true"
        )]
        grantable: bool,
        /// What an `allow_session` grant covers besides caller and action
        /// (e.g. a host).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_scope: Option<String>,
        /// The deciding rule and the resolved request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<Box<crate::action::ApprovalContext>>,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// A pending approval ended: answered, expired or cancelled.
    ApprovalResolved {
        approval_id: String,
        /// Who wanted to run the action.
        caller: Caller,
        action: String,
        decision: ApprovalOutcome,
        /// Who answered; `None` when it expired or was cancelled.
        by: Option<Caller>,
        /// The responder's reason, or why it ended without an answer.
        reason: Option<String>,
        /// The invocation it belongs to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invocation_id: Option<InvocationId>,
    },
    /// The browser bridge changed (ARCHITECTURE.md §8c): an extension
    /// connected or left, capture started or stopped, or captures arrived
    /// (at most every 500 ms). Re-fetch details with `browser.status`.
    BrowserChanged {
        /// Whether any extension is connected.
        connected: bool,
        /// How many extensions (browser profiles) are connected.
        peers: usize,
        /// Whether capture is on.
        capturing: bool,
        /// Captures held by the daemon.
        captured: usize,
        /// Running Dispatcher browser sessions (CDP, §8d).
        #[serde(default)]
        sessions: usize,
    },
    /// The built-in agent streamed answer text (`agent.run`).
    AgentDelta { session: String, text: String },
    /// The agent streamed a progress update between tool calls (never its
    /// hidden reasoning).
    AgentThinking { session: String, text: String },
    /// The agent is calling an action. `input` is redacted.
    AgentToolCall {
        session: String,
        call_id: String,
        action: String,
        input: Value,
    },
    /// An agent tool call finished; `summary` is a short, redacted line.
    AgentToolResult {
        session: String,
        call_id: String,
        ok: bool,
        summary: String,
    },
    /// An `agent.run` ended (`end_turn`, `refusal`, `max_tokens`,
    /// `max_iterations`, `cancelled`, `error`, ...).
    AgentFinished {
        session: String,
        stop_reason: String,
    },
}

/// Dispatcher's event bus: the kernel's broadcast bus carrying [`Event`].
/// Works without a tokio runtime (it only uses `tokio::sync`).
pub type EventBus = windlass_core::events::EventBus<Event>;

/// The kernel's events, as the same variants of [`Event`] (the wire format
/// is the same: see `tests/event_json.rs`).
impl From<windlass_core::events::Event> for Event {
    fn from(event: windlass_core::events::Event) -> Self {
        use windlass_core::events::Event as K;
        match event {
            K::ActionCompleted {
                id,
                caller,
                duration_ms,
                invocation_id,
            } => Self::ActionCompleted {
                id,
                caller,
                duration_ms,
                invocation_id,
            },
            K::ActionFailed {
                id,
                caller,
                code,
                invocation_id,
            } => Self::ActionFailed {
                id,
                caller,
                code,
                invocation_id,
            },
            K::ActionsChanged { added, removed } => Self::ActionsChanged { added, removed },
            K::JobStarted {
                job_id,
                action,
                caller,
            } => Self::JobStarted {
                job_id,
                action,
                caller,
            },
            K::JobProgress {
                job_id,
                message,
                fraction,
            } => Self::JobProgress {
                job_id,
                message,
                fraction,
            },
            K::JobLog {
                job_id,
                level,
                message,
            } => Self::JobLog {
                job_id,
                level,
                message,
            },
            K::JobFinished {
                job_id,
                status,
                error_code,
            } => Self::JobFinished {
                job_id,
                status,
                error_code,
            },
            K::ApprovalRequested {
                approval_id,
                caller,
                action,
                summary,
                input,
                created_ms,
                expires_ms,
                grantable,
                grant_scope,
                context,
                invocation_id,
            } => Self::ApprovalRequested {
                approval_id,
                caller,
                action,
                summary,
                input,
                created_ms,
                expires_ms,
                grantable,
                grant_scope,
                context,
                invocation_id,
            },
            K::ApprovalResolved {
                approval_id,
                caller,
                action,
                decision,
                by,
                reason,
                invocation_id,
            } => Self::ApprovalResolved {
                approval_id,
                caller,
                action,
                decision,
                by,
                reason,
                invocation_id,
            },
        }
    }
}

fn yes() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn emit_without_subscribers_is_fine() {
        EventBus::new().emit(Event::RequestChanged {
            workspace_id: "w".into(),
            id: "r".into(),
        });
    }

    #[test]
    fn subscribers_receive_events() {
        let bus = EventBus::new();
        let mut rx = bus.subscribe();
        let clone = bus.clone();
        let opened = Event::WorkspaceOpened {
            workspace_id: "w".into(),
            root: "/w".into(),
        };
        clone.emit(opened.clone());
        assert_eq!(rx.try_recv().unwrap(), opened);
    }

    #[test]
    fn serializes_tagged() {
        let event = Event::ActionFailed {
            id: "test.echo".into(),
            caller: Caller::Agent {
                session: "s1".into(),
            },
            code: ErrorCode::Denied,
            invocation_id: None,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({
                "type": "action_failed",
                "id": "test.echo",
                "caller": {"kind": "agent", "session": "s1"},
                "code": "denied"
            })
        );
        let back: Event = serde_json::from_value(serde_json::to_value(&event).unwrap()).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn approval_events_round_trip() {
        let requested = Event::ApprovalRequested {
            approval_id: "a1".into(),
            caller: Caller::Mcp {
                client: "claude".into(),
            },
            action: "request.send".into(),
            summary: "MCP client wants to send".into(),
            input: json!({"id": "health", "token": "••••"}),
            created_ms: 1,
            expires_ms: 2,
            grantable: true,
            grant_scope: None,
            context: None,
            invocation_id: None,
        };
        let value = serde_json::to_value(&requested).unwrap();
        assert_eq!(value["type"], "approval_requested");
        assert_eq!(value["caller"], json!({"kind": "mcp", "client": "claude"}));
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, requested);

        let resolved = Event::ApprovalResolved {
            approval_id: "a1".into(),
            caller: Caller::Mcp {
                client: "claude".into(),
            },
            action: "request.send".into(),
            decision: ApprovalOutcome::AllowSession,
            by: Some(Caller::Ui { client: "w".into() }),
            reason: None,
            invocation_id: None,
        };
        let value = serde_json::to_value(&resolved).unwrap();
        assert_eq!(value["type"], "approval_resolved");
        assert_eq!(value["decision"], "allow_session");
        assert_eq!(value["by"], json!({"kind": "ui", "client": "w"}));
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, resolved);

        let expired = Event::ApprovalResolved {
            approval_id: "a2".into(),
            caller: Caller::Agent {
                session: "s".into(),
            },
            action: "request.create".into(),
            decision: ApprovalOutcome::Expired,
            by: None,
            reason: Some("expired".into()),
            invocation_id: None,
        };
        let back: Event = serde_json::from_value(serde_json::to_value(&expired).unwrap()).unwrap();
        assert_eq!(back, expired);
    }
}
