//! The agent loop: model call, tool calls through the [`Backend`], repeat
//! until the model ends its turn.

use std::sync::Arc;

use dispatcher_core::action::{ActionError, Caller, CancellationToken, ErrorCode, Invocation};
use dispatcher_core::events::Event;
use dispatcher_protocol::Backend;
use futures::future::{self, Either};
use futures::stream::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::provider::{
    AssistantMessage, Provider, ProviderError, ProviderEvent, ProviderRequest, StopReason,
    ToolCall, ToolResult, Usage,
};
use crate::session::{Record, Session, ViewToolCall, ViewToolResult, now_ms};
use crate::tools::{ToolNames, tools_for};

/// Tool results longer than this are cut, with a note.
pub const MAX_TOOL_RESULT_BYTES: usize = 100 * 1024;

/// The system prompt. Stable (no dates, no per-run data) so it caches.
pub const SYSTEM_PROMPT: &str = "\
You are the assistant built into Dispatcher, a local-first developer workbench for HTTP APIs. \
Dispatcher keeps API requests in workspaces: folders of TOML files (dispatcher.toml, requests/, environments/) that live in git.

Your tools are Dispatcher actions, the same ones the app and the `dispatch` CLI use. Each tool description names its action id and whether it only reads, changes local files, or reaches the network. \
Use the tools to look things up instead of guessing: list and open workspaces, read requests, send them, read responses. \
When several workspaces are open, pass the `workspace` argument.

Write and network actions may wait for the user's approval. If a call comes back denied or with approval_required, don't retry the same call: explain what you wanted to do and why, and let the user decide. \
Never try to reveal secret values; requests reference secrets by name and Dispatcher fills them in.

Keep answers short and concrete. Say what you did and what you found.";

/// Settings of one run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub model: String,
    pub effort: Option<String>,
    pub max_iterations: u32,
    /// A workspace hint added to the user's message.
    pub workspace: Option<String>,
}

/// What a run produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RunOutcome {
    pub final_text: String,
    pub tool_calls: u32,
    pub usage: Usage,
    /// `end_turn`, `refusal`, `max_tokens`, `max_iterations`, `cancelled`, ...
    pub stop_reason: String,
}

