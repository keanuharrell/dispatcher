//! The `prompt.*` and `eval.*` actions.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use dispatcher_agent::config::{AgentConfig, ProviderKind};
use dispatcher_agent::provider::{Provider, Usage};
use dispatcher_core::action::{
    Action, ActionContext, ActionError, ActionSpec, ProgressUpdate, SideEffect, now_ms,
    time_ordered_id,
};
use dispatcher_core::events::Event;
use dispatcher_core::interpolate::Scope;
use dispatcher_core::state::WorkspaceHandle;
use dispatcher_core::{Revision, SecretStore};
use futures::future::{self, BoxFuture, FutureExt};
use futures::stream::{self, StreamExt};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::AiRuntime;
use crate::files::{self, FileDiagnostic, Kind};
use crate::grade;
use crate::model::{Assertion, Eval, Prompt, PromptParams, PromptPatch};
use crate::record::{
    AiRuns, AssertionResult, CaseResult, EvalResult, EvalSummary, RunRecord, RunSummary,
};
use crate::runner::{self, EventSink, PrepareInput, PreparedRun};

/// Most models one `prompt.compare` takes.
pub const MAX_COMPARE_MODELS: usize = 8;
/// Most cases in flight in one `eval.run`.
pub const MAX_EVAL_CONCURRENCY: u32 = 16;
const DEFAULT_EVAL_CONCURRENCY: u32 = 4;

// ---------------------------------------------------------------- helpers

fn load_config(runtime: &AiRuntime) -> Result<AgentConfig, ActionError> {
    AgentConfig::load(&runtime.options.config_path).map_err(|e| ActionError::failed(e.to_string()))
}

fn secrets(cx: &ActionContext) -> Arc<dyn SecretStore> {
    cx.services()
        .get::<Arc<dyn SecretStore>>()
        .map(|s| Arc::clone(&*s))
        .unwrap_or_else(|| Arc::new(dispatcher_core::MemorySecretStore::new()))
}

fn emitter(cx: &ActionContext) -> EventSink {
    let bus = cx.events().clone();
    Arc::new(move |event| bus.emit(event))
}

/// Registry specs by id, when some tool is bound to an action.
async fn action_specs(
    runtime: &AiRuntime,
    prompt: &Prompt,
) -> Result<HashMap<String, ActionSpec>, ActionError> {
    if prompt.tools.iter().all(|t| t.action.is_none()) {
        return Ok(HashMap::new());
    }
    let Some(backend) = runtime.backend.get() else {
        return Ok(HashMap::new());
    };
    Ok(backend
        .specs()
        .await?
        .into_iter()
        .map(|s| (s.id.to_string(), s))
        .collect())
}

fn check_client_id(field: &str, id: &Option<String>) -> Result<(), ActionError> {
    if let Some(id) = id {
        let ok = !id.is_empty()
            && id.len() <= 64
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !ok {
            return Err(ActionError::invalid_input(format!(
                "{field} must be 1 to 64 letters, digits, `_` or `-`"
            )));
        }
    }
    Ok(())
}

/// A prompt to run, from a file or inline, and where its variables come
/// from.
struct Source {
    prompt: Prompt,
    prompt_id: Option<String>,
    handle: Option<WorkspaceHandle>,
    env: Option<String>,
}

impl Source {
    fn load(
        cx: &ActionContext,
        workspace: Option<&str>,
        id: Option<&str>,
        inline: Option<Prompt>,
        env: Option<String>,
    ) -> Result<Self, ActionError> {
        match (id, inline) {
            (Some(_), Some(_)) => Err(ActionError::invalid_input(
                "pass either `id` or `prompt`, not both",
            )),
            (None, None) => Err(ActionError::invalid_input(
                "pass `id` (a prompt under prompts/) or an inline `prompt`",
            )),
            (Some(id), None) => {
                let handle = files::resolve(cx, workspace)?;
                let id = files::parse_id(Kind::Prompt, id)?;
                let (prompt, _, _) = {
                    let ws = handle.read();
                    files::read::<Prompt>(&**ws.store(), Kind::Prompt, &id)?
                };
                Ok(Self {
                    prompt,
                    prompt_id: Some(id.to_string()),
                    handle: Some(handle),
                    env,
                })
            }
            (None, Some(prompt)) => {
                let handle = if workspace.is_some() || env.is_some() {
                    Some(files::resolve(cx, workspace)?)
                } else {
                    None
                };
                Ok(Self {
                    prompt,
                    prompt_id: None,
                    handle,
                    env,
                })
            }
        }
    }

