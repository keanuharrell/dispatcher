//! Wire types: the JSON-RPC 2.0 envelope, method names, error codes and the
//! typed params and results of every method.
//!
//! These types are platform independent; only the socket transport is
//! `cfg(unix)`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use windlass_core::action::{ActionError, Caller, JobId};
use windlass_core::secrets::CallerSecretEnv;

/// The `jsonrpc` member of every message.
pub const JSONRPC_VERSION: &str = "2.0";

/// The protocol version a client sends in `initialize`. It is a major
/// version: the server rejects any other value with
/// [`error_codes::VERSION_MISMATCH`]. Additive changes (new methods, new
/// optional fields, new event types) don't bump it.
pub const PROTOCOL_VERSION: u32 = 1;

/// Default cap on one message (one line), in bytes, on both sides.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

/// Request method names.
pub mod methods {
    /// Must be the first request on a connection. Fixes the connection's
    /// [`Caller`](windlass_core::action::Caller).
    pub const INITIALIZE: &str = "initialize";
    pub const ACTIONS_LIST: &str = "actions.list";
    pub const ACTIONS_INVOKE: &str = "actions.invoke";
    pub const JOBS_LIST: &str = "jobs.list";
    pub const JOBS_GET: &str = "jobs.get";
    pub const JOBS_CANCEL: &str = "jobs.cancel";
    pub const EVENTS_SUBSCRIBE: &str = "events.subscribe";
    pub const EVENTS_UNSUBSCRIBE: &str = "events.unsubscribe";
    pub const DAEMON_STATUS: &str = "daemon.status";
    pub const DAEMON_SHUTDOWN: &str = "daemon.shutdown";
    /// Exits only if nothing else uses the daemon, decided atomically by
    /// the server. Daemons from before 0.1.1 answer `-32601`.
    pub const DAEMON_SHUTDOWN_IF_IDLE: &str = "daemon.shutdown_if_idle";
    /// Client-to-server notification `{ id }`: cancel an in-flight request
    /// (only `actions.invoke` reacts). Its response is still sent, normally
    /// a `cancelled` action error.
    pub const CANCEL_REQUEST: &str = "$/cancelRequest";
}

/// Server-to-client notification method names.
pub mod notifications {
    /// `params` is a serialized event (the backend's [`Backend::Event`](crate::Backend::Event)).
    pub const EVENT: &str = "event";
    /// `params` is [`Lagged`](super::Lagged): the subscriber fell behind and
    /// `missed` events were dropped. Resynchronize from the source of truth.
    pub const EVENTS_LAGGED: &str = "events.lagged";
}

/// JSON-RPC error codes. The `-327xx`/`-326xx` ones are the standard codes;
/// the `-320xx` ones are the protocol's own.
pub mod error_codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    /// The action failed; `data` is the [`ActionError`](windlass_core::action::ActionError).
    pub const ACTION_ERROR: i64 = -32000;
    /// A request other than `initialize` arrived before `initialize`.
    pub const NOT_INITIALIZED: i64 = -32001;
    /// `initialize` was sent twice on one connection.
    pub const ALREADY_INITIALIZED: i64 = -32002;
    /// The client's `protocol_version` isn't supported; `data` is
    /// `{ "supported": [..] }`.
    pub const VERSION_MISMATCH: i64 = -32003;
    /// A message exceeded the size cap; `data` is `{ "max_bytes": n }`.
    pub const MESSAGE_TOO_LARGE: i64 = -32004;
}

/// `details.daemon` of an [`ActionError`] for a request that never reached a
/// daemon (`ClientError::into_action_error`).
pub const DAEMON_UNREACHABLE: &str = "unreachable";
/// `details.daemon` of the error a draining daemon answers new work with
/// (`ServerStats::set_draining`).
pub const DAEMON_RESTARTING: &str = "restarting";
/// `details.daemon` when the connection broke after a request was sent:
/// the daemon may or may not have run it.
pub const DAEMON_LOST: &str = "lost";
/// `details.daemon` of any other failure of the connection or the protocol.
pub const DAEMON_FAILED: &str = "failed";

