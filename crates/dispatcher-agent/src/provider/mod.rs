//! LLM providers behind one streaming [`Provider`] trait.
//!
//! A provider turns a conversation (provider-native messages, kept as JSON so
//! they replay byte-for-byte) plus tool definitions into a stream of
//! normalized [`ProviderEvent`]s. The stream always ends with
//! [`ProviderEvent::MessageStop`], which carries the assembled assistant
//! message in the provider's own format, ready to append to the history.

pub mod anthropic;
pub mod openai;
pub(crate) mod sse;

use std::fmt;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use anthropic::{AnthropicOptions, AnthropicProvider};
pub use openai::{OpenAiCompatOptions, OpenAiCompatProvider};

/// One tool offered to the model. `name` is already the provider-safe name
/// (see [`crate::tools::ToolNames`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the input; the root is an object schema.
    pub input_schema: Value,
}

/// Everything one model call needs.
#[derive(Debug, Clone)]
pub struct ProviderRequest {
    pub model: String,
    /// `low` | `medium` | `high` | `xhigh` | `max`. Providers that have no
    /// such knob ignore it.
    pub effort: Option<String>,
    /// The system prompt. Keep it stable across calls (prompt caching).
    pub system: String,
    pub tools: Vec<ToolDef>,
    /// Provider-native messages, oldest first.
    pub messages: Vec<Value>,
    /// Output token limit; `None` is the provider's default (Anthropic:
    /// [`AnthropicOptions::max_tokens`]; OpenAI-compatible: its option, else
    /// the server's).
    pub max_tokens: Option<u32>,
    /// Sampling temperature, sent only by providers that accept it
    /// (OpenAI-compatible). The Anthropic API (version `2026-10-21`) rejects
    /// sampling parameters, so it is never sent there.
    pub temperature: Option<f64>,
}

impl ProviderRequest {
    /// A request with no tools and the provider's default limits.
    pub fn new(model: impl Into<String>, system: impl Into<String>, messages: Vec<Value>) -> Self {
        Self {
            model: model.into(),
            effort: None,
            system: system.into(),
            tools: Vec::new(),
            messages,
            max_tokens: None,
            temperature: None,
        }
    }
}

/// Token usage of one model call (or a sum of them).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
    }
}

/// Why the model stopped. Serialized as the API's snake_case string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    StopSequence,
    /// A safety classifier or the model declined (Anthropic `refusal`,
    /// OpenAI `content_filter`). The partial output must not be trusted.
    Refusal,
    /// Server tools paused the turn; resend to continue.
    PauseTurn,
    Other(String),
}

