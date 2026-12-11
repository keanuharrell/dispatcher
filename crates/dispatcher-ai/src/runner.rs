//! Running a prompt: render it, call the model (streaming), answer tool calls
//! that can be answered, and record everything.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use dispatcher_agent::agent::{provider_error, truncate_result};
use dispatcher_agent::config::{self, AgentConfig, ProviderKind};
use dispatcher_agent::provider::{
    AssistantMessage, Provider, ProviderError, ProviderEvent, ProviderRequest, StopReason,
    ToolCall, ToolDef, ToolResult, Usage,
};
use dispatcher_core::action::{
    ActionError, ActionSpec, Caller, CancellationToken, Invocation, now_ms,
};
use dispatcher_core::events::Event;
use dispatcher_core::interpolate::{Scope, mask_secrets, render_strings};
use dispatcher_core::{PrepareError, ScopeError};
use dispatcher_protocol::Backend;
use futures::future::{self, Either};
use futures::stream::StreamExt;
use indexmap::IndexMap;
use serde_json::{Value, json};

use crate::model::{Prompt, PromptMessage, Role};
use crate::record::{RunError, RunRecord, ToolCallRecord, ToolSourceKind, TurnRecord};

/// Model calls per run when no `max_turns` is set.
pub const DEFAULT_MAX_TURNS: u32 = 4;
/// Highest `max_turns` honoured.
pub const MAX_TURNS_LIMIT: u32 = 20;

/// Where run events go.
pub type EventSink = Arc<dyn Fn(Event) + Send + Sync>;

/// How a tool call is answered.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolSource {
    /// A canned result (rendered JSON text).
    Mock(String),
    /// A Dispatcher action id.
    Action(String),
    /// Not answered: the run stops to show the call.
    None,
}

/// A tool ready to offer.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub source: ToolSource,
}

/// A prompt rendered and resolved, ready for [`execute`].
#[derive(Debug, Clone)]
pub struct PreparedRun {
    pub run_id: String,
    pub group: Option<String>,
    pub prompt_id: Option<String>,
    pub workspace_id: Option<String>,
    pub kind: ProviderKind,
    pub model: String,
    pub effort: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub max_turns: u32,
    pub system: String,
    pub messages: Vec<PromptMessage>,
    pub tools: Vec<ResolvedTool>,
    /// Secret values rendered into the prompt; masked in records and events.
    pub secret_values: Vec<String>,
}

/// Picks the provider and model for a run.
///
/// `model` is `[provider:]model`. The provider is, in order: the prefix
/// (`anthropic:`, `openai_compat:` or `openai:`), the prompt's `provider`,
/// `anthropic` for `claude-*` models, then agent.toml's. Without a model,
/// agent.toml's model for that provider is used.
pub fn resolve_model(
    model: Option<&str>,
    prompt_provider: Option<ProviderKind>,
    config: &AgentConfig,
) -> Result<(ProviderKind, String), ActionError> {
    let model = model.map(str::trim).filter(|m| !m.is_empty());
    let (prefixed, name) = match model {
        Some(m) => {
            if let Some(rest) = m.strip_prefix("anthropic:") {
                (Some(ProviderKind::Anthropic), Some(rest))
            } else if let Some(rest) = m
                .strip_prefix("openai_compat:")
                .or_else(|| m.strip_prefix("openai:"))
            {
                (Some(ProviderKind::OpenaiCompat), Some(rest))
            } else {
                (None, Some(m))
            }
        }
        None => (None, None),
    };
    let kind = prefixed
        .or(prompt_provider)
        .or_else(|| {
            name.filter(|n| n.starts_with("claude"))
                .map(|_| ProviderKind::Anthropic)
        })
        .unwrap_or(config.provider);
    let model = match name.filter(|n| !n.trim().is_empty()) {
        Some(n) => n.to_owned(),
        None => config.model_for(kind).ok_or_else(|| {
            ActionError::invalid_input(format!(
                "no model for {}: set `model` in the prompt or pass one",
                kind.as_str()
            ))
        })?,
    };
    Ok((kind, model))
}