/// Whether `error` is about the daemon connection rather than the action
/// (`transport`, with `details.daemon`): a client holding the connection
/// should open a new one. Every error from
/// [`ClientError::into_action_error`](crate::ClientError::into_action_error)
/// but an action's is one.
pub fn is_connection_error(error: &ActionError) -> bool {
    error.code == windlass_core::action::ErrorCode::Transport
        && error
            .details
            .as_ref()
            .and_then(|d| d.get("daemon"))
            .is_some_and(Value::is_string)
}

/// Whether `error` says the call never ran because the daemon was gone or
/// restarting, so a client that [reconnects](crate::ClientInfo::reconnects)
/// may retry it on a new connection.
pub fn is_retryable(error: &ActionError) -> bool {
    error.code == windlass_core::action::ErrorCode::Transport
        && error
            .details
            .as_ref()
            .and_then(|d| d.get("daemon"))
            .and_then(Value::as_str)
            .is_some_and(|d| d == DAEMON_UNREACHABLE || d == DAEMON_RESTARTING)
}

/// The `error` member of a JSON-RPC response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("JSON-RPC error {code}: {message}")]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    #[must_use]
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    /// An action failure: code [`error_codes::ACTION_ERROR`], the
    /// `ActionError` as `data`.
    pub fn action(error: &ActionError) -> Self {
        Self {
            code: error_codes::ACTION_ERROR,
            message: error.to_string(),
            data: serde_json::to_value(error).ok(),
        }
    }

    /// The `ActionError` carried by an [`error_codes::ACTION_ERROR`].
    pub fn action_error(&self) -> Option<ActionError> {
        if self.code != error_codes::ACTION_ERROR {
            return None;
        }
        serde_json::from_value(self.data.clone()?).ok()
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(error_codes::INVALID_PARAMS, message)
    }

    pub fn too_large(max_bytes: usize) -> Self {
        Self::new(
            error_codes::MESSAGE_TOO_LARGE,
            format!("message exceeds the {max_bytes}-byte limit"),
        )
        .with_data(json!({ "max_bytes": max_bytes }))
    }
}

/// A request message.
pub fn request(id: &Value, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "id": id, "method": method, "params": params })
}

/// A notification message (no id, no response).
pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": JSONRPC_VERSION, "method": method, "params": params })
}

/// A response message.
pub fn response(id: &Value, result: Result<Value, RpcError>) -> Value {
    let mut msg = Map::new();
    msg.insert("jsonrpc".into(), JSONRPC_VERSION.into());
    msg.insert("id".into(), id.clone());
    match result {
        Ok(value) => msg.insert("result".into(), value),
        Err(error) => msg.insert(
            "error".into(),
            serde_json::to_value(error).unwrap_or(Value::Null),
        ),
    };
    Value::Object(msg)
}

/// What kind of program is connecting. Together with
/// [`ClientInfo::name`] it decides the connection's [`Caller`], and so what
/// the approval policy lets it do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// A desktop app window.
    Ui,
    /// The product's CLI.
    Cli,
    /// An MCP client, through the stdio shim.
    Mcp,
    /// An agent session.
    Agent,
    /// The product's CLI run by a coding agent's shell tool (detected by
    /// the CLI, ARCHITECTURE.md §8b): [`ClientInfo::name`] is the harness
    /// (`claude-code`, `codex`, ...), and the connection runs as
    /// [`Caller::AgentCli`], through the approval rules like an MCP client.
    /// Daemons from before it refuse the handshake (an unknown kind), so an
    /// agent's CLI call never silently runs as the user's.
    AgentCli,
    /// Anything else. Treated as an external, untrusted client.
    Other,
}

