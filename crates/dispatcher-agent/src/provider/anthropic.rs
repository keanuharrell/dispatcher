//! The Anthropic Messages API (`POST /v1/messages`), streamed, over raw HTTP.
//!
//! Request defaults: adaptive thinking with progress updates, an explicit
//! `output_config.effort`, `tool_choice: auto` (forced tool choice is a 400 on
//! Claude Opus 5.5), `eager_input_streaming` on every tool, `cache_control` on
//! the system prompt and the tool list, and server-side refusal fallbacks
//! (`fallbacks: "default"`).

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{BoxFuture, FutureExt};
use futures::stream::{self, StreamExt};
use serde_json::{Map, Value, json};

use super::sse::{SseFrame, SseParser};
use super::{
    AssistantMessage, EventStream, Provider, ProviderError, ProviderEvent, ProviderRequest,
    StopReason, ToolCall, ToolResult, Usage,
};
use crate::credentials::{Credential, CredentialResolver, CredentialSource};

const PROVIDER: &str = "anthropic";
/// `anthropic-version` header (the current API version).
pub const API_VERSION: &str = "2026-10-21";
/// Beta for `fallbacks: "default"`.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// Beta for `thinking.display: "updates"`.
pub const THINKING_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
pub const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

/// Settings of [`AnthropicProvider`].
#[derive(Debug, Clone)]
pub struct AnthropicOptions {
    /// Without the `/v1` suffix.
    pub base_url: String,
    pub max_tokens: u32,
    /// Send `fallbacks: "default"` with its beta header.
    pub fallbacks: bool,
    /// `thinking.display`: `Some("updates")` (default) returns progress
    /// updates as text; `None` leaves the API default (`omitted`).
    pub thinking_display: Option<String>,
    /// `eager_input_streaming: true` on every tool.
    pub eager_input_streaming: bool,
    /// Retries of 429/5xx/overloaded before any output, after the first try.
    pub max_retries: u32,
    /// First retry delay when the API gives no `retry-after`; doubles each
    /// retry.
    pub retry_base: Duration,
    /// Request timeout for connecting and the response head.
    pub connect_timeout: Duration,
}

impl Default for AnthropicOptions {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.into(),
            max_tokens: 64_000,
            fallbacks: true,
            thinking_display: Some("updates".into()),
            eager_input_streaming: true,
            max_retries: 2,
            retry_base: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(30),
        }
    }
}

/// Streams from the Anthropic Messages API.
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    client: reqwest::Client,
    options: Arc<AnthropicOptions>,
    credentials: Arc<CredentialResolver>,
}

impl AnthropicProvider {
    pub fn new(options: AnthropicOptions, credentials: Arc<CredentialResolver>) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(options.connect_timeout)
            .build()
            .unwrap_or_default();
        Self {
            client,
            options: Arc::new(options),
            credentials,
        }
    }

    /// The `anthropic-beta` values sent with every request.
    pub fn betas(&self) -> Vec<&'static str> {
        let mut betas = Vec::new();
        if self.options.fallbacks {
            betas.push(FALLBACK_BETA);
        }
        if self.options.thinking_display.as_deref() == Some("updates") {
            betas.push(THINKING_UPDATES_BETA);
        }
        betas
    }
}

fn build_body(options: &AnthropicOptions, request: &ProviderRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert(
        "max_tokens".into(),
        json!(request.max_tokens.unwrap_or(options.max_tokens)),
    );
    body.insert("stream".into(), json!(true));
    body.insert(
        "system".into(),
        json!([{
            "type": "text",
            "text": request.system,
            "cache_control": {"type": "ephemeral"}
        }]),
    );
    if !request.tools.is_empty() {
        let count = request.tools.len();
        let tools: Vec<Value> = request
            .tools
            .iter()
            .enumerate()
            .map(|(i, tool)| {
                let mut t = Map::new();
                t.insert("name".into(), json!(tool.name));
                t.insert("description".into(), json!(tool.description));
                t.insert("input_schema".into(), clean_schema(&tool.input_schema));
                if options.eager_input_streaming {
                    t.insert("eager_input_streaming".into(), json!(true));
                }
                if i + 1 == count {
                    t.insert("cache_control".into(), json!({"type": "ephemeral"}));
                }
                Value::Object(t)
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), json!({"type": "auto"}));
    }
    let mut thinking = json!({"type": "adaptive"});
    if let Some(display) = &options.thinking_display {
        thinking["display"] = json!(display);
    }
    body.insert("thinking".into(), thinking);
    if let Some(effort) = &request.effort {
        body.insert("output_config".into(), json!({"effort": effort}));
    }
    if options.fallbacks {
        body.insert("fallbacks".into(), json!("default"));
    }
    // Automatic caching of the conversation prefix (last cacheable block).
    body.insert("cache_control".into(), json!({"type": "ephemeral"}));
    body.insert(
        "messages".into(),
        json!(merge_user_turns(&request.messages)),
    );
    Value::Object(body)
}