/// What [`prepare`] needs besides the prompt.
#[derive(Debug, Clone, Default)]
pub struct PrepareInput {
    pub run_id: String,
    pub group: Option<String>,
    pub prompt_id: Option<String>,
    pub workspace_id: Option<String>,
    /// Run vars; they win over the prompt's `[vars]`.
    pub vars: IndexMap<String, String>,
    /// The model string (overrides the prompt's).
    pub model: Option<String>,
    /// Overrides the prompt's provider.
    pub provider: Option<ProviderKind>,
}

/// An unknown environment as an action error.
pub fn scope_error(e: ScopeError) -> ActionError {
    let message = e.to_string();
    let ScopeError::UnknownEnvironment { name, available } = e;
    ActionError::invalid_input(message)
        .with_details(json!({ "environment": name, "available": available }))
}

/// Builds the interpolation scope from the merged run and prompt vars (the
/// caller adds workspace layers, under its lock).
pub type ScopeFn<'s> = dyn Fn(IndexMap<String, String>) -> Result<Scope<'s>, ActionError> + 's;

/// A scope with only the given vars (no workspace).
pub fn vars_only(vars: IndexMap<String, String>) -> Result<Scope<'static>, ActionError> {
    Ok(Scope::from_vars(vars))
}

/// Renders and validates `prompt` for one run.
///
/// `make_scope` turns the merged vars (run vars over the prompt's `[vars]`)
/// into a scope. `actions` are the registry's specs by id, for tools bound
/// to actions without their own schema.
pub fn prepare(
    prompt: &Prompt,
    input: PrepareInput,
    make_scope: &ScopeFn<'_>,
    config: &AgentConfig,
    actions: &HashMap<String, ActionSpec>,
) -> Result<PreparedRun, ActionError> {
    let model_spec = input.model.as_deref().or(prompt.model.as_deref());
    let (kind, model) = resolve_model(model_spec, input.provider.or(prompt.provider), config)?;

    if prompt.messages.is_empty() {
        return Err(ActionError::invalid_input(
            "the prompt has no messages: add a [[messages]] entry with role = \"user\"",
        ));
    }
    if prompt.messages.last().map(|m| m.role) != Some(Role::User) {
        return Err(ActionError::invalid_input(
            "the last message must be from the user (current models don't accept an assistant prefill)",
        ));
    }
    let params = &prompt.params;
    if let Some(effort) = &params.effort {
        config::validate_effort(effort).map_err(|e| ActionError::invalid_input(e.to_string()))?;
    }
    let effort = params.effort.clone().or_else(|| match kind {
        ProviderKind::Anthropic => Some(config.effort.clone()),
        ProviderKind::OpenaiCompat => None,
    });

    // Variables: run vars, then the prompt's defaults, then the workspace.
    let mut vars = input.vars.clone();
    for (k, v) in &prompt.vars {
        vars.entry(k.clone()).or_insert_with(|| v.clone());
    }
    let scope = make_scope(vars)?;

    let mut templates: Vec<(String, String)> = vec![("system".into(), prompt.system.clone())];
    for (i, m) in prompt.messages.iter().enumerate() {
        templates.push((format!("messages[{i}].content"), m.content.clone()));
    }
    let mut response_slots = Vec::new();
    for (i, t) in prompt.tools.iter().enumerate() {
        if let Some(response) = &t.response {
            response_slots.push(i);
            templates.push((format!("tools[{i}].response"), response.clone()));
        }
    }
    let rendered = render_strings(&templates, &scope).map_err(prepare_error)?;
    let mut values = rendered.values.into_iter();
    let system = values.next().unwrap_or_default();
    let messages: Vec<PromptMessage> = prompt
        .messages
        .iter()
        .map(|m| PromptMessage {
            role: m.role,
            content: values.next().unwrap_or_default(),
        })
        .collect();
    let mut responses: HashMap<usize, String> = response_slots.into_iter().zip(values).collect();

    let mut tools: Vec<ResolvedTool> = Vec::new();
    for (i, t) in prompt.tools.iter().enumerate() {
        let valid_name = !t.name.is_empty()
            && t.name.len() <= 64
            && t.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid_name {
            return Err(ActionError::invalid_input(format!(
                "tools[{i}].name {:?} must be 1 to 64 letters, digits, `_` or `-`",
                t.name
            )));
        }
        if tools.iter().any(|x| x.name == t.name) {
            return Err(ActionError::invalid_input(format!(
                "two tools are named {:?}",
                t.name
            )));
        }
        let spec = match &t.action {
            Some(action) => Some(actions.get(action).ok_or_else(|| {
                ActionError::invalid_input(format!(
                    "tools[{i}] runs action {action:?}, which doesn't exist"
                ))
            })?),
            None => None,
        };
        let input_schema = match &t.input_schema {
            Some(text) => {
                let schema: Value = serde_json::from_str(text).map_err(|e| {
                    ActionError::invalid_input(format!("tools[{i}].input_schema is not JSON: {e}"))
                })?;
                if schema.get("type").and_then(Value::as_str) != Some("object") {
                    return Err(ActionError::invalid_input(format!(
                        "tools[{i}].input_schema must be an object schema (\"type\": \"object\")"
                    )));
                }
                schema
            }
            None => spec
                .map(|s| s.input_schema.clone())
                .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
        };
        let description = if t.description.trim().is_empty() {
            spec.map(|s| s.description.clone()).unwrap_or_default()
        } else {
            t.description.clone()
        };
        let source = match (&t.action, responses.remove(&i)) {
            (Some(action), _) => ToolSource::Action(action.clone()),
            (None, Some(response)) => {
                if serde_json::from_str::<Value>(&response).is_err() {
                    return Err(ActionError::invalid_input(format!(
                        "tools[{i}].response is not JSON after interpolation"
                    )));
                }
                ToolSource::Mock(response)
            }
            (None, None) => ToolSource::None,
        };
        tools.push(ResolvedTool {
            name: t.name.clone(),
            description,
            input_schema,
            source,
        });
    }

    Ok(PreparedRun {
        run_id: input.run_id,
        group: input.group,
        prompt_id: input.prompt_id,
        workspace_id: input.workspace_id,
        kind,
        model,
        effort,
        max_tokens: params.max_tokens,
        temperature: params.temperature,
        max_turns: params
            .max_turns
            .unwrap_or(DEFAULT_MAX_TURNS)
            .clamp(1, MAX_TURNS_LIMIT),
        system,
        messages,
        tools,
        secret_values: rendered.secret_values,
    })
}

