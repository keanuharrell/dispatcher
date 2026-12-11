//! The event bus: a broadcast channel the app (and later the agent and MCP
//! server) subscribe to so they can refresh whatever an action changed.
//!
//! Ids are plain strings here so this module doesn't depend on the workspace
//! model types.

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use serde_json::Value;

use crate::action::{ApprovalOutcome, Caller, ErrorCode, JobId, JobStatus, LogLevel};

/// Capacity of the broadcast channel. A subscriber that falls this far behind
/// gets `RecvError::Lagged` and should resynchronize from the source of truth.
pub const EVENT_BUS_CAPACITY: usize = 1024;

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
    },
    /// An invocation failed at any stage (lookup, validation, policy, handler).
    ActionFailed {
        id: String,
        caller: Caller,
        code: ErrorCode,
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
    /// A prompt run started (`prompt.run`, or one model of `prompt.compare`
    /// or one case of `eval.run`, which set `group`).
    PromptRunStarted {
        run_id: String,
        group: Option<String>,
        prompt_id: Option<String>,
        provider: String,
        model: String,
    },
    /// A prompt run streamed answer text. Secret values are masked.
    PromptRunDelta { run_id: String, text: String },
    /// The model called a tool in a prompt run. Secret values are masked.
    PromptRunToolCall {
        run_id: String,
        call_id: String,
        name: String,
        input: Value,
    },
    /// A prompt run ended (`end_turn`, `tool_use`, `max_tokens`, `refusal`,
    /// `max_turns`, `cancelled`, `error`, ...).
    PromptRunFinished {
        run_id: String,
        group: Option<String>,
        ok: bool,
        stop_reason: String,
    },
    /// One case × model of an `eval.run` was graded.
    EvalCaseFinished {
        eval_run_id: String,
        case: String,
        model: String,
        passed: bool,
    },
    /// Lines a followed container wrote (`container.logs { follow: true }`),
    /// batched per chunk the engine sent.
    ContainerLog {
        /// The job following the logs; `None` when the action runs inline.
        job_id: Option<JobId>,
        /// The engine name (`orbstack`, `podman`, ...).
        engine: String,
        /// The container as the caller named it (id, prefix or name).
        container: String,
        lines: Vec<ContainerLogLine>,
    },
    /// Dispatcher changed a container or an image (start, stop, restart,
    /// remove, run, pull). Re-fetch `container.list` / `image.list`.
    /// Changes made outside Dispatcher are not reported.
    ContainerChanged {
        engine: String,
        /// The container id, for container changes.
        container: Option<String>,
        /// The image reference, for image changes.
        image: Option<String>,
        /// `started`, `stopped`, `restarted`, `removed`, `created`,
        /// `pulled` or `image_removed`.
        change: String,
    },
}

/// One line of container output, in [`Event::ContainerLog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContainerLogLine {
    /// `stdout`, `stderr` or `console` (a TTY container's single stream).
    pub stream: String,
    /// The line, without its trailing newline. Invalid UTF-8 is replaced.
    pub text: String,
    /// The engine's RFC 3339 timestamp, when timestamps were requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
}

/// A cloneable handle to the broadcast channel. Clones share the channel.
///
/// Works without a tokio runtime (it only uses `tokio::sync`).
#[derive(Debug, Clone)]
pub struct EventBus {
    tx: broadcast::Sender<Event>,
}

impl EventBus {
    /// A bus with [`EVENT_BUS_CAPACITY`].
    pub fn new() -> Self {
        let (tx, _rx) = broadcast::channel(EVENT_BUS_CAPACITY);
        Self { tx }
    }

    /// A new receiver that sees every event emitted after this call.
    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }

    /// Sends `event` to every current subscriber. Having no subscriber is not
    /// an error: the event is dropped.
    pub fn emit(&self, event: Event) {
        let _ = self.tx.send(event);
    }

    /// Number of live subscribers.
    pub fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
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
    fn container_events_round_trip() {
        let log = Event::ContainerLog {
            job_id: Some(JobId::from_string("j1")),
            engine: "orbstack".into(),
            container: "web".into(),
            lines: vec![ContainerLogLine {
                stream: "stderr".into(),
                text: "boom".into(),
                ts: None,
            }],
        };
        let value = serde_json::to_value(&log).unwrap();
        assert_eq!(value["type"], "container_log");
        assert_eq!(
            value["lines"][0],
            json!({"stream": "stderr", "text": "boom"})
        );
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, log);

        let changed = Event::ContainerChanged {
            engine: "podman".into(),
            container: Some("abc".into()),
            image: None,
            change: "stopped".into(),
        };
        let value = serde_json::to_value(&changed).unwrap();
        assert_eq!(value["type"], "container_changed");
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(back, changed);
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
        };
        let back: Event = serde_json::from_value(serde_json::to_value(&expired).unwrap()).unwrap();
        assert_eq!(back, expired);
    }
}