    fn workspace_id(&self) -> Option<String> {
        self.handle.as_ref().map(|h| h.id().to_owned())
    }

    /// Renders the prompt for one run.
    fn prepare(
        &self,
        prompt: &Prompt,
        input: PrepareInput,
        store: &dyn SecretStore,
        config: &AgentConfig,
        actions: &HashMap<String, ActionSpec>,
    ) -> Result<PreparedRun, ActionError> {
        let make_scope = |vars: IndexMap<String, String>| -> Result<Scope<'_>, ActionError> {
            match &self.handle {
                Some(handle) => {
                    let ws = handle.read();
                    Scope::for_workspace(&ws, self.env.as_deref(), vars, store)
                        .map_err(runner::scope_error)
                }
                None => Ok(Scope::from_vars(vars)),
            }
        };
        runner::prepare(prompt, input, &make_scope, config, actions)
    }
}

fn provider_for(
    runtime: &AiRuntime,
    kind: ProviderKind,
    config: &AgentConfig,
    store: &Arc<dyn SecretStore>,
) -> Arc<dyn Provider> {
    runtime
        .providers
        .build(kind, config, Some(Arc::clone(store)))
}

// ---------------------------------------------------------------- prompt CRUD

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptListEntry {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub description: Option<String>,
    pub messages: usize,
    pub tools: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptListOutput {
    pub workspace_id: String,
    pub prompts: Vec<PromptListEntry>,
    /// Files that don't parse (skipped) and unknown keys.
    pub diagnostics: Vec<FileDiagnostic>,
}

/// `prompt.list`.
#[derive(Debug, Clone, Copy)]
pub struct PromptListAction;

impl Action for PromptListAction {
    const ID: &'static str = "prompt.list";
    const TITLE: &'static str = "List Prompts";
    const DESCRIPTION: &'static str = "Lists the prompt files under prompts/ (id, name, model, message and tool counts) and any files that don't parse.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = WorkspaceInput;
    type Output = PromptListOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: WorkspaceInput,
    ) -> BoxFuture<'static, Result<PromptListOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let ws = handle.read();
            let (items, diagnostics) = files::list::<Prompt>(&**ws.store(), Kind::Prompt)?;
            Ok(PromptListOutput {
                workspace_id: handle.id().to_owned(),
                prompts: items
                    .into_iter()
                    .map(|(id, p)| PromptListEntry {
                        name: if p.name.is_empty() {
                            id.file_stem().to_owned()
                        } else {
                            p.name.clone()
                        },
                        id: id.to_string(),
                        model: p.model,
                        description: p.description,
                        messages: p.messages.len(),
                        tools: p.tools.len(),
                    })
                    .collect(),
                diagnostics,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptIdInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Prompt id: the path under prompts/ without .toml, e.g. "support/triage".
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptOutput {
    pub id: String,
    pub prompt: Prompt,
    /// Pass it as `expected_revision` to prompt.update or prompt.delete.
    pub revision: Revision,
    /// Unknown keys in the file (kept on save).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<FileDiagnostic>,
}

/// `prompt.get`.
#[derive(Debug, Clone, Copy)]
pub struct PromptGetAction;

impl Action for PromptGetAction {
    const ID: &'static str = "prompt.get";
    const TITLE: &'static str = "Get Prompt";
    const DESCRIPTION: &'static str = "Reads a prompt file: model, system prompt, messages with {{variables}} (not resolved), params, default vars and tools, plus its revision.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = PromptIdInput;
    type Output = PromptOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptIdInput,
    ) -> BoxFuture<'static, Result<PromptOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let id = files::parse_id(Kind::Prompt, &input.id)?;
            let ws = handle.read();
            let (prompt, revision, diagnostics) =
                files::read::<Prompt>(&**ws.store(), Kind::Prompt, &id)?;
            Ok(PromptOutput {
                id: id.to_string(),
                prompt,
                revision,
                diagnostics,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptCreateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Folder under prompts/, e.g. "support". Omit for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(regex(pattern = r"^/*([A-Za-z0-9_-][A-Za-z0-9._-]*/*)*$"))]
    pub folder: Option<String>,
    /// Display name; the file name (and id) is derived from it.
    #[schemars(length(min = 1))]
    pub name: String,
    /// The rest of the prompt. Default: one empty user message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
}

/// `prompt.create`.
#[derive(Debug, Clone, Copy)]
pub struct PromptCreateAction;

impl Action for PromptCreateAction {
    const ID: &'static str = "prompt.create";
    const TITLE: &'static str = "New Prompt";
    const DESCRIPTION: &'static str = "Creates a prompt file under prompts/. The id is the folder plus a slug of the name (-2, -3, ... on collision).";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = PromptCreateInput;
    type Output = PromptOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptCreateInput,
    ) -> BoxFuture<'static, Result<PromptOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let mut prompt = input.prompt.unwrap_or_else(|| Prompt {
                messages: vec![crate::model::PromptMessage::default()],
                ..Prompt::default()
            });
            prompt.name = input.name.clone();
            let (id, revision) = {
                let ws = handle.write();
                let store = &**ws.store();
                let id = files::new_id(store, Kind::Prompt, input.folder.as_deref(), &input.name)?;
                let revision = files::save(store, Kind::Prompt, &id, &prompt, None, false)?;
                (id, revision)
            };
            files::changed(&cx, &handle, Kind::Prompt, &id);
            Ok(PromptOutput {
                id: id.to_string(),
                prompt,
                revision,
                diagnostics: Vec::new(),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptUpdateInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub id: String,
    /// Fields to replace; others are unchanged.
    pub patch: PromptPatch,
    /// Fail with `conflict` if the file changed since this revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>,
}

/// `prompt.update`.
#[derive(Debug, Clone, Copy)]
pub struct PromptUpdateAction;

impl Action for PromptUpdateAction {
    const ID: &'static str = "prompt.update";
    const TITLE: &'static str = "Update Prompt";
    const DESCRIPTION: &'static str = "Changes a prompt file: each field in `patch` (name, description, provider, model, system, params, vars, messages, tools) replaces the stored one. Comments and unknown keys in the file are kept. Pass expected_revision to avoid overwriting someone else's change.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = PromptUpdateInput;
    type Output = PromptOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptUpdateInput,
    ) -> BoxFuture<'static, Result<PromptOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let id = files::parse_id(Kind::Prompt, &input.id)?;
            let (prompt, revision) = {
                let ws = handle.write();
                let store = &**ws.store();
                let (mut prompt, current, _) = files::read::<Prompt>(store, Kind::Prompt, &id)?;
                if let Some(expected) = input.expected_revision
                    && expected != current
                {
                    return Err(ActionError::conflict(format!(
                        "prompt {id} changed on disk since it was read"
                    ))
                    .with_details(json!({ "id": id, "current_revision": current })));
                }
                input.patch.apply(&mut prompt);
                let revision = files::save(store, Kind::Prompt, &id, &prompt, Some(current), true)?;
                (prompt, revision)
            };
            files::changed(&cx, &handle, Kind::Prompt, &id);
            Ok(PromptOutput {
                id: id.to_string(),
                prompt,
                revision,
                diagnostics: Vec::new(),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptDeleteInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<Revision>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptDeleteOutput {
    pub id: String,
}

/// `prompt.delete`.
#[derive(Debug, Clone, Copy)]
pub struct PromptDeleteAction;

impl Action for PromptDeleteAction {
    const ID: &'static str = "prompt.delete";
    const TITLE: &'static str = "Delete Prompt";
    const DESCRIPTION: &'static str = "Deletes a prompt file.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = PromptDeleteInput;
    type Output = PromptDeleteOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptDeleteInput,
    ) -> BoxFuture<'static, Result<PromptDeleteOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let id = files::parse_id(Kind::Prompt, &input.id)?;
            {
                let ws = handle.write();
                files::delete(&**ws.store(), Kind::Prompt, &id, input.expected_revision)?;
            }
            files::changed(&cx, &handle, Kind::Prompt, &id);
            Ok(PromptDeleteOutput { id: id.to_string() })
        }
        .boxed()
    }
}

// ---------------------------------------------------------------- prompt.run

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptRunInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// A prompt under prompts/. Give this or `prompt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// An inline prompt (same shape as a prompt file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// Values for {{variables}}; they win over the prompt's [vars].
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// Workspace environment for variables and secrets (default: the
    /// workspace's default environment).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// `[provider:]model`, overriding the prompt's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    /// Overrides the prompt's params field by field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<PromptParams>,
    /// Run id chosen by the client, to match events before the action
    /// answers. Default: a new time-ordered id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// `prompt.run`.
#[derive(Debug, Clone, Copy)]
pub struct PromptRunAction;

impl Action for PromptRunAction {
    const ID: &'static str = "prompt.run";
    const TITLE: &'static str = "Run Prompt";
    const DESCRIPTION: &'static str = "Runs a prompt (a file under prompts/ or inline) on a model and records everything: each request body and response, token usage, latency, time to first token, stop reason and every tool call with its input and output. Streams PromptRunDelta events. Tools with a canned response or a bound action are answered and the run continues; other tool calls stop the run (stop_reason tool_use) so they can be inspected.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = PromptRunInput;
    type Output = RunRecord;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptRunInput,
    ) -> BoxFuture<'static, Result<RunRecord, ActionError>> {
        async move { run_prompt(cx, input).await }.boxed()
    }
}