/// A prepare failure as an action error (`invalid_input`, with
/// `details.missing` for missing variables).
pub fn prepare_error(e: PrepareError) -> ActionError {
    match &e {
        PrepareError::MissingVariables(names) => {
            ActionError::invalid_input(e.to_string()).with_details(json!({ "missing": names }))
        }
        PrepareError::Secret(_) => ActionError::failed(e.to_string()),
        _ => ActionError::invalid_input(e.to_string()),
    }
}

/// Runs a prepared prompt. Never fails: errors end up in the record
/// (`ok: false`, `error`). Emits `PromptRun*` events through `emit`.
pub async fn execute(
    run: PreparedRun,
    provider: Arc<dyn Provider>,
    backend: Option<Arc<dyn Backend>>,
    emit: EventSink,
    cancel: CancellationToken,
) -> RunRecord {
    let secrets = run.secret_values.clone();
    let masked = |text: &str| mask_secrets(text, &secrets);
    emit(Event::PromptRunStarted {
        run_id: run.run_id.clone(),
        group: run.group.clone(),
        prompt_id: run.prompt_id.clone(),
        provider: run.kind.as_str().to_owned(),
        model: run.model.clone(),
    });

    let started_ms = now_ms();
    let started = Instant::now();
    let tool_defs: Vec<ToolDef> = run
        .tools
        .iter()
        .map(|t| ToolDef {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        })
        .collect();
    let mut history: Vec<Value> = run
        .messages
        .iter()
        .map(|m| match m.role {
            Role::User => provider.user_message(&m.content),
            Role::Assistant => provider.assistant_message(&m.content),
        })
        .collect();

    let mut record = RunRecord {
        run_id: run.run_id.clone(),
        group: run.group.clone(),
        prompt_id: run.prompt_id.clone(),
        workspace_id: run.workspace_id.clone(),
        provider: run.kind.as_str().to_owned(),
        model: run.model.clone(),
        model_used: None,
        started_ms,
        latency_ms: 0,
        ttft_ms: None,
        stop_reason: String::new(),
        ok: true,
        error: None,
        usage: Usage::default(),
        text: String::new(),
        thinking: Vec::new(),
        turns: Vec::new(),
        tool_calls: Vec::new(),
    };

    let mut stop: Option<String> = None;
    for turn_index in 0..run.max_turns {
        let request = ProviderRequest {
            model: run.model.clone(),
            effort: run.effort.clone(),
            system: run.system.clone(),
            tools: tool_defs.clone(),
            messages: history.clone(),
            max_tokens: run.max_tokens,
            temperature: run.temperature,
        };
        let body = provider.request_body(&request);
        let turn_started = Instant::now();
        let outcome = stream_turn(&*provider, request, &run.run_id, &emit, &masked, &cancel).await;
        let latency_ms = elapsed_ms(turn_started);
        let (stop_reason, usage, message, ttft) = match outcome {
            TurnOutcome::Done {
                stop_reason,
                usage,
                message,
                ttft_ms,
            } => (stop_reason, usage, message, ttft_ms),
            TurnOutcome::Cancelled => {
                record.ok = false;
                record.error = Some(RunError::from(&ActionError::cancelled("cancelled")));
                stop = Some("cancelled".into());
                break;
            }
            TurnOutcome::Failed(e) => {
                record.turns.push(TurnRecord {
                    request: body,
                    response: Value::Null,
                    stop_reason: None,
                    usage: Usage::default(),
                    latency_ms,
                    ttft_ms: None,
                });
                record.ok = false;
                record.error = Some(RunError::from(&provider_error(e)));
                stop = Some("error".into());
                break;
            }
        };
        if record.turns.is_empty() {
            record.ttft_ms = ttft;
        }
        record.usage.add(&usage);
        if message.model.is_some() {
            record.model_used = message.model.clone();
        }
        record.text = message.text.clone();
        record.thinking.extend(message.thinking.iter().cloned());
        record.turns.push(TurnRecord {
            request: body,
            response: message.native.clone(),
            stop_reason: Some(stop_reason.as_str().to_owned()),
            usage,
            latency_ms,
            ttft_ms: ttft,
        });
        let turn = record.turns.len() - 1;

        if stop_reason != StopReason::ToolUse || message.tool_calls.is_empty() {
            stop = Some(stop_reason.as_str().to_owned());
            break;
        }
        for call in &message.tool_calls {
            emit(Event::PromptRunToolCall {
                run_id: run.run_id.clone(),
                call_id: call.id.clone(),
                name: call.name.clone(),
                input: call_input(call),
            });
        }
        let answerable = message.tool_calls.iter().all(|c| {
            run.tools
                .iter()
                .find(|t| t.name == c.name)
                .is_none_or(|t| t.source != ToolSource::None)
        });
        if !answerable || turn_index + 1 == run.max_turns {
            for call in &message.tool_calls {
                let source = match run.tools.iter().find(|t| t.name == call.name) {
                    Some(t) => source_kind(&t.source),
                    None => ToolSourceKind::None,
                };
                record.tool_calls.push(ToolCallRecord {
                    turn,
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    input: call_input(call),
                    source,
                    output: Value::Null,
                    is_error: false,
                    duration_ms: None,
                });
            }
            stop = Some(if answerable { "max_turns" } else { "tool_use" }.into());
            break;
        }

        let answers = future::join_all(
            message
                .tool_calls
                .iter()
                .map(|call| answer(call, &run, backend.as_ref(), &cancel)),
        )
        .await;
        let mut results = Vec::new();
        for (call, answer) in message.tool_calls.iter().zip(answers) {
            results.push(ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                content: answer.content.clone(),
                is_error: answer.is_error,
            });
            record.tool_calls.push(ToolCallRecord {
                turn,
                call_id: call.id.clone(),
                name: call.name.clone(),
                input: call_input(call),
                source: answer.source,
                output: serde_json::from_str(&answer.content)
                    .unwrap_or(Value::String(answer.content)),
                is_error: answer.is_error,
                duration_ms: Some(answer.duration_ms),
            });
        }
        history.push(message.native.clone());
        history.extend(provider.tool_result_messages(&results));
        if cancel.is_cancelled() {
            record.ok = false;
            record.error = Some(RunError::from(&ActionError::cancelled("cancelled")));
            stop = Some("cancelled".into());
            break;
        }
    }
    record.stop_reason = stop.unwrap_or_else(|| "max_turns".into());
    record.latency_ms = elapsed_ms(started);
    let record = mask_record(record, &secrets);
    emit(Event::PromptRunFinished {
        run_id: record.run_id.clone(),
        group: record.group.clone(),
        ok: record.ok,
        stop_reason: record.stop_reason.clone(),
    });
    record
}