/// Where the loop sends UI events.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// Runs `prompt` in `session` until the model ends its turn.
///
/// Every message is appended to the session as it completes. Provider
/// failures end the run with an error (after a `run_end` record).
pub async fn run(
    backend: Arc<dyn Backend>,
    provider: Arc<dyn Provider>,
    session: &mut Session,
    prompt: &str,
    options: &RunOptions,
    emit: &EventSink,
    cancel: &CancellationToken,
) -> Result<RunOutcome, ActionError> {
    let session_id = session.id().to_owned();
    let specs = backend.specs().await?;
    let (tools, names) = tools_for(&specs, provider.max_tool_name_len());

    // A cancelled earlier run may have left tool calls without results.
    let dangling = session.dangling_tool_calls();
    if !dangling.is_empty() {
        let results: Vec<ToolResult> = dangling
            .iter()
            .map(|c| ToolResult {
                call_id: c.call_id.clone(),
                name: names.tool(&c.action).unwrap_or(&c.action).to_owned(),
                content: error_content(
                    "cancelled",
                    "not executed: the previous run ended before this call finished",
                    None,
                ),
                is_error: true,
            })
            .collect();
        append(
            session,
            tool_results_record(&*provider, &results, &dangling),
        )?;
    }

    let text = match &options.workspace {
        Some(ws) if !ws.trim().is_empty() => format!("[Current workspace: {ws}]\n\n{prompt}"),
        _ => prompt.to_owned(),
    };
    append(
        session,
        Record::User {
            ts: now_ms(),
            text: prompt.to_owned(),
            native: provider.user_message(&text),
        },
    )?;

    let mut usage = Usage::default();
    let mut tool_call_count = 0u32;
    let mut final_text = String::new();

    for _ in 0..options.max_iterations.max(1) {
        if cancel.is_cancelled() {
            return finish_cancelled(session, emit, final_text, tool_call_count, usage);
        }
        let request = ProviderRequest {
            model: options.model.clone(),
            effort: options.effort.clone(),
            system: SYSTEM_PROMPT.to_owned(),
            tools: tools.clone(),
            messages: session.history(),
            max_tokens: None,
            temperature: None,
        };
        let turn = match stream_turn(&*provider, request, &session_id, emit, cancel).await {
            Turn::Done(t) => t,
            Turn::Cancelled => {
                return finish_cancelled(session, emit, final_text, tool_call_count, usage);
            }
            Turn::Failed(e) => {
                append(
                    session,
                    Record::RunEnd {
                        ts: now_ms(),
                        stop_reason: "error".into(),
                        error: Some(e.to_string()),
                    },
                )?;
                emit(Event::AgentFinished {
                    session: session_id.clone(),
                    stop_reason: "error".into(),
                });
                return Err(provider_error(e));
            }
        };
        let (stop_reason, turn_usage, message) = turn;
        usage.add(&turn_usage);
        let view_calls = view_calls(&message.tool_calls, &names);

        if stop_reason == StopReason::Refusal {
            // Partial output of a declined turn is not trusted or replayed.
            append(
                session,
                Record::Assistant {
                    ts: now_ms(),
                    native: None,
                    text: message.text.clone(),
                    thinking: message.thinking.clone(),
                    tool_calls: Vec::new(),
                    stop_reason: stop_reason.to_string(),
                    usage: turn_usage,
                    model: message.model.clone(),
                },
            )?;
            return finish(
                session,
                emit,
                RunOutcome {
                    final_text:
                        "The model declined to continue with this request (stop_reason: refusal)."
                            .into(),
                    tool_calls: tool_call_count,
                    usage,
                    stop_reason: stop_reason.to_string(),
                },
            );
        }

        append(
            session,
            Record::Assistant {
                ts: now_ms(),
                native: Some(message.native.clone()),
                text: message.text.clone(),
                thinking: message.thinking.clone(),
                tool_calls: view_calls.clone(),
                stop_reason: stop_reason.to_string(),
                usage: turn_usage,
                model: message.model.clone(),
            },
        )?;
        if !message.text.is_empty() {
            final_text = message.text.clone();
        }

        if message.tool_calls.is_empty() {
            if stop_reason == StopReason::PauseTurn {
                continue;
            }
            return finish(
                session,
                emit,
                RunOutcome {
                    final_text,
                    tool_calls: tool_call_count,
                    usage,
                    stop_reason: stop_reason.to_string(),
                },
            );
        }

        if stop_reason == StopReason::MaxTokens {
            // The last tool input may be cut off: answer every call without
            // running it, so the transcript stays valid, and stop.
            let results: Vec<ToolResult> = message
                .tool_calls
                .iter()
                .map(|c| ToolResult {
                    call_id: c.id.clone(),
                    name: c.name.clone(),
                    content: error_content(
                        "not_executed",
                        "not executed: the response hit max_tokens, so the input may be incomplete",
                        None,
                    ),
                    is_error: true,
                })
                .collect();
            append(
                session,
                tool_results_record(&*provider, &results, &view_calls),
            )?;
            return finish(
                session,
                emit,
                RunOutcome {
                    final_text,
                    tool_calls: tool_call_count,
                    usage,
                    stop_reason: stop_reason.to_string(),
                },
            );
        }

        let results = run_tools(
            &backend,
            &message.tool_calls,
            &names,
            &session_id,
            emit,
            cancel,
        )
        .await;
        tool_call_count += u32::try_from(results.len()).unwrap_or(u32::MAX);
        let tool_results: Vec<ToolResult> = results.iter().map(|(r, _)| r.clone()).collect();
        let views: Vec<ViewToolResult> = results.into_iter().map(|(_, v)| v).collect();
        append(
            session,
            Record::ToolResults {
                ts: now_ms(),
                native: provider.tool_result_messages(&tool_results),
                results: views,
            },
        )?;
        if cancel.is_cancelled() {
            return finish_cancelled(session, emit, final_text, tool_call_count, usage);
        }
    }

    finish(
        session,
        emit,
        RunOutcome {
            final_text,
            tool_calls: tool_call_count,
            usage,
            stop_reason: "max_iterations".into(),
        },
    )
}

enum Turn {
    Done((StopReason, Usage, AssistantMessage)),
    Cancelled,
    Failed(ProviderError),
}