async fn run_prompt(cx: ActionContext, input: PromptRunInput) -> Result<RunRecord, ActionError> {
    check_client_id("run_id", &input.run_id)?;
    let runtime = cx.service::<AiRuntime>()?;
    let runs = cx.service::<AiRuns>()?;
    let config = load_config(&runtime)?;
    let source = Source::load(
        &cx,
        input.workspace.as_deref(),
        input.id.as_deref(),
        input.prompt.clone(),
        input.env.clone(),
    )?;
    let mut prompt = source.prompt.clone();
    if let Some(params) = &input.params {
        prompt.params = prompt.params.overlay(params);
    }
    let actions = action_specs(&runtime, &prompt).await?;
    let store = secrets(&cx);
    let run = source.prepare(
        &prompt,
        PrepareInput {
            run_id: input.run_id.clone().unwrap_or_else(time_ordered_id),
            group: None,
            prompt_id: source.prompt_id.clone(),
            workspace_id: source.workspace_id(),
            vars: input.vars.clone(),
            model: input.model.clone(),
            provider: input.provider,
        },
        &*store,
        &config,
        &actions,
    )?;
    let provider = provider_for(&runtime, run.kind, &config, &store);
    let record = runner::execute(
        run,
        provider,
        runtime.backend.get().cloned(),
        emitter(&cx),
        cx.cancellation().clone(),
    )
    .await;
    runs.insert(record.clone());
    match &record.error {
        Some(error) if error.code != "cancelled" => {
            let mut details = error.details.clone().unwrap_or_else(|| json!({}));
            if let Some(obj) = details.as_object_mut() {
                obj.insert("run_id".into(), json!(record.run_id));
            }
            let code = match error.code.as_str() {
                "transport" => dispatcher_core::action::ErrorCode::Transport,
                _ => dispatcher_core::action::ErrorCode::Failed,
            };
            Err(ActionError::new(code, error.message.clone()).with_details(details))
        }
        Some(_) => Err(ActionError::cancelled("the run was cancelled")
            .with_details(json!({ "run_id": record.run_id }))),
        None => Ok(record),
    }
}