fn source_kind(source: &ToolSource) -> ToolSourceKind {
    match source {
        ToolSource::Mock(_) => ToolSourceKind::Mock,
        ToolSource::Action(_) => ToolSourceKind::Action,
        ToolSource::None => ToolSourceKind::None,
    }
}

fn call_input(call: &ToolCall) -> Value {
    match &call.input {
        Ok(v) => v.clone(),
        Err(raw) => Value::String(raw.clone()),
    }
}

struct Answer {
    content: String,
    is_error: bool,
    source: ToolSourceKind,
    duration_ms: u64,
}

async fn answer(
    call: &ToolCall,
    run: &PreparedRun,
    backend: Option<&Arc<dyn Backend>>,
    cancel: &CancellationToken,
) -> Answer {
    let started = Instant::now();
    let error = |code: &str, message: &str, details: Option<Value>, source| Answer {
        content: json!({"error": {"code": code, "message": message, "details": details}})
            .to_string(),
        is_error: true,
        source,
        duration_ms: elapsed_ms(started),
    };
    let Some(tool) = run.tools.iter().find(|t| t.name == call.name) else {
        return error(
            "not_found",
            &format!("no tool named {:?}; use one of the tools listed", call.name),
            None,
            ToolSourceKind::None,
        );
    };
    let source = source_kind(&tool.source);
    let input = match &call.input {
        Ok(v) => v.clone(),
        Err(raw) => {
            return error(
                "invalid_input",
                "the tool input is not a JSON object",
                Some(json!({ "INVALID_JSON": raw })),
                source,
            );
        }
    };
    match &tool.source {
        ToolSource::Mock(response) => Answer {
            content: response.clone(),
            is_error: false,
            source,
            duration_ms: elapsed_ms(started),
        },
        ToolSource::Action(action) => {
            let Some(backend) = backend else {
                return error(
                    "unsupported",
                    "action tools need the AI module to be bound to a registry",
                    None,
                    source,
                );
            };
            let invocation = Invocation::new(
                action.clone(),
                input,
                Caller::Agent {
                    session: format!("prompt:{}", run.run_id),
                },
            )
            .with_cancel(cancel.clone());
            match backend.invoke(invocation).await {
                Ok(value) => Answer {
                    content: truncate_result(
                        serde_json::to_string(&value).unwrap_or_else(|_| "null".into()),
                    ),
                    is_error: false,
                    source,
                    duration_ms: elapsed_ms(started),
                },
                Err(e) => error(e.code.as_str(), &e.message, e.details.clone(), source),
            }
        }
        ToolSource::None => error(
            "unsupported",
            "this tool has no response or action",
            None,
            source,
        ),
    }
}