/// Drops `$schema` (some tool APIs reject it) from a root schema.
pub(crate) fn clean_schema(schema: &Value) -> Value {
    let mut schema = schema.clone();
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
    }
    schema
}

/// Merges consecutive `user` messages (a new prompt after a cancelled or
/// refused turn), so roles alternate. Deterministic, so the cached prefix
/// stays stable.
fn merge_user_turns(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        let is_user = message["role"] == "user";
        if is_user
            && let Some(last) = out.last_mut()
            && last["role"] == "user"
        {
            let mut blocks = content_blocks(&last["content"]);
            blocks.extend(content_blocks(&message["content"]));
            last["content"] = Value::Array(blocks);
            continue;
        }
        out.push(message.clone());
    }
    out
}

fn content_blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        _ => Vec::new(),
    }
}

impl Provider for AnthropicProvider {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn max_tool_name_len(&self) -> usize {
        128
    }

    fn stream(
        &self,
        request: ProviderRequest,
    ) -> BoxFuture<'static, Result<EventStream, ProviderError>> {
        let this = self.clone();
        async move { this.open(request).await }.boxed()
    }

    fn request_body(&self, request: &ProviderRequest) -> Value {
        build_body(&self.options, request)
    }

    fn user_message(&self, text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    fn assistant_message(&self, text: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    }

    fn tool_result_messages(&self, results: &[ToolResult]) -> Vec<Value> {
        let blocks: Vec<Value> = results
            .iter()
            .map(|r| {
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": r.call_id,
                    "content": r.content,
                });
                if r.is_error {
                    block["is_error"] = json!(true);
                }
                block
            })
            .collect();
        vec![json!({"role": "user", "content": blocks})]
    }
}

impl AnthropicProvider {
    async fn open(&self, request: ProviderRequest) -> Result<EventStream, ProviderError> {
        let body = serde_json::to_vec(&self.request_body(&request)).map_err(|e| {
            ProviderError::InvalidResponse {
                provider: PROVIDER.into(),
                message: format!("cannot encode the request: {e}"),
            }
        })?;
        let url = format!(
            "{}/v1/messages",
            self.options.base_url.trim_end_matches('/')
        );
        let betas = self.betas().join(",");
        let mut attempt = 0u32;
        let mut auth_retried = false;
        loop {
            let (credential, source) = self.credentials.resolve().await?;
            let mut req = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .header("accept", "text/event-stream")
                .header("anthropic-version", API_VERSION);
            if !betas.is_empty() {
                req = req.header("anthropic-beta", &betas);
            }
            req = match &credential {
                Credential::ApiKey(key) => req.header("x-api-key", key.expose()),
                Credential::Bearer(token) => {
                    req.header("authorization", format!("Bearer {}", token.expose()))
                }
                Credential::None => req,
            };
            let failure = match req.body(body.clone()).send().await {
                Err(e) => ProviderError::Transport {
                    provider: PROVIDER.into(),
                    message: without_url(&e),
                },
                Ok(response) if response.status().is_success() => match prefetch(response).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) => e,
                },
                Ok(response) => {
                    let error = http_error(response).await;
                    if matches!(error, ProviderError::Auth { .. }) {
                        self.credentials.invalidate();
                        // An `ant` token may have expired: fetch a fresh one once.
                        if source == CredentialSource::AntCli && !auth_retried {
                            auth_retried = true;
                            continue;
                        }
                    }
                    error
                }
            };
            if failure.is_retryable() && attempt < self.options.max_retries {
                let delay = match &failure {
                    ProviderError::RateLimited {
                        retry_after: Some(d),
                        ..
                    } => (*d).min(Duration::from_secs(60)),
                    _ => self.options.retry_base * 2u32.saturating_pow(attempt),
                };
                tracing::debug!(attempt, ?delay, error = %failure, "retrying the Anthropic request");
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(failure);
        }
    }
}