// ---------------------------------------------------------------- prompt.compare

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptCompareInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<Prompt>,
    /// `[provider:]model` strings, 1 to 8 (all run at once).
    #[schemars(length(min = 1, max = 8))]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<PromptParams>,
    /// Group id chosen by the client (events carry it as `group`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompareOutput {
    pub group_id: String,
    /// One per model, in the order given. Failed runs have `ok: false`.
    pub runs: Vec<RunRecord>,
}

/// `prompt.compare`.
#[derive(Debug, Clone, Copy)]
pub struct PromptCompareAction;

impl Action for PromptCompareAction {
    const ID: &'static str = "prompt.compare";
    const TITLE: &'static str = "Compare Models";
    const DESCRIPTION: &'static str = "Runs the same prompt on several models at once and returns the runs side by side (text, tokens, latency, stop reason, tool calls). A model that fails is a run with ok: false, not an error.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = PromptCompareInput;
    type Output = CompareOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptCompareInput,
    ) -> BoxFuture<'static, Result<CompareOutput, ActionError>> {
        async move { compare(cx, input).await }.boxed()
    }
}

async fn compare(
    cx: ActionContext,
    input: PromptCompareInput,
) -> Result<CompareOutput, ActionError> {
    check_client_id("group_id", &input.group_id)?;
    if input.models.is_empty() || input.models.len() > MAX_COMPARE_MODELS {
        return Err(ActionError::invalid_input(format!(
            "models must list 1 to {MAX_COMPARE_MODELS} models"
        )));
    }
    let runtime = cx.service::<AiRuntime>()?;
    let runs = cx.service::<AiRuns>()?;
    let config = load_config(&runtime)?;
    let source = Source::load(
        &cx,
        input.workspace.as_deref(),
        input.id.as_deref(),
        input.prompt.clone(),
        input.env.clone(),
    )?;
    let mut prompt = source.prompt.clone();
    if let Some(params) = &input.params {
        prompt.params = prompt.params.overlay(params);
    }
    let actions = action_specs(&runtime, &prompt).await?;
    let store = secrets(&cx);
    let group = input.group_id.clone().unwrap_or_else(time_ordered_id);
    // Prepare every model first: bad input fails the whole compare.
    let mut prepared = Vec::new();
    for model in &input.models {
        prepared.push(source.prepare(
            &prompt,
            PrepareInput {
                run_id: time_ordered_id(),
                group: Some(group.clone()),
                prompt_id: source.prompt_id.clone(),
                workspace_id: source.workspace_id(),
                vars: input.vars.clone(),
                model: Some(model.clone()),
                provider: None,
            },
            &*store,
            &config,
            &actions,
        )?);
    }
    let emit = emitter(&cx);
    let backend = runtime.backend.get().cloned();
    let records = future::join_all(prepared.into_iter().map(|run| {
        let provider = provider_for(&runtime, run.kind, &config, &store);
        runner::execute(
            run,
            provider,
            backend.clone(),
            Arc::clone(&emit),
            cx.cancellation().clone(),
        )
    }))
    .await;
    for record in &records {
        runs.insert(record.clone());
    }
    if cx.is_cancelled() {
        return Err(ActionError::cancelled("the comparison was cancelled"));
    }
    Ok(CompareOutput {
        group_id: group,
        runs: records,
    })
}