enum TurnOutcome {
    Done {
        stop_reason: StopReason,
        usage: Usage,
        message: AssistantMessage,
        ttft_ms: Option<u64>,
    },
    Cancelled,
    Failed(ProviderError),
}

/// Streams one model call, forwarding text deltas.
async fn stream_turn(
    provider: &dyn Provider,
    request: ProviderRequest,
    run_id: &str,
    emit: &EventSink,
    masked: &(dyn Fn(&str) -> String + Sync),
    cancel: &CancellationToken,
) -> TurnOutcome {
    let started = Instant::now();
    let opened = {
        let open = provider.stream(request);
        let cancelled = Box::pin(cancel.cancelled());
        match future::select(open, cancelled).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => return TurnOutcome::Cancelled,
        }
    };
    let mut stream = match opened {
        Ok(s) => s,
        Err(e) => return TurnOutcome::Failed(e),
    };
    let mut ttft_ms = None;
    loop {
        let next = {
            let cancelled = Box::pin(cancel.cancelled());
            match future::select(stream.next(), cancelled).await {
                Either::Left((item, _)) => item,
                Either::Right(_) => return TurnOutcome::Cancelled,
            }
        };
        match next {
            None => {
                return TurnOutcome::Failed(ProviderError::Stream {
                    provider: provider.id().into(),
                    kind: "incomplete".into(),
                    message: "the stream ended without a final message".into(),
                });
            }
            Some(Err(e)) => return TurnOutcome::Failed(e),
            Some(Ok(event)) => {
                if ttft_ms.is_none()
                    && matches!(
                        event,
                        ProviderEvent::TextDelta(_)
                            | ProviderEvent::ThinkingDelta(_)
                            | ProviderEvent::ToolUseStart { .. }
                    )
                {
                    ttft_ms = Some(elapsed_ms(started));
                }
                match event {
                    ProviderEvent::TextDelta(text) => emit(Event::PromptRunDelta {
                        run_id: run_id.to_owned(),
                        text: masked(&text),
                    }),
                    ProviderEvent::MessageStop {
                        stop_reason,
                        usage,
                        message,
                    } => {
                        return TurnOutcome::Done {
                            stop_reason,
                            usage,
                            message,
                            ttft_ms,
                        };
                    }
                    _ => {}
                }
            }
        }
    }
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Masks every secret value in every string of the record.
fn mask_record(record: RunRecord, secrets: &[String]) -> RunRecord {
    if secrets.iter().all(String::is_empty) {
        return record;
    }
    let Ok(mut value) = serde_json::to_value(&record) else {
        return record;
    };
    mask_value(&mut value, secrets);
    serde_json::from_value(value).unwrap_or(record)
}

