//! OpenAI-compatible chat completions (`POST {base}/chat/completions`),
//! streamed: OpenAI, Ollama (`http://localhost:11434/v1`), LM Studio.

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
use crate::credentials::{Credential, CredentialResolver};

const PROVIDER: &str = "openai_compat";
pub const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";

/// Settings of [`OpenAiCompatProvider`].
#[derive(Debug, Clone)]
pub struct OpenAiCompatOptions {
    /// Including `/v1`, e.g. `http://localhost:11434/v1`.
    pub base_url: String,
    /// Sent as `max_completion_tokens` when set.
    pub max_tokens: Option<u32>,
    pub max_retries: u32,
    pub retry_base: Duration,
    pub connect_timeout: Duration,
}

impl Default for OpenAiCompatOptions {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.into(),
            max_tokens: None,
            max_retries: 2,
            retry_base: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(30),
        }
    }
}

/// Streams from an OpenAI-compatible server.
#[derive(Debug, Clone)]
pub struct OpenAiCompatProvider {
    client: reqwest::Client,
    options: Arc<OpenAiCompatOptions>,
    credentials: Arc<CredentialResolver>,
}

impl OpenAiCompatProvider {
    pub fn new(options: OpenAiCompatOptions, credentials: Arc<CredentialResolver>) -> Self {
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

    fn body(&self, request: &ProviderRequest) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("stream".into(), json!(true));
        body.insert("stream_options".into(), json!({"include_usage": true}));
        let mut messages = vec![json!({"role": "system", "content": request.system})];
        messages.extend(request.messages.iter().cloned());
        body.insert("messages".into(), Value::Array(messages));
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": super::anthropic::clean_schema(&t.input_schema),
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
            body.insert("tool_choice".into(), json!("auto"));
        }
        if let Some(effort) = &request.effort {
            body.insert("reasoning_effort".into(), json!(effort));
        }
        if let Some(max) = request.max_tokens.or(self.options.max_tokens) {
            body.insert("max_completion_tokens".into(), json!(max));
        }
        if let Some(temperature) = request.temperature {
            body.insert("temperature".into(), json!(temperature));
        }
        Value::Object(body)
    }

    async fn open(&self, request: ProviderRequest) -> Result<EventStream, ProviderError> {
        let body = serde_json::to_vec(&self.body(&request)).map_err(|e| {
            ProviderError::InvalidResponse {
                provider: PROVIDER.into(),
                message: format!("cannot encode the request: {e}"),
            }
        })?;
        let url = format!(
            "{}/chat/completions",
            self.options.base_url.trim_end_matches('/')
        );
        let mut attempt = 0u32;
        loop {
            let (credential, _) = self.credentials.resolve().await?;
            let mut req = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .header("accept", "text/event-stream");
            req = match &credential {
                Credential::ApiKey(key) | Credential::Bearer(key) => {
                    req.header("authorization", format!("Bearer {}", key.expose()))
                }
                Credential::None => req,
            };
            let failure = match req.body(body.clone()).send().await {
                Err(e) => ProviderError::Transport {
                    provider: PROVIDER.into(),
                    message: e.to_string(),
                },
                Ok(response) if response.status().is_success() => match prefetch(response).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) => e,
                },
                Ok(response) => {
                    let error = http_error(response).await;
                    if matches!(error, ProviderError::Auth { .. }) {
                        self.credentials.invalidate();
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
                attempt += 1;
                tokio::time::sleep(delay).await;
                continue;
            }
            return Err(failure);
        }
    }
}