impl StopReason {
    pub fn parse(s: &str) -> Self {
        match s {
            "end_turn" => Self::EndTurn,
            "tool_use" => Self::ToolUse,
            "max_tokens" => Self::MaxTokens,
            "stop_sequence" => Self::StopSequence,
            "refusal" => Self::Refusal,
            "pause_turn" => Self::PauseTurn,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::EndTurn => "end_turn",
            Self::ToolUse => "tool_use",
            Self::MaxTokens => "max_tokens",
            Self::StopSequence => "stop_sequence",
            Self::Refusal => "refusal",
            Self::PauseTurn => "pause_turn",
            Self::Other(s) => s,
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A tool call the model made, with its input parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    /// The provider's call id (`toolu_...`, `call_...`).
    pub id: String,
    /// The provider-facing tool name (`workspace_list`).
    pub name: String,
    /// The parsed input, or the raw text when it isn't a JSON object.
    pub input: Result<Value, String>,
}

/// The assembled assistant turn.
#[derive(Debug, Clone, PartialEq)]
pub struct AssistantMessage {
    /// The message to append to the history, unchanged (thinking blocks and
    /// signatures included).
    pub native: Value,
    /// The answer text (text blocks joined).
    pub text: String,
    /// Non-empty progress updates (thinking text), in order.
    pub thinking: Vec<String>,
    /// Tool calls to run, in order.
    pub tool_calls: Vec<ToolCall>,
    /// The model that actually answered (may differ after a fallback).
    pub model: Option<String>,
}

/// A normalized streaming event.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderEvent {
    TextDelta(String),
    /// Visible thinking text: a progress update, never hidden reasoning.
    ThinkingDelta(String),
    ToolUseStart {
        id: String,
        name: String,
    },
    ToolInputDelta {
        id: String,
        partial_json: String,
    },
    ToolUseComplete(ToolCall),
    /// The last event of every successful stream.
    MessageStop {
        stop_reason: StopReason,
        usage: Usage,
        message: AssistantMessage,
    },
}

/// What went wrong talking to a provider. Messages never contain keys.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ProviderError {
    #[error(
        "{provider}: authentication failed ({message}); check the API key or run `ant auth login`"
    )]
    Auth { provider: String, message: String },
    #[error("{provider}: no credentials found: {hint}")]
    NoCredentials { provider: String, hint: String },
    #[error("{provider}: rate limited{}: {message}", retry_after.map(|d| format!(" (retry after {}s)", d.as_secs())).unwrap_or_default())]
    RateLimited {
        provider: String,
        retry_after: Option<Duration>,
        message: String,
    },
    #[error("{provider}: the API is overloaded, try again shortly: {message}")]
    Overloaded { provider: String, message: String },
    #[error("{provider}: HTTP {status} ({kind}): {message}")]
    Api {
        provider: String,
        status: u16,
        kind: String,
        message: String,
    },
    #[error("{provider}: stream error ({kind}): {message}")]
    Stream {
        provider: String,
        kind: String,
        message: String,
    },
    #[error("{provider}: cannot reach the API: {message}")]
    Transport { provider: String, message: String },
    #[error("{provider}: unexpected response: {message}")]
    InvalidResponse { provider: String, message: String },
}

impl ProviderError {
    /// A stable kind string for `ActionError` details.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Auth { .. } => "authentication",
            Self::NoCredentials { .. } => "no_credentials",
            Self::RateLimited { .. } => "rate_limited",
            Self::Overloaded { .. } => "overloaded",
            Self::Api { .. } => "api_error",
            Self::Stream { .. } => "stream_error",
            Self::Transport { .. } => "transport",
            Self::InvalidResponse { .. } => "invalid_response",
        }
    }

    /// Whether retrying the same request may help.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::RateLimited { .. } | Self::Overloaded { .. } | Self::Transport { .. } => true,
            Self::Api { status, .. } => *status >= 500,
            Self::Stream { kind, .. } => {
                matches!(
                    kind.as_str(),
                    "overloaded_error" | "api_error" | "rate_limit_error"
                )
            }
            _ => false,
        }
    }
}

/// The result of one tool call, ready to send back.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub call_id: String,
    /// The provider-facing tool name (OpenAI-style APIs don't need it, but
    /// some local servers like it).
    pub name: String,
    /// JSON text.
    pub content: String,
    pub is_error: bool,
}

pub type EventStream = BoxStream<'static, Result<ProviderEvent, ProviderError>>;

/// A streaming chat model with tool use.
pub trait Provider: Send + Sync + fmt::Debug + 'static {
    /// `anthropic` or `openai_compat`.
    fn id(&self) -> &'static str;

    /// Longest tool name the API accepts.
    fn max_tool_name_len(&self) -> usize {
        64
    }

    /// Starts one model call. Errors before the first event (HTTP status,
    /// credentials) come back here, after the provider's own retries.
    fn stream(
        &self,
        request: ProviderRequest,
    ) -> BoxFuture<'static, Result<EventStream, ProviderError>>;

    /// The JSON body [`stream`](Self::stream) would send for `request`,
    /// for recording and debugging. Never contains credentials (those are
    /// headers). `null` if the provider can't say.
    fn request_body(&self, request: &ProviderRequest) -> Value {
        let _ = request;
        Value::Null
    }

    /// The native message for a user's text prompt.
    fn user_message(&self, text: &str) -> Value;

    /// The native message for an earlier assistant turn given as plain text
    /// (a prompt file's `assistant` messages).
    fn assistant_message(&self, text: &str) -> Value {
        serde_json::json!({"role": "assistant", "content": text})
    }

    /// The native message(s) carrying one turn's tool results, in order.
    fn tool_result_messages(&self, results: &[ToolResult]) -> Vec<Value>;
}