// ---------------------------------------------------------------- run history

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptRunsInput {
    /// Only runs of this prompt id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Only runs of this compare or eval group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// At most this many (default 50).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 200))]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PromptRunsOutput {
    /// Newest first.
    pub runs: Vec<RunSummary>,
}

/// `prompt.runs`.
#[derive(Debug, Clone, Copy)]
pub struct PromptRunsAction;

impl Action for PromptRunsAction {
    const ID: &'static str = "prompt.runs";
    const TITLE: &'static str = "List Prompt Runs";
    const DESCRIPTION: &'static str = "Lists recent prompt runs (kept in memory, newest first): model, stop reason, tokens, latency and an answer preview. prompt.result returns one in full.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = PromptRunsInput;
    type Output = PromptRunsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptRunsInput,
    ) -> BoxFuture<'static, Result<PromptRunsOutput, ActionError>> {
        async move {
            let runs = cx.service::<AiRuns>()?;
            Ok(PromptRunsOutput {
                runs: runs.list(
                    input.prompt.as_deref(),
                    input.group.as_deref(),
                    input.limit.unwrap_or(50),
                ),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptResultInput {
    pub run_id: String,
}

/// `prompt.result`.
#[derive(Debug, Clone, Copy)]
pub struct PromptResultAction;

impl Action for PromptResultAction {
    const ID: &'static str = "prompt.result";
    const TITLE: &'static str = "Show Prompt Run";
    const DESCRIPTION: &'static str = "Returns one recorded prompt run in full: request bodies, responses, usage, timings and tool calls.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = PromptResultInput;
    type Output = RunRecord;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptResultInput,
    ) -> BoxFuture<'static, Result<RunRecord, ActionError>> {
        async move {
            cx.service::<AiRuns>()?.get(&input.run_id).ok_or_else(|| {
                ActionError::not_found(format!("no run {} (runs are kept in memory)", input.run_id))
            })
        }
        .boxed()
    }
}

// ---------------------------------------------------------------- evals

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvalListEntry {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub cases: usize,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvalListOutput {
    pub workspace_id: String,
    pub evals: Vec<EvalListEntry>,
    pub diagnostics: Vec<FileDiagnostic>,
}

/// `eval.list`.
#[derive(Debug, Clone, Copy)]
pub struct EvalListAction;

impl Action for EvalListAction {
    const ID: &'static str = "eval.list";
    const TITLE: &'static str = "List Evals";
    const DESCRIPTION: &'static str = "Lists the eval files under evals/ (id, name, prompt, case count, models) and any files that don't parse.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = WorkspaceInput;
    type Output = EvalListOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: WorkspaceInput,
    ) -> BoxFuture<'static, Result<EvalListOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let ws = handle.read();
            let (items, diagnostics) = files::list::<Eval>(&**ws.store(), Kind::Eval)?;
            Ok(EvalListOutput {
                workspace_id: handle.id().to_owned(),
                evals: items
                    .into_iter()
                    .map(|(id, e)| EvalListEntry {
                        name: if e.name.is_empty() {
                            id.file_stem().to_owned()
                        } else {
                            e.name.clone()
                        },
                        id: id.to_string(),
                        prompt: e.prompt,
                        cases: e.cases.len(),
                        models: e.models,
                    })
                    .collect(),
                diagnostics,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct EvalOutput {
    pub id: String,
    pub eval: Eval,
    pub revision: Revision,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<FileDiagnostic>,
}

/// `eval.get`.
#[derive(Debug, Clone, Copy)]
pub struct EvalGetAction;

impl Action for EvalGetAction {
    const ID: &'static str = "eval.get";
    const TITLE: &'static str = "Get Eval";
    const DESCRIPTION: &'static str =
        "Reads an eval file: its prompt, models, cases and assertions.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = PromptIdInput;
    type Output = EvalOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: PromptIdInput,
    ) -> BoxFuture<'static, Result<EvalOutput, ActionError>> {
        async move {
            let handle = files::resolve(&cx, input.workspace.as_deref())?;
            let id = files::parse_id(Kind::Eval, &input.id)?;
            let ws = handle.read();
            let (eval, revision, diagnostics) =
                files::read::<Eval>(&**ws.store(), Kind::Eval, &id)?;
            Ok(EvalOutput {
                id: id.to_string(),
                eval,
                revision,
                diagnostics,
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvalRunInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Eval id: the path under evals/ without .toml.
    pub id: String,
    /// Overrides the eval's models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 16))]
    pub concurrency: Option<u32>,
    /// Id chosen by the client (events carry it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_run_id: Option<String>,
}

/// `eval.run`.
#[derive(Debug, Clone, Copy)]
pub struct EvalRunAction;

impl Action for EvalRunAction {
    const ID: &'static str = "eval.run";
    const TITLE: &'static str = "Run Eval";
    const DESCRIPTION: &'static str = "Runs an eval: its prompt on every case (and model), then checks the assertions (contains, regex, json_schema, tool_called, llm_judge, ...). Returns per-case pass/fail and a summary whose `ok` says whether the pass rate met the threshold. Best run as a job.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = EvalRunInput;
    type Output = EvalResult;

    fn run(
        &self,
        cx: ActionContext,
        input: EvalRunInput,
    ) -> BoxFuture<'static, Result<EvalResult, ActionError>> {
        async move { run_eval(cx, input).await }.boxed()
    }
}

struct CaseJob {
    index: usize,
    case: String,
    model: String,
    run: PreparedRun,
    assertions: Vec<Assertion>,
}

async fn run_eval(cx: ActionContext, input: EvalRunInput) -> Result<EvalResult, ActionError> {
    check_client_id("eval_run_id", &input.eval_run_id)?;
    let runtime = cx.service::<AiRuntime>()?;
    let runs = cx.service::<AiRuns>()?;
    let config = load_config(&runtime)?;
    let handle = files::resolve(&cx, input.workspace.as_deref())?;
    let eval_id = files::parse_id(Kind::Eval, &input.id)?;
    let (eval, _, _) = {
        let ws = handle.read();
        files::read::<Eval>(&**ws.store(), Kind::Eval, &eval_id)?
    };
    if eval.cases.is_empty() {
        return Err(ActionError::invalid_input(format!(
            "eval {eval_id} has no [[cases]]"
        )));
    }
    let source = Source::load(
        &cx,
        Some(handle.id()),
        Some(&eval.prompt),
        None,
        input.env.clone(),
    )
    .map_err(|e| {
        if e.code == dispatcher_core::action::ErrorCode::NotFound {
            ActionError::invalid_input(format!(
                "eval {eval_id} uses prompt {:?}, which doesn't exist",
                eval.prompt
            ))
        } else {
            e
        }
    })?;
    let prompt = source.prompt.clone();
    let models: Vec<Option<String>> = if !input.models.is_empty() {
        input.models.iter().cloned().map(Some).collect()
    } else if !eval.models.is_empty() {
        eval.models.iter().cloned().map(Some).collect()
    } else {
        vec![None]
    };
    let actions = action_specs(&runtime, &prompt).await?;
    let store = secrets(&cx);
    let eval_run_id = input.eval_run_id.clone().unwrap_or_else(time_ordered_id);

    // Prepare every case × model first: bad input (missing variables) fails
    // the whole eval before any model call.
    let mut jobs = Vec::new();
    for (ci, case) in eval.cases.iter().enumerate() {
        let case_name = case
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("case-{}", ci + 1));
        for model in &models {
            let run = source
                .prepare(
                    &prompt,
                    PrepareInput {
                        run_id: time_ordered_id(),
                        group: Some(eval_run_id.clone()),
                        prompt_id: source.prompt_id.clone(),
                        workspace_id: source.workspace_id(),
                        vars: case.vars.clone(),
                        model: model.clone(),
                        provider: None,
                    },
                    &*store,
                    &config,
                    &actions,
                )
                .map_err(|e| {
                    let message = format!("case {case_name}: {}", e.message);
                    ActionError::new(e.code, message).with_details(e.details.unwrap_or_default())
                })?;
            let mut assertions = eval.assertions.clone();
            assertions.extend(case.assertions.iter().cloned());
            jobs.push(CaseJob {
                index: jobs.len(),
                case: case_name.clone(),
                model: run.model.clone(),
                run,
                assertions,
            });
        }
    }

    let judge_default = eval.judge_model.clone().or_else(|| prompt.model.clone());
    let concurrency = input
        .concurrency
        .or(eval.concurrency)
        .unwrap_or(DEFAULT_EVAL_CONCURRENCY)
        .clamp(1, MAX_EVAL_CONCURRENCY) as usize;
    let total = jobs.len();
    let started_ms = now_ms();
    let started = Instant::now();
    let emit = emitter(&cx);
    let backend = runtime.backend.get().cloned();
    let model_names: Vec<String> = {
        let mut names: Vec<String> = Vec::new();
        for job in &jobs {
            if !names.contains(&job.model) {
                names.push(job.model.clone());
            }
        }
        names
    };

    let done = std::sync::atomic::AtomicUsize::new(0);
    let mut results: Vec<(usize, CaseResult, Usage)> = stream::iter(jobs)
        .map(|job| {
            let runtime = Arc::clone(&runtime);
            let config = config.clone();
            let store = Arc::clone(&store);
            let backend = backend.clone();
            let emit = Arc::clone(&emit);
            let runs = Arc::clone(&runs);
            let judge_default = judge_default.clone();
            let cx = &cx;
            let done = &done;
            let eval_run_id = eval_run_id.clone();
            async move {
                let provider = provider_for(&runtime, job.run.kind, &config, &store);
                let record = runner::execute(
                    job.run,
                    provider,
                    backend,
                    Arc::clone(&emit),
                    cx.cancellation().clone(),
                )
                .await;
                runs.insert(record.clone());
                let (result, judge_usage) = grade_case(
                    &runtime,
                    &config,
                    &store,
                    &job.case,
                    &job.model,
                    &record,
                    &job.assertions,
                    judge_default.as_deref(),
                )
                .await;
                emit(Event::EvalCaseFinished {
                    eval_run_id,
                    case: result.case.clone(),
                    model: result.model.clone(),
                    passed: result.passed,
                });
                let finished = done.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                cx.progress(ProgressUpdate {
                    message: Some(format!("{finished}/{total} cases")),
                    fraction: Some(finished as f32 / total.max(1) as f32),
                });
                (job.index, result, judge_usage)
            }
        })
        .buffer_unordered(concurrency)
        .collect()
        .await;
    if cx.is_cancelled() {
        return Err(ActionError::cancelled("the eval was cancelled"));
    }
    results.sort_by_key(|(i, _, _)| *i);

    let mut usage = Usage::default();
    let (mut passed, mut failed, mut errored) = (0, 0, 0);
    let mut out = Vec::with_capacity(results.len());
    for (_, result, judge_usage) in results {
        usage.add(&result.usage);
        usage.add(&judge_usage);
        if result.passed {
            passed += 1;
        } else if result.error.is_some() {
            errored += 1;
        } else {
            failed += 1;
        }
        out.push(result);
    }
    let pass_rate = if total == 0 {
        0.0
    } else {
        passed as f64 / total as f64
    };
    let threshold = eval.threshold.unwrap_or(1.0).clamp(0.0, 1.0);
    let result = EvalResult {
        eval_run_id,
        eval_id: eval_id.to_string(),
        prompt_id: eval.prompt.clone(),
        workspace_id: handle.id().to_owned(),
        started_ms,
        models: model_names,
        summary: EvalSummary {
            total,
            passed,
            failed,
            errored,
            pass_rate,
            threshold,
            ok: pass_rate + f64::EPSILON >= threshold,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            usage,
        },
        results: out,
    };
    runs.insert_eval(result.clone());
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn grade_case(
    runtime: &AiRuntime,
    config: &AgentConfig,
    store: &Arc<dyn SecretStore>,
    case: &str,
    model: &str,
    record: &RunRecord,
    assertions: &[Assertion],
    judge_default: Option<&str>,
) -> (CaseResult, Usage) {
    let text: String = record.text.chars().take(4000).collect();
    let mut result = CaseResult {
        case: case.to_owned(),
        model: model.to_owned(),
        passed: false,
        run_id: Some(record.run_id.clone()),
        error: record.error.clone(),
        latency_ms: record.latency_ms,
        usage: record.usage,
        text,
        assertions: Vec::new(),
    };
    let mut judge_usage = Usage::default();
    if !record.ok {
        return (result, judge_usage);
    }
    for assertion in assertions {
        let checked = match grade::check(assertion, record) {
            Some(r) => r,
            None => {
                let Assertion::LlmJudge {
                    rubric,
                    model: judge_model,
                } = assertion
                else {
                    continue;
                };
                let spec = judge_model.as_deref().or(judge_default).or(Some(model));
                match runner::resolve_model(spec, None, config) {
                    Ok((kind, judge)) => {
                        let provider = provider_for(runtime, kind, config, store);
                        let (r, u) = grade::judge(provider, &judge, rubric, &record.text).await;
                        judge_usage.add(&u);
                        r
                    }
                    Err(e) => AssertionResult {
                        kind: "llm_judge".into(),
                        passed: false,
                        message: Some(e.message),
                    },
                }
            }
        };
        result.assertions.push(checked);
    }
    result.passed = result.assertions.iter().all(|a| a.passed);
    (result, judge_usage)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvalResultInput {
    pub eval_run_id: String,
}

/// `eval.result`.
#[derive(Debug, Clone, Copy)]
pub struct EvalResultAction;

impl Action for EvalResultAction {
    const ID: &'static str = "eval.result";
    const TITLE: &'static str = "Show Eval Result";
    const DESCRIPTION: &'static str =
        "Returns a finished eval run (kept in memory): per-case results and the summary.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = EvalResultInput;
    type Output = EvalResult;

    fn run(
        &self,
        cx: ActionContext,
        input: EvalResultInput,
    ) -> BoxFuture<'static, Result<EvalResult, ActionError>> {
        async move {
            cx.service::<AiRuns>()?
                .get_eval(&input.eval_run_id)
                .ok_or_else(|| {
                    ActionError::not_found(format!(
                        "no eval run {} (results are kept in memory)",
                        input.eval_run_id
                    ))
                })
        }
        .boxed()
    }
}