/// Streams one model call, forwarding text and progress to `emit`.
async fn stream_turn(
    provider: &dyn Provider,
    request: ProviderRequest,
    session: &str,
    emit: &EventSink,
    cancel: &CancellationToken,
) -> Turn {
    let opened = {
        let open = provider.stream(request);
        let cancelled = Box::pin(cancel.cancelled());
        match future::select(open, cancelled).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => return Turn::Cancelled,
        }
    };
    let mut stream = match opened {
        Ok(s) => s,
        Err(e) => return Turn::Failed(e),
    };
    loop {
        let next = {
            let cancelled = Box::pin(cancel.cancelled());
            match future::select(stream.next(), cancelled).await {
                Either::Left((item, _)) => item,
                Either::Right(_) => return Turn::Cancelled,
            }
        };
        match next {
            None => {
                return Turn::Failed(ProviderError::Stream {
                    provider: provider.id().into(),
                    kind: "incomplete".into(),
                    message: "the stream ended without a final message".into(),
                });
            }
            Some(Err(e)) => return Turn::Failed(e),
            Some(Ok(event)) => match event {
                ProviderEvent::TextDelta(text) => emit(Event::AgentDelta {
                    session: session.to_owned(),
                    text,
                }),
                ProviderEvent::ThinkingDelta(text) => emit(Event::AgentThinking {
                    session: session.to_owned(),
                    text,
                }),
                ProviderEvent::MessageStop {
                    stop_reason,
                    usage,
                    message,
                } => return Turn::Done((stop_reason, usage, message)),
                ProviderEvent::ToolUseStart { .. }
                | ProviderEvent::ToolInputDelta { .. }
                | ProviderEvent::ToolUseComplete(_) => {}
            },
        }
    }
}

/// Runs one turn's tool calls concurrently; results keep the calls' order.
async fn run_tools(
    backend: &Arc<dyn Backend>,
    calls: &[ToolCall],
    names: &ToolNames,
    session: &str,
    emit: &EventSink,
    cancel: &CancellationToken,
) -> Vec<(ToolResult, ViewToolResult)> {
    let futures = calls.iter().map(|call| {
        let action = names.action(&call.name).map(str::to_owned);
        let backend = Arc::clone(backend);
        let emit = Arc::clone(emit);
        let cancel = cancel.clone();
        let session = session.to_owned();
        let call = call.clone();
        async move {
            let label = action.clone().unwrap_or_else(|| call.name.clone());
            let outcome: Result<Value, ActionError> = match (&action, &call.input) {
                (None, _) => Err(ActionError::not_found(format!(
                    "no tool named {:?}; use one of the tools listed",
                    call.name
                ))),
                (Some(_), Err(raw)) => Err(ActionError::invalid_input(
                    "the tool input is not a JSON object",
                )
                .with_details(json!({ "INVALID_JSON": raw }))),
                (Some(action), Ok(input)) => {
                    emit(Event::AgentToolCall {
                        session: session.clone(),
                        call_id: call.id.clone(),
                        action: action.clone(),
                        input: redact(input),
                    });
                    let invocation = Invocation::new(
                        action.clone(),
                        input.clone(),
                        Caller::Agent {
                            session: session.clone(),
                        },
                    )
                    .with_cancel(cancel);
                    backend.invoke(invocation).await
                }
            };
            let (content, is_error, summary) = match &outcome {
                Ok(value) => {
                    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".into());
                    let summary = format!("ok: {}", preview(&text, 160));
                    (truncate_result(text), false, summary)
                }
                Err(e) => (
                    truncate_result(error_content(
                        e.code.as_str(),
                        &e.message,
                        e.details.as_ref(),
                    )),
                    true,
                    format!("{}: {}", e.code, preview(&e.message, 200)),
                ),
            };
            emit(Event::AgentToolResult {
                session: session.clone(),
                call_id: call.id.clone(),
                ok: !is_error,
                summary: summary.clone(),
            });
            (
                ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content,
                    is_error,
                },
                ViewToolResult {
                    call_id: call.id,
                    action: label,
                    ok: !is_error,
                    summary,
                },
            )
        }
    });
    future::join_all(futures).await
}

fn view_calls(calls: &[ToolCall], names: &ToolNames) -> Vec<ViewToolCall> {
    calls
        .iter()
        .map(|c| ViewToolCall {
            call_id: c.id.clone(),
            action: names.action(&c.name).unwrap_or(&c.name).to_owned(),
            input: match &c.input {
                Ok(v) => redact(v),
                Err(raw) => json!({ "INVALID_JSON": preview(raw, 500) }),
            },
        })
        .collect()
}

fn tool_results_record(
    provider: &dyn Provider,
    results: &[ToolResult],
    calls: &[ViewToolCall],
) -> Record {
    Record::ToolResults {
        ts: now_ms(),
        native: provider.tool_result_messages(results),
        results: results
            .iter()
            .zip(calls)
            .map(|(r, c)| ViewToolResult {
                call_id: r.call_id.clone(),
                action: c.action.clone(),
                ok: !r.is_error,
                summary: preview(&r.content, 200),
            })
            .collect(),
    }
}