impl Provider for OpenAiCompatProvider {
    fn id(&self) -> &'static str {
        PROVIDER
    }

    fn stream(
        &self,
        request: ProviderRequest,
    ) -> BoxFuture<'static, Result<EventStream, ProviderError>> {
        let this = self.clone();
        async move { this.open(request).await }.boxed()
    }

    fn request_body(&self, request: &ProviderRequest) -> Value {
        self.body(request)
    }

    fn user_message(&self, text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn tool_result_messages(&self, results: &[ToolResult]) -> Vec<Value> {
        results
            .iter()
            .map(|r| {
                json!({
                    "role": "tool",
                    "tool_call_id": r.call_id,
                    "name": r.name,
                    "content": r.content,
                })
            })
            .collect()
    }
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
    let message = parsed
        .as_ref()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
        })
        .map(str::to_owned)
        .unwrap_or_else(|| text.chars().take(300).collect());
    let kind = parsed
        .as_ref()
        .and_then(|v| {
            v["error"]["type"]
                .as_str()
                .or_else(|| v["error"]["code"].as_str())
        })
        .unwrap_or("unknown")
        .to_owned();
    let provider = PROVIDER.to_owned();
    match status {
        401 => ProviderError::Auth { provider, message },
        429 => ProviderError::RateLimited {
            provider,
            retry_after,
            message,
        },
        503 | 529 => ProviderError::Overloaded { provider, message },
        _ => ProviderError::Api {
            provider,
            status,
            kind,
            message,
        },
    }
}

struct StreamState {
    response: Option<reqwest::Response>,
    parser: SseParser,
    assembler: Assembler,
    queue: VecDeque<Result<ProviderEvent, ProviderError>>,
    done: bool,
}

impl StreamState {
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
                        // Some servers end without `[DONE]`; finish if a
                        // finish_reason was seen.
                        self.done = true;
                        if self.assembler.finish_reason.is_some() {
                            self.queue.push_back(Ok(self.assembler.finish()));
                        } else {
                            self.queue.push_back(Err(ProviderError::Stream {
                                provider: PROVIDER.into(),
                                kind: "incomplete".into(),
                                message: "the stream ended without a finish_reason".into(),
                            }));
                        }
                    }
                }
                Err(e) => {
                    self.done = true;
                    self.response = None;
                    self.queue.push_back(Err(ProviderError::Transport {
                        provider: PROVIDER.into(),
                        message: e.to_string(),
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
            if frame.data.trim() == "[DONE]" {
                self.done = true;
                self.response = None;
                self.queue.push_back(Ok(self.assembler.finish()));
                return;
            }
            match self.assembler.on_chunk(&frame.data) {
                Ok(events) => self.queue.extend(events.into_iter().map(Ok)),
                Err(e) => {
                    self.done = true;
                    self.response = None;
                    self.queue.push_back(Err(e));
                }
            }
        }
    }
}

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

#[derive(Debug, Default, Clone)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
    started: bool,
}

#[derive(Debug, Default)]
struct Assembler {
    text: String,
    calls: Vec<PendingCall>,
    finish_reason: Option<String>,
    usage: Usage,
    model: Option<String>,
}