fn mask_value(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => *s = mask_secrets(s, secrets),
        Value::Array(items) => items.iter_mut().for_each(|v| mask_value(v, secrets)),
        Value::Object(map) => map.values_mut().for_each(|v| mask_value(v, secrets)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_resolution() {
        let config = AgentConfig::default();
        let r = |m: Option<&str>, p| resolve_model(m, p, &config).unwrap();
        assert_eq!(
            r(None, None),
            (ProviderKind::Anthropic, "claude-opus-5-5".into())
        );
        assert_eq!(
            r(Some("claude-haiku-5-5"), None),
            (ProviderKind::Anthropic, "claude-haiku-5-5".into())
        );
        assert_eq!(
            r(Some("openai_compat:llama3.2:latest"), None),
            (ProviderKind::OpenaiCompat, "llama3.2:latest".into())
        );
        assert_eq!(
            r(Some("openai:gpt-5"), None),
            (ProviderKind::OpenaiCompat, "gpt-5".into())
        );
        assert_eq!(
            r(Some("llama3.2"), Some(ProviderKind::OpenaiCompat)),
            (ProviderKind::OpenaiCompat, "llama3.2".into())
        );
        assert_eq!(
            r(
                Some("anthropic:claude-sonnet-5-5"),
                Some(ProviderKind::OpenaiCompat)
            ),
            (ProviderKind::Anthropic, "claude-sonnet-5-5".into())
        );
        // No model configured for OpenAI-compatible by default.
        assert!(resolve_model(None, Some(ProviderKind::OpenaiCompat), &config).is_err());
    }

    #[test]
    fn masks_nested_strings() {
        let mut v = json!({"a": "x s3cret y", "b": [{"c": "s3cret"}], "n": 1});
        mask_value(&mut v, &["s3cret".into()]);
        assert_eq!(v, json!({"a": "x •••• y", "b": [{"c": "••••"}], "n": 1}));
    }
}
