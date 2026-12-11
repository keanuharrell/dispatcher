//! Run records and the in-memory [`AiRuns`] store (ARCHITECTURE.md §8d).
//!
//! Records are kept in memory, like responses: the last
//! [`MAX_PROMPT_RUNS`] prompt runs and [`MAX_EVAL_RUNS`] eval runs. Ids are
//! core's time-ordered ids, so persisting them later keeps them stable.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use dispatcher_agent::provider::Usage;
use dispatcher_core::action::ActionError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_PROMPT_RUNS: usize = 200;
pub const MAX_EVAL_RUNS: usize = 20;

/// An [`ActionError`] in a result (same shape: `{code, message, details}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl From<&ActionError> for RunError {
    fn from(e: &ActionError) -> Self {
        Self {
            code: e.code.as_str().to_owned(),
            message: e.message.clone(),
            details: e.details.clone(),
        }
    }
}

/// Everything one prompt run did.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunRecord {
    pub run_id: String,
    /// The `prompt.compare` or `eval.run` this run belongs to.
    pub group: Option<String>,
    /// The prompt file's id; `None` for an inline prompt.
    pub prompt_id: Option<String>,
    pub workspace_id: Option<String>,
    /// `anthropic` or `openai_compat`.
    pub provider: String,
    /// The model asked for.
    pub model: String,
    /// The model that answered, as the API reported it (may differ after a
    /// fallback).
    pub model_used: Option<String>,
    pub started_ms: u64,
    /// From the first request to the end of the last response.
    pub latency_ms: u64,
    /// Time to the first streamed token of the first model call.
    pub ttft_ms: Option<u64>,
    /// `end_turn`, `tool_use` (a tool without a canned result or action),
    /// `max_tokens`, `refusal`, `max_turns`, `cancelled`, `error`, ...
    pub stop_reason: String,
    /// Whether the run completed without an error.
    pub ok: bool,
    pub error: Option<RunError>,
    /// Summed over every model call.
    pub usage: Usage,
    /// The final answer text (the last model call's text).
    pub text: String,
    /// Progress updates the model streamed (never hidden reasoning).
    pub thinking: Vec<String>,
    /// Each model call, request and response.
    pub turns: Vec<TurnRecord>,
    /// Every tool call the model made, in order.
    pub tool_calls: Vec<ToolCallRecord>,
}

/// One model call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TurnRecord {
    /// The JSON body sent (credentials are headers and never recorded).
    pub request: Value,
    /// The assistant message as returned (`null` if the call failed).
    pub response: Value,
    pub stop_reason: Option<String>,
    pub usage: Usage,
    pub latency_ms: u64,
    pub ttft_ms: Option<u64>,
}

/// Where a tool call's result came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolSourceKind {
    /// The prompt's canned `response`.
    Mock,
    /// A Dispatcher action.
    Action,
    /// Not answered: the run stopped to show the call.
    None,
}

/// One tool call, for inspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolCallRecord {
    /// Index into `turns`.
    pub turn: usize,
    pub call_id: String,
    pub name: String,
    /// The parsed input, or the raw text when it wasn't a JSON object.
    pub input: Value,
    pub source: ToolSourceKind,
    /// The result sent back (`null` when not answered).
    pub output: Value,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
}

/// A short form of a run for lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RunSummary {
    pub run_id: String,
    pub group: Option<String>,
    pub prompt_id: Option<String>,
    pub provider: String,
    pub model: String,
    pub started_ms: u64,
    pub latency_ms: u64,
    pub stop_reason: String,
    pub ok: bool,
    pub usage: Usage,
    pub tool_calls: usize,
    /// The first 200 characters of the answer.
    pub preview: String,
}

impl RunRecord {
    pub fn summary(&self) -> RunSummary {
        RunSummary {
            run_id: self.run_id.clone(),
            group: self.group.clone(),
            prompt_id: self.prompt_id.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            started_ms: self.started_ms,
            latency_ms: self.latency_ms,
            stop_reason: self.stop_reason.clone(),
            ok: self.ok,
            usage: self.usage,
            tool_calls: self.tool_calls.len(),
            preview: self.text.chars().take(200).collect(),
        }
    }
}

/// One assertion's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AssertionResult {
    /// The assertion's `type`.
    #[serde(rename = "type")]
    pub kind: String,
    pub passed: bool,
    /// Why it failed (or the judge's reason).
    pub message: Option<String>,
}

/// One case on one model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CaseResult {
    pub case: String,
    pub model: String,
    pub passed: bool,
    pub run_id: Option<String>,
    /// Why the run failed (assertions not checked then).
    pub error: Option<RunError>,
    pub latency_ms: u64,
    pub usage: Usage,
    /// The answer, cut to 4000 characters.
    pub text: String,
    pub assertions: Vec<AssertionResult>,
}

/// Totals of an eval run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalSummary {
    /// Case × model pairs.
    pub total: usize,
    pub passed: usize,
    /// Ran, but an assertion failed.
    pub failed: usize,
    /// The run itself failed.
    pub errored: usize,
    pub pass_rate: f64,
    pub threshold: f64,
    /// `pass_rate >= threshold`.
    pub ok: bool,
    pub duration_ms: u64,
    /// Including judge calls.
    pub usage: Usage,
}

/// What `eval.run` returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalResult {
    pub eval_run_id: String,
    pub eval_id: String,
    pub prompt_id: String,
    pub workspace_id: String,
    pub started_ms: u64,
    pub models: Vec<String>,
    pub summary: EvalSummary,
    /// Ordered by case, then model.
    pub results: Vec<CaseResult>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Recent runs, in memory. A registry service.
#[derive(Debug, Default)]
pub struct AiRuns {
    runs: Mutex<VecDeque<RunRecord>>,
    evals: Mutex<VecDeque<EvalResult>>,
}

impl AiRuns {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores a run, dropping the oldest past [`MAX_PROMPT_RUNS`].
    pub fn insert(&self, record: RunRecord) {
        let mut runs = lock(&self.runs);
        runs.retain(|r| r.run_id != record.run_id);
        runs.push_back(record);
        while runs.len() > MAX_PROMPT_RUNS {
            runs.pop_front();
        }
    }

    pub fn get(&self, run_id: &str) -> Option<RunRecord> {
        lock(&self.runs)
            .iter()
            .find(|r| r.run_id == run_id)
            .cloned()
    }

    /// Newest first, filtered.
    pub fn list(&self, prompt: Option<&str>, group: Option<&str>, limit: usize) -> Vec<RunSummary> {
        lock(&self.runs)
            .iter()
            .rev()
            .filter(|r| prompt.is_none_or(|p| r.prompt_id.as_deref() == Some(p)))
            .filter(|r| group.is_none_or(|g| r.group.as_deref() == Some(g)))
            .take(limit)
            .map(RunRecord::summary)
            .collect()
    }

    pub fn insert_eval(&self, result: EvalResult) {
        let mut evals = lock(&self.evals);
        evals.retain(|r| r.eval_run_id != result.eval_run_id);
        evals.push_back(result);
        while evals.len() > MAX_EVAL_RUNS {
            evals.pop_front();
        }
    }

    pub fn get_eval(&self, eval_run_id: &str) -> Option<EvalResult> {
        lock(&self.evals)
            .iter()
            .find(|r| r.eval_run_id == eval_run_id)
            .cloned()
    }
}