/// Who is connecting, sent in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Identifies the client, e.g. `<app>-cli` or `window-2`. Ends up in
    /// the [`Caller`], hence in events and the audit log.
    pub name: String,
    pub kind: ClientKind,
    #[serde(default)]
    pub version: String,
    /// The client reconnects by itself (and resubscribes to events) when
    /// its connection drops, and retries a call that never reached the
    /// daemon. Such a connection keeps the daemon from being replaced only
    /// while it has a request in flight (ARCHITECTURE.md §2b, "Upgrades").
    /// MCP stdio proxies set it. Daemons from before it ignore it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconnects: bool,
    /// The directory this client works in (a workspace root, say), set
    /// once for the connection: every invocation on it carries it
    /// ([`Invocation::client_root`](windlass_core::action::Invocation::client_root)),
    /// so a product can scope calls without an input field. Daemons from
    /// before it ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<std::path::PathBuf>,
}

impl ClientInfo {
    pub fn new(name: impl Into<String>, kind: ClientKind, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind,
            version: version.into(),
            reconnects: false,
            root: None,
        }
    }

    /// Sets the connection's client root; see [`root`](Self::root).
    #[must_use]
    pub fn with_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.root = root;
        self
    }

    /// Declares that this client reconnects by itself; see
    /// [`reconnects`](Self::reconnects).
    #[must_use]
    pub fn with_reconnects(mut self, reconnects: bool) -> Self {
        self.reconnects = reconnects;
        self
    }

    /// The caller every invocation on this connection runs as.
    ///
    /// `other` has no `Caller` variant of its own yet; it maps to
    /// `Mcp { client: "other:<name>" }`, the least trusted caller, so an
    /// unknown tool never gets the UI's or CLI's permissions.
    pub fn caller(&self) -> Caller {
        let name = self.name.clone();
        match self.kind {
            ClientKind::Ui => Caller::Ui { client: name },
            ClientKind::Cli => Caller::Cli { client: name },
            ClientKind::Mcp => Caller::Mcp { client: name },
            ClientKind::Agent => Caller::Agent { session: name },
            ClientKind::AgentCli => Caller::AgentCli { harness: name },
            ClientKind::Other => Caller::Mcp {
                client: format!("other:{name}"),
            },
        }
    }
}

/// `initialize` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeParams {
    pub protocol_version: u32,
    pub client: ClientInfo,
}

/// The daemon's identity, in `initialize`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub pid: u32,
    /// Which build the daemon is ([`crate::build_info`]). Absent from
    /// daemons that predate it, which clients treat as outdated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_id: Option<String>,
    /// The executable the daemon runs from, as it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<std::path::PathBuf>,
}

impl ServerInfo {
    /// `<version>+<build id>`, for messages.
    pub fn label(&self) -> String {
        match &self.build_id {
            Some(id) => format!("{}+{id}", self.version),
            None => format!("{} (unknown build)", self.version),
        }
    }
}

/// What the server supports, in `initialize`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// `events.subscribe` / `events.unsubscribe` and `event` notifications.
    pub events: bool,
    /// `actions.invoke` with `detach: true`, and `jobs.*`.
    pub detach: bool,
    /// `$/cancelRequest`.
    pub cancel_request: bool,
    /// The largest message the server accepts or sends.
    pub max_message_bytes: u64,
}

/// `initialize` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializeResult {
    pub protocol_version: u32,
    pub server: ServerInfo,
    pub capabilities: Capabilities,
    /// The caller this connection's invocations run as.
    pub caller: Caller,
}

/// `actions.invoke` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InvokeParams {
    pub action: String,
    /// Defaults to `{}`.
    #[serde(default = "empty_object")]
    pub input: Value,
    /// Run as a background job and return `{ job_id }` at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub detach: bool,
    /// The client's `<PREFIX>_SECRET_*` variables (the CLI sends them):
    /// for this call they replace the daemon's own environment, so secrets
    /// resolve as they would in-process. Optional, so older clients and
    /// daemons interoperate. Never logged or audited; `Debug` shows names
    /// only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<CallerSecretEnv>,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