/// The JSON content of an `is_error` tool result.
fn error_content(code: &str, message: &str, details: Option<&Value>) -> String {
    let mut error = json!({ "code": code, "message": message });
    if let Some(details) = details {
        error["details"] = details.clone();
    }
    json!({ "error": error }).to_string()
}

/// Cuts `text` to [`MAX_TOOL_RESULT_BYTES`] on a character boundary.
pub fn truncate_result(text: String) -> String {
    if text.len() <= MAX_TOOL_RESULT_BYTES {
        return text;
    }
    let mut end = MAX_TOOL_RESULT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[truncated: the result was {} bytes; this is the first {end}. Ask for less, for example a smaller max_bytes or a narrower query.]",
        &text[..end],
        text.len()
    )
}

fn preview(text: &str, max_chars: usize) -> String {
    let one_line: String = text
        .chars()
        .map(|c| if c == '\n' { ' ' } else { c })
        .collect();
    if one_line.chars().count() <= max_chars {
        one_line
    } else {
        format!("{}…", one_line.chars().take(max_chars).collect::<String>())
    }
}

const SENSITIVE: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "authorization",
    "api_key",
    "apikey",
    "api-key",
    "cookie",
    "credential",
    "private_key",
];

/// A copy of `value` with sensitive-looking fields masked and long strings
/// cut, for events and the UI view.
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let key = k.to_ascii_lowercase();
                    if SENSITIVE.iter().any(|s| key.contains(s)) && !v.is_null() {
                        (k.clone(), json!("[redacted]"))
                    } else {
                        (k.clone(), redact(v))
                    }
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::String(s) if s.len() > 2000 => json!(preview(s, 2000)),
        other => other.clone(),
    }
}

fn append(session: &mut Session, record: Record) -> Result<(), ActionError> {
    session
        .append(record)
        .map_err(|e| ActionError::failed(format!("cannot write the session transcript: {e}")))
}

fn finish(
    session: &mut Session,
    emit: &EventSink,
    outcome: RunOutcome,
) -> Result<RunOutcome, ActionError> {
    append(
        session,
        Record::RunEnd {
            ts: now_ms(),
            stop_reason: outcome.stop_reason.clone(),
            error: None,
        },
    )?;
    emit(Event::AgentFinished {
        session: session.id().to_owned(),
        stop_reason: outcome.stop_reason.clone(),
    });
    Ok(outcome)
}

/// Records the cancellation and returns a `cancelled` error (the contract of
/// a cancelled action), with what was done so far in `details`.
fn finish_cancelled(
    session: &mut Session,
    emit: &EventSink,
    final_text: String,
    tool_calls: u32,
    usage: Usage,
) -> Result<RunOutcome, ActionError> {
    let outcome = finish(
        session,
        emit,
        RunOutcome {
            final_text,
            tool_calls,
            usage,
            stop_reason: "cancelled".into(),
        },
    )?;
    Err(ActionError::cancelled("the agent run was cancelled")
        .with_details(serde_json::to_value(&outcome).unwrap_or(Value::Null)))
}

/// A provider failure as an action error.
pub fn provider_error(e: ProviderError) -> ActionError {
    let code = match &e {
        ProviderError::Transport { .. } => ErrorCode::Transport,
        _ => ErrorCode::Failed,
    };
    let mut details = json!({ "kind": e.kind() });
    match &e {
        ProviderError::RateLimited {
            retry_after: Some(d),
            ..
        } => details["retry_after_secs"] = json!(d.as_secs()),
        ProviderError::Api { status, kind, .. } => {
            details["status"] = json!(status);
            details["error_type"] = json!(kind);
        }
        ProviderError::Stream { kind, .. } => details["error_type"] = json!(kind),
        _ => {}
    }
    ActionError::new(code, e.to_string()).with_details(details)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_large_results_on_char_boundary() {
        let big = "é".repeat(MAX_TOOL_RESULT_BYTES);
        let out = truncate_result(big);
        assert!(out.contains("[truncated: the result was"));
        assert!(out.len() < MAX_TOOL_RESULT_BYTES + 300);
        assert_eq!(truncate_result("small".into()), "small");
    }

    #[test]
    fn redacts_sensitive_fields() {
        let v = json!({"vars": {"api_key": "sk-1", "Authorization": "Bearer x", "name": "n"}, "list": [{"token": 1}]});
        let r = redact(&v);
        assert_eq!(r["vars"]["api_key"], "[redacted]");
        assert_eq!(r["vars"]["Authorization"], "[redacted]");
        assert_eq!(r["vars"]["name"], "n");
        assert_eq!(r["list"][0]["token"], "[redacted]");
    }
}