impl Assembler {
    fn on_chunk(&mut self, data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        if data.trim().is_empty() {
            return Ok(Vec::new());
        }
        let chunk: Value =
            serde_json::from_str(data).map_err(|e| ProviderError::InvalidResponse {
                provider: PROVIDER.into(),
                message: format!("bad SSE JSON: {e}"),
            })?;
        if let Some(error) = chunk.get("error") {
            return Err(ProviderError::Stream {
                provider: PROVIDER.into(),
                kind: error["type"].as_str().unwrap_or("error").to_owned(),
                message: error["message"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| error.to_string()),
            });
        }
        if let Some(model) = chunk["model"].as_str() {
            self.model = Some(model.to_owned());
        }
        if chunk["usage"].is_object() {
            let u = &chunk["usage"];
            self.usage.input_tokens = u["prompt_tokens"].as_u64().unwrap_or(0);
            self.usage.output_tokens = u["completion_tokens"].as_u64().unwrap_or(0);
            self.usage.cache_read_input_tokens = u["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
        }
        let mut events = Vec::new();
        let Some(choice) = chunk["choices"].get(0) else {
            return Ok(events);
        };
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str()
            && !text.is_empty()
        {
            self.text.push_str(text);
            events.push(ProviderEvent::TextDelta(text.to_owned()));
        }
        // `reasoning_content` / `reasoning` (local reasoning models) is raw
        // chain of thought, not a progress summary: not surfaced.
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (n, call) in calls.iter().enumerate() {
                let index = call["index"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .unwrap_or(self.calls.len().saturating_sub(1).max(n))
                    .min(255);
                if self.calls.len() <= index {
                    self.calls.resize(index + 1, PendingCall::default());
                }
                let pending = &mut self.calls[index];
                if let Some(id) = call["id"].as_str()
                    && !id.is_empty()
                {
                    pending.id = id.to_owned();
                }
                if let Some(name) = call["function"]["name"].as_str() {
                    pending.name.push_str(name);
                }
                if !pending.started && !pending.name.is_empty() {
                    pending.started = true;
                    if pending.id.is_empty() {
                        pending.id = format!("call_{index}");
                    }
                    events.push(ProviderEvent::ToolUseStart {
                        id: pending.id.clone(),
                        name: pending.name.clone(),
                    });
                }
                // Ollama sends whole objects instead of strings.
                let piece = match &call["function"]["arguments"] {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                if !piece.is_empty() {
                    pending.arguments.push_str(&piece);
                    events.push(ProviderEvent::ToolInputDelta {
                        id: pending.id.clone(),
                        partial_json: piece,
                    });
                }
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_owned());
        }
        Ok(events)
    }

    fn finish(&mut self) -> ProviderEvent {
        let calls: Vec<PendingCall> = std::mem::take(&mut self.calls)
            .into_iter()
            .enumerate()
            .filter(|(_, c)| !c.name.is_empty())
            .map(|(i, mut c)| {
                if c.id.is_empty() {
                    c.id = format!("call_{i}");
                }
                c
            })
            .collect();
        let tool_calls: Vec<ToolCall> = calls
            .iter()
            .map(|c| ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                input: if c.arguments.trim().is_empty() {
                    Ok(json!({}))
                } else {
                    match serde_json::from_str::<Value>(&c.arguments) {
                        Ok(v @ Value::Object(_)) => Ok(v),
                        _ => Err(c.arguments.clone()),
                    }
                },
            })
            .collect();
        let mut native = json!({"role": "assistant", "content": if self.text.is_empty() { Value::Null } else { json!(self.text) }});
        if !calls.is_empty() {
            native["tool_calls"] = Value::Array(
                calls
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": {
                                "name": c.name,
                                "arguments": if c.arguments.trim().is_empty() { "{}".to_owned() } else { c.arguments.clone() },
                            }
                        })
                    })
                    .collect(),
            );
        }
        let stop_reason = match self.finish_reason.as_deref() {
            Some("stop") | None => {
                if tool_calls.is_empty() {
                    StopReason::EndTurn
                } else {
                    StopReason::ToolUse
                }
            }
            Some("tool_calls" | "function_call") => StopReason::ToolUse,
            Some("length") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::Refusal,
            Some(other) => StopReason::Other(other.to_owned()),
        };
        ProviderEvent::MessageStop {
            stop_reason,
            usage: self.usage,
            message: AssistantMessage {
                native,
                text: std::mem::take(&mut self.text),
                thinking: Vec::new(),
                tool_calls,
                model: self.model.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::credentials::{CredentialKind, CredentialResolver};

    #[test]
    fn request_limits_and_sampling() {
        let provider = OpenAiCompatProvider::new(
            OpenAiCompatOptions::default(),
            Arc::new(CredentialResolver::fixed(
                CredentialKind::OpenAi,
                Credential::None,
            )),
        );
        let mut request =
            ProviderRequest::new("llama3.2", "sys", vec![provider.user_message("hi")]);
        let body = provider.request_body(&request);
        assert!(body.get("max_completion_tokens").is_none());
        assert!(body.get("temperature").is_none());
        request.max_tokens = Some(300);
        request.temperature = Some(0.2);
        let body = provider.request_body(&request);
        assert_eq!(body["max_completion_tokens"], 300);
        assert_eq!(body["temperature"], 0.2);
        assert_eq!(body["messages"][0]["role"], "system");
    }
}