/// `actions.invoke` result with `detach: true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachedResult {
    pub job_id: JobId,
}

/// `jobs.get` and `jobs.cancel` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobParams {
    pub job_id: JobId,
}

/// `jobs.cancel` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelJobResult {
    /// `false` if the job is unknown or already finished.
    pub cancelled: bool,
}

/// `events.subscribe` params.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeParams {
    /// Event `type`s to receive (`"request_changed"`, `"job_finished"`, ...).
    /// Omitted or `null`: every event. Subscribing again replaces the filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub types: Option<Vec<String>>,
}

/// `events.lagged` params: a subscriber fell behind the event bus and
/// `missed` events were dropped for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, thiserror::Error)]
#[error("event subscriber lagged; {missed} events were dropped")]
pub struct Lagged {
    pub missed: u64,
}

/// `$/cancelRequest` params.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelRequestParams {
    pub id: Value,
}

/// `daemon.status` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub server: ServerInfo,
    pub uptime_ms: u64,
    /// Open connections.
    pub clients: usize,
    /// `null` when the backend doesn't track workspaces.
    pub open_workspaces: Option<usize>,
    /// Jobs in the `running` state.
    pub jobs_running: usize,
}

/// `daemon.shutdown_if_idle` result.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleShutdown {
    /// The daemon is exiting (after this reply).
    pub shutdown: bool,
    /// Why it stays, when it does: `"1 running job"`, `"1 pending
    /// approval"`, `"2 other clients"`, ... Empty when `shutdown`.
    #[serde(default)]
    pub busy: Vec<String>,
}

/// The result of methods that return nothing: `{}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_derivation() {
        let caller = |kind| ClientInfo::new("c", kind, "1").caller();
        assert_eq!(caller(ClientKind::Ui), Caller::Ui { client: "c".into() });
        assert_eq!(caller(ClientKind::Cli), Caller::Cli { client: "c".into() });
        assert_eq!(caller(ClientKind::Mcp), Caller::Mcp { client: "c".into() });
        assert_eq!(
            caller(ClientKind::Agent),
            Caller::Agent {
                session: "c".into()
            }
        );
        assert_eq!(
            caller(ClientKind::Other),
            Caller::Mcp {
                client: "other:c".into()
            }
        );
        assert_eq!(
            caller(ClientKind::AgentCli),
            Caller::AgentCli {
                harness: "c".into()
            }
        );
        assert_eq!(
            serde_json::to_value(ClientKind::AgentCli).unwrap(),
            json!("agent_cli")
        );
    }

    #[test]
    fn invoke_params_defaults() {
        let p: InvokeParams = serde_json::from_value(json!({"action": "a.b"})).unwrap();
        assert_eq!(p.input, json!({}));
        assert!(!p.detach);
        assert_eq!(
            serde_json::to_value(&p).unwrap(),
            json!({"action": "a.b", "input": {}})
        );
    }

    #[test]
    fn action_error_round_trip() {
        let err = ActionError::failed("boom").with_details(json!({"x": 1}));
        let rpc = RpcError::action(&err);
        assert_eq!(rpc.code, error_codes::ACTION_ERROR);
        assert_eq!(rpc.action_error(), Some(err));
        assert_eq!(RpcError::invalid_params("x").action_error(), None);
    }

    #[test]
    fn response_shapes() {
        let ok = response(&json!(1), Ok(json!({"a": 1})));
        assert_eq!(ok, json!({"jsonrpc": "2.0", "id": 1, "result": {"a": 1}}));
        let err = response(&json!("x"), Err(RpcError::new(-1, "m")));
        assert_eq!(
            err,
            json!({"jsonrpc": "2.0", "id": "x", "error": {"code": -1, "message": "m"}})
        );
    }
}