/// Error text without the URL (it never holds keys, but keeps messages short).
fn without_url(e: &reqwest::Error) -> String {
    let e = e.to_string();
    e.split(" for url (").next().unwrap_or(&e).to_owned()
}

async fn http_error(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64);
    let text = response.text().await.unwrap_or_default();
    let parsed: Option<Value> = serde_json::from_str(&text).ok();
    let kind = parsed
        .as_ref()
        .and_then(|v| v["error"]["type"].as_str())
        .unwrap_or("unknown")
        .to_owned();
    let message = parsed
        .as_ref()
        .and_then(|v| v["error"]["message"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| truncate(&text, 300));
    let provider = PROVIDER.to_owned();
    match status {
        401 => ProviderError::Auth { provider, message },
        429 => ProviderError::RateLimited {
            provider,
            retry_after,
            message,
        },
        529 => ProviderError::Overloaded { provider, message },
        _ if kind == "overloaded_error" => ProviderError::Overloaded { provider, message },
        _ => ProviderError::Api {
            provider,
            status,
            kind,
            message,
        },
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

struct StreamState {
    response: Option<reqwest::Response>,
    parser: SseParser,
    assembler: Assembler,
    queue: VecDeque<Result<ProviderEvent, ProviderError>>,
    done: bool,
}

impl StreamState {
    /// Reads until something is queued or the body ends.
    async fn fill(&mut self) {
        while self.queue.is_empty() && !self.done {
            let chunk = match &mut self.response {
                Some(response) => response.chunk().await,
                None => Ok(None),
            };
            match chunk {
                Ok(Some(bytes)) => {
                    let frames = self.parser.feed(&bytes);
                    self.handle(frames);
                }
                Ok(None) => {
                    self.response = None;
                    let rest: Vec<SseFrame> = self.parser.finish().into_iter().collect();
                    self.handle(rest);
                    if !self.done {
                        self.done = true;
                        self.queue.push_back(Err(ProviderError::Stream {
                            provider: PROVIDER.into(),
                            kind: "incomplete".into(),
                            message: "the stream ended before message_stop".into(),
                        }));
                    }
                }
                Err(e) => {
                    self.done = true;
                    self.response = None;
                    self.queue.push_back(Err(ProviderError::Transport {
                        provider: PROVIDER.into(),
                        message: without_url(&e),
                    }));
                }
            }
        }
    }

    fn handle(&mut self, frames: Vec<SseFrame>) {
        for frame in frames {
            if self.done {
                return;
            }
            match self.assembler.on_frame(&frame) {
                Ok(events) => {
                    for event in events {
                        if matches!(event, ProviderEvent::MessageStop { .. }) {
                            self.done = true;
                            self.response = None;
                        }
                        self.queue.push_back(Ok(event));
                    }
                }
                Err(e) => {
                    self.done = true;
                    self.response = None;
                    self.queue.push_back(Err(e));
                }
            }
        }
    }
}

/// Reads up to the first event. An error before it (a mid-stream `error`
/// event such as `overloaded_error`) fails the call, so it can be retried
/// with nothing shown to the user yet.
async fn prefetch(response: reqwest::Response) -> Result<EventStream, ProviderError> {
    let mut state = StreamState {
        response: Some(response),
        parser: SseParser::new(),
        assembler: Assembler::default(),
        queue: VecDeque::new(),
        done: false,
    };
    state.fill().await;
    if let Some(Err(_)) = state.queue.front()
        && let Some(Err(e)) = state.queue.pop_front()
    {
        return Err(e);
    }
    let stream = stream::unfold(state, |mut state| async move {
        state.fill().await;
        state.queue.pop_front().map(|item| (item, state))
    });
    Ok(stream.boxed())
}

/// Builds the assistant message from SSE frames.
#[derive(Debug, Default)]
struct Assembler {
    blocks: Vec<Option<Value>>,
    partial_json: Vec<Option<String>>,
    stop_reason: Option<String>,
    usage: Usage,
    model: Option<String>,
    /// `(tool_use id, raw input)` of inputs that weren't a JSON object.
    bad_inputs: Vec<(String, String)>,
}

impl Assembler {
    fn on_frame(&mut self, frame: &SseFrame) -> Result<Vec<ProviderEvent>, ProviderError> {
        if frame.data.is_empty() {
            return Ok(Vec::new());
        }
        let data: Value =
            serde_json::from_str(&frame.data).map_err(|e| ProviderError::InvalidResponse {
                provider: PROVIDER.into(),
                message: format!("bad SSE JSON in {:?}: {e}", frame.event),
            })?;
        let kind = data["type"].as_str().unwrap_or(frame.event.as_str());
        let mut events = Vec::new();
        match kind {
            "message_start" => {
                let message = &data["message"];
                self.model = message["model"].as_str().map(str::to_owned);
                self.merge_usage(&message["usage"]);
            }
            "content_block_start" => {
                let index = index_of(&data)?;
                let mut block = data["content_block"].clone();
                if block["type"] == "tool_use" {
                    let id = block["id"].as_str().unwrap_or_default().to_owned();
                    let name = block["name"].as_str().unwrap_or_default().to_owned();
                    block["input"] = json!({});
                    self.slot(index).1.replace(String::new());
                    events.push(ProviderEvent::ToolUseStart { id, name });
                }
                if block["type"] == "thinking"
                    && let Some(text) = block["thinking"].as_str()
                    && !text.is_empty()
                {
                    events.push(ProviderEvent::ThinkingDelta(text.to_owned()));
                }
                *self.slot(index).0 = Some(block);
            }
            "content_block_delta" => {
                let index = index_of(&data)?;
                let delta = &data["delta"];
                let (block, partial) = self.slot(index);
                let Some(block) = block.as_mut() else {
                    return Err(invalid("content_block_delta before content_block_start"));
                };
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let text = delta["text"].as_str().unwrap_or_default();
                        append_str(block, "text", text);
                        events.push(ProviderEvent::TextDelta(text.to_owned()));
                    }
                    "thinking_delta" => {
                        let text = delta["thinking"].as_str().unwrap_or_default();
                        append_str(block, "thinking", text);
                        if !text.is_empty() {
                            events.push(ProviderEvent::ThinkingDelta(text.to_owned()));
                        }
                    }
                    "signature_delta" => {
                        let sig = delta["signature"].as_str().unwrap_or_default();
                        append_str(block, "signature", sig);
                    }
                    "input_json_delta" => {
                        let piece = delta["partial_json"].as_str().unwrap_or_default();
                        partial.get_or_insert_with(String::new).push_str(piece);
                        events.push(ProviderEvent::ToolInputDelta {
                            id: block["id"].as_str().unwrap_or_default().to_owned(),
                            partial_json: piece.to_owned(),
                        });
                    }
                    "citations_delta" => {
                        if !block["citations"].is_array() {
                            block["citations"] = json!([]);
                        }
                        if let Some(list) = block["citations"].as_array_mut() {
                            list.push(delta["citation"].clone());
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = index_of(&data)?;
                let mut bad = None;
                let (block, partial) = self.slot(index);
                if let Some(block) = block.as_mut()
                    && block["type"] == "tool_use"
                {
                    let raw = partial.take().unwrap_or_default();
                    let input = parse_tool_input(&raw);
                    let id = block["id"].as_str().unwrap_or_default().to_owned();
                    match &input {
                        Ok(value) => block["input"] = value.clone(),
                        Err(raw) => bad = Some((id.clone(), raw.clone())),
                    }
                    events.push(ProviderEvent::ToolUseComplete(ToolCall {
                        id,
                        name: block["name"].as_str().unwrap_or_default().to_owned(),
                        input,
                    }));
                }
                self.bad_inputs.extend(bad);
            }
            "message_delta" => {
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                self.merge_usage(&data["usage"]);
            }
            "message_stop" => events.push(self.finish()),
            "error" => {
                let error = &data["error"];
                return Err(ProviderError::Stream {
                    provider: PROVIDER.into(),
                    kind: error["type"].as_str().unwrap_or("unknown").to_owned(),
                    message: error["message"]
                        .as_str()
                        .unwrap_or("stream error")
                        .to_owned(),
                });
            }
            _ => {} // ping and future event types
        }
        Ok(events)
    }

    fn slot(&mut self, index: usize) -> (&mut Option<Value>, &mut Option<String>) {
        if self.blocks.len() <= index {
            self.blocks.resize(index + 1, None);
            self.partial_json.resize(index + 1, None);
        }
        (&mut self.blocks[index], &mut self.partial_json[index])
    }

    fn merge_usage(&mut self, usage: &Value) {
        let set = |field: &mut u64, key: &str| {
            if let Some(v) = usage[key].as_u64() {
                *field = v;
            }
        };
        set(&mut self.usage.input_tokens, "input_tokens");
        set(&mut self.usage.output_tokens, "output_tokens");
        set(
            &mut self.usage.cache_creation_input_tokens,
            "cache_creation_input_tokens",
        );
        set(
            &mut self.usage.cache_read_input_tokens,
            "cache_read_input_tokens",
        );
    }

    fn finish(&mut self) -> ProviderEvent {
        let blocks: Vec<Value> = std::mem::take(&mut self.blocks)
            .into_iter()
            .flatten()
            .collect();
        // After a mid-output fallback, only text and fallback blocks before
        // the last fallback block are echoed back, and only tool calls after
        // it are real.
        let last_fallback = blocks.iter().rposition(|b| b["type"] == "fallback");
        let replay: Vec<Value> = blocks
            .iter()
            .enumerate()
            .filter(|(i, b)| match last_fallback {
                Some(boundary) if *i < boundary => b["type"] == "text" || b["type"] == "fallback",
                _ => true,
            })
            .map(|(_, b)| b.clone())
            .collect();
        let start = last_fallback.map_or(0, |b| b + 1);
        let tool_calls = blocks[start..]
            .iter()
            .filter(|b| b["type"] == "tool_use")
            .map(|b| ToolCall {
                id: b["id"].as_str().unwrap_or_default().to_owned(),
                name: b["name"].as_str().unwrap_or_default().to_owned(),
                input: Ok(b["input"].clone()),
            })
            .collect::<Vec<_>>();
        // Inputs that failed to parse were left as `{}`; report them as raw.
        let tool_calls = tool_calls
            .into_iter()
            .map(|mut call| {
                if let Some(raw) = self.bad_inputs_for(&call.id) {
                    call.input = Err(raw);
                }
                call
            })
            .collect();
        let text: String = blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect();
        let thinking = blocks
            .iter()
            .filter(|b| b["type"] == "thinking")
            .filter_map(|b| b["thinking"].as_str())
            .filter(|t| !t.trim().is_empty())
            .map(str::to_owned)
            .collect();
        let stop_reason = StopReason::parse(self.stop_reason.as_deref().unwrap_or("end_turn"));
        ProviderEvent::MessageStop {
            stop_reason,
            usage: self.usage,
            message: AssistantMessage {
                native: json!({"role": "assistant", "content": replay}),
                text,
                thinking,
                tool_calls,
                model: self.model.clone(),
            },
        }
    }

    fn bad_inputs_for(&self, id: &str) -> Option<String> {
        self.bad_inputs
            .iter()
            .find(|(bad, _)| bad == id)
            .map(|(_, raw)| raw.clone())
    }
}

fn parse_tool_input(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        _ => Err(raw.to_owned()),
    }
}

fn append_str(block: &mut Value, key: &str, piece: &str) {
    match &mut block[key] {
        Value::String(s) => s.push_str(piece),
        other => *other = Value::String(piece.to_owned()),
    }
}

fn index_of(data: &Value) -> Result<usize, ProviderError> {
    data["index"]
        .as_u64()
        .and_then(|i| usize::try_from(i).ok())
        .filter(|i| *i < 4096)
        .ok_or_else(|| invalid("content block event without a valid index"))
}

fn invalid(message: &str) -> ProviderError {
    ProviderError::InvalidResponse {
        provider: PROVIDER.into(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(frames: &[Value]) -> Vec<ProviderEvent> {
        let mut a = Assembler::default();
        let mut out = Vec::new();
        for f in frames {
            let frame = SseFrame {
                event: f["type"].as_str().unwrap_or_default().to_owned(),
                data: f.to_string(),
            };
            out.extend(a.on_frame(&frame).unwrap());
        }
        out
    }

    fn stop(events: &[ProviderEvent]) -> (&StopReason, &AssistantMessage) {
        match events.last() {
            Some(ProviderEvent::MessageStop {
                stop_reason,
                message,
                ..
            }) => (stop_reason, message),
            other => panic!("no MessageStop: {other:?}"),
        }
    }

    #[test]
    fn fallback_boundary_drops_declined_blocks_from_replay() {
        let events = feed(&[
            json!({"type": "message_start", "message": {"model": "claude-opus-5-5", "usage": {"input_tokens": 5}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": "s1"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "text", "text": "Part"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "t_old", "name": "x", "input": {}}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "content_block_start", "index": 3, "content_block": {"type": "fallback", "from": {"model": "a"}, "to": {"model": "b"}}}),
            json!({"type": "content_block_stop", "index": 3}),
            json!({"type": "content_block_start", "index": 4, "content_block": {"type": "tool_use", "id": "t_new", "name": "y", "input": {}}}),
            json!({"type": "content_block_delta", "index": 4, "delta": {"type": "input_json_delta", "partial_json": "{\"a\":1}"}}),
            json!({"type": "content_block_stop", "index": 4}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 9}}),
            json!({"type": "message_stop"}),
        ]);
        let (reason, message) = stop(&events);
        assert_eq!(*reason, StopReason::ToolUse);
        let types: Vec<&str> = message.native["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["text", "fallback", "tool_use"]);
        assert_eq!(message.tool_calls.len(), 1);
        assert_eq!(message.tool_calls[0].id, "t_new");
        assert_eq!(message.tool_calls[0].input, Ok(json!({"a": 1})));
    }

    #[test]
    fn invalid_tool_json_is_reported_raw() {
        let events = feed(&[
            json!({"type": "message_start", "message": {"usage": {}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t1", "name": "x", "input": {}}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": "{\"a\": \"unterminated"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {}}),
            json!({"type": "message_stop"}),
        ]);
        let (_, message) = stop(&events);
        assert_eq!(
            message.tool_calls[0].input,
            Err("{\"a\": \"unterminated".to_owned())
        );
        // The replayed block still has an object input.
        assert_eq!(message.native["content"][0]["input"], json!({}));
    }

    #[test]
    fn request_limits_and_sampling() {
        use crate::credentials::{Credential, CredentialKind, CredentialResolver};
        let provider = AnthropicProvider::new(
            AnthropicOptions::default(),
            Arc::new(CredentialResolver::fixed(
                CredentialKind::Anthropic,
                Credential::None,
            )),
        );
        let mut request =
            ProviderRequest::new("claude-haiku-5-5", "sys", vec![provider.user_message("hi")]);
        // The agent's defaults: 64000 tokens.
        assert_eq!(provider.request_body(&request)["max_tokens"], 64000);
        request.max_tokens = Some(256);
        request.temperature = Some(0.3);
        let body = provider.request_body(&request);
        assert_eq!(body["max_tokens"], 256);
        // API version 2026-10-21 rejects sampling parameters.
        assert!(body.get("temperature").is_none());
        assert_eq!(
            provider.assistant_message("earlier")["content"][0]["text"],
            "earlier"
        );
    }

    #[test]
    fn merges_consecutive_user_turns() {
        let merged = merge_user_turns(&[
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "x"}]}),
            json!({"role": "user", "content": [{"type": "text", "text": "next"}]}),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0]["content"].as_array().unwrap().len(), 2);
    }
}
