//! The `agent.*` actions.

use dispatcher_core::action::ActionContextExt;
use std::sync::Arc;

use dispatcher_core::action::{Action, ActionContext, ActionError, SideEffect};
use dispatcher_core::events::{Event, EventBus};
use dispatcher_core::secrets::SecretStore;
use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::AgentRuntime;
use crate::agent::{self, EventSink, RunOptions};
use crate::config::{self, AgentConfig, ConfigPatch, ProviderKind};
use crate::credentials::{CredentialKind, CredentialResolver};
use crate::provider::{
    AnthropicOptions, AnthropicProvider, OpenAiCompatOptions, OpenAiCompatProvider, Provider, Usage,
};
use crate::session::{SessionError, SessionStore, SessionSummary, SessionView};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentRunInput {
    /// Continue this session; omit to start a new one. An unknown id starts
    /// a new session with that id.
    #[serde(default)]
    pub session: Option<String>,
    /// The user's message.
    pub prompt: String,
    /// Default: the session's provider, else the configured one.
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    /// Default: the configured model of the provider.
    #[serde(default)]
    pub model: Option<String>,
    /// `low` | `medium` | `high` | `xhigh` | `max`. Default: the configured
    /// effort (Anthropic) or none (OpenAI-compatible).
    #[serde(default)]
    pub effort: Option<String>,
    /// Workspace id or path to focus on; passed to the model as a hint.
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentRunOutput {
    pub session: String,
    /// The last answer text.
    pub final_text: String,
    /// Tool calls made during this run.
    pub tool_calls: u32,
    /// Tokens used by this run.
    pub usage: Usage,
    /// `end_turn`, `refusal`, `max_tokens`, `max_iterations`, `cancelled`, ...
    pub stop_reason: String,
}

/// `agent.run`.
#[derive(Debug, Clone, Copy)]
pub struct AgentRunAction;

impl Action for AgentRunAction {
    const ID: &'static str = "agent.run";
    const TITLE: &'static str = "Ask the Agent";
    const DESCRIPTION: &'static str = "Runs the built-in agent on a prompt. It calls Dispatcher actions as tools (write and network actions wait for approval) and streams AgentDelta, AgentThinking, AgentToolCall, AgentToolResult and AgentFinished events. Pass `session` to continue a conversation.";
    const SIDE_EFFECT: SideEffect = SideEffect::External;
    const LONG_RUNNING: bool = true;
    type Input = AgentRunInput;
    type Output = AgentRunOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: AgentRunInput,
    ) -> BoxFuture<'static, Result<AgentRunOutput, ActionError>> {
        async move { run_agent(cx, input).await }.boxed()
    }
}

async fn run_agent(cx: ActionContext, input: AgentRunInput) -> Result<AgentRunOutput, ActionError> {
    let runtime = cx.service::<AgentRuntime>()?;
    let backend = runtime.backend.get().cloned().ok_or_else(|| {
        ActionError::internal(
            "the agent has no backend: call dispatcher_agent::bind after building the registry",
        )
    })?;
    if input.prompt.trim().is_empty() {
        return Err(ActionError::invalid_input("prompt must not be empty"));
    }
    if let Some(effort) = &input.effort {
        config::validate_effort(effort).map_err(|e| ActionError::invalid_input(e.to_string()))?;
    }
    let config = AgentConfig::load(&runtime.options.config_path)
        .map_err(|e| ActionError::failed(e.to_string()))?;
    let store = SessionStore::new(&runtime.options.sessions_dir);

    let existing_provider = match &input.session {
        Some(id) => match store.load(id) {
            Ok(s) => Some(s.provider().to_owned()),
            Err(SessionError::NotFound(_)) => None,
            Err(e) => return Err(session_error(e)),
        },
        None => None,
    };
    let kind = input
        .provider
        .or_else(|| {
            existing_provider.as_deref().map(|p| match p {
                "openai_compat" => ProviderKind::OpenaiCompat,
                _ => ProviderKind::Anthropic,
            })
        })
        .unwrap_or(config.provider);
    let model = input
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| config.model_for(kind))
        .ok_or_else(|| {
            ActionError::invalid_input(format!(
                "no model configured for {}: pass `model` or set one with agent.configure",
                kind.as_str()
            ))
        })?;
    let effort = match (&input.effort, kind) {
        (Some(e), _) => Some(e.clone()),
        (None, ProviderKind::Anthropic) => Some(config.effort.clone()),
        (None, ProviderKind::OpenaiCompat) => None,
    };

    let provider: Arc<dyn Provider> = match runtime.provider_override.get() {
        Some(p) => Arc::clone(p),
        None => build_provider(&runtime, &cx, kind, &config),
    };
    let mut session = store
        .open_or_create(input.session.as_deref(), provider.id(), &input.prompt)
        .map_err(session_error)?;
    let _active = ActiveGuard::acquire(&runtime, session.id())?;

    let bus = cx.events().clone();
    let emit: EventSink = {
        let bus = bus.clone();
        Arc::new(move |event| bus.emit(event))
    };
    // If the job is cancelled, the registry drops this future: still tell
    // UIs the run ended.
    let mut finished = FinishedGuard {
        bus,
        session: session.id().to_owned(),
        armed: true,
    };
    let options = RunOptions {
        model,
        effort,
        max_iterations: config.max_iterations,
        workspace: input.workspace.clone(),
    };
    let result = agent::run(
        backend,
        provider,
        &mut session,
        &input.prompt,
        &options,
        &emit,
        cx.cancellation(),
    )
    .await;
    finished.armed = false;
    let outcome = result?;
    Ok(AgentRunOutput {
        session: session.id().to_owned(),
        final_text: outcome.final_text,
        tool_calls: outcome.tool_calls,
        usage: outcome.usage,
        stop_reason: outcome.stop_reason,
    })
}

fn build_provider(
    runtime: &Arc<AgentRuntime>,
    cx: &ActionContext,
    kind: ProviderKind,
    config: &AgentConfig,
) -> Arc<dyn Provider> {
    let store: Option<Arc<dyn SecretStore>> = cx
        .services()
        .get::<Arc<dyn SecretStore>>()
        .map(|s| Arc::clone(&*s));
    match kind {
        ProviderKind::Anthropic => {
            let creds = runtime.resolver("anthropic", || {
                CredentialResolver::new(
                    CredentialKind::Anthropic,
                    store.clone(),
                    runtime.options.env.clone(),
                )
            });
            let thinking_display = match config.anthropic.thinking_display.as_str() {
                "omitted" => None,
                other => Some(other.to_owned()),
            };
            Arc::new(AnthropicProvider::new(
                AnthropicOptions {
                    base_url: config.anthropic.base_url.clone(),
                    fallbacks: config.anthropic.fallbacks,
                    thinking_display,
                    eager_input_streaming: config.anthropic.eager_input_streaming,
                    ..AnthropicOptions::default()
                },
                creds,
            ))
        }
        ProviderKind::OpenaiCompat => {
            // Local servers (Ollama, LM Studio) need no key.
            let optional = !config.openai_compat.base_url.contains("api.openai.com");
            let key = if optional {
                "openai_compat_local"
            } else {
                "openai_compat"
            };
            let creds = runtime.resolver(key, || {
                CredentialResolver::new(
                    CredentialKind::OpenAi,
                    store.clone(),
                    runtime.options.env.clone(),
                )
                .optional(optional)
            });
            Arc::new(OpenAiCompatProvider::new(
                OpenAiCompatOptions {
                    base_url: config.openai_compat.base_url.clone(),
                    ..OpenAiCompatOptions::default()
                },
                creds,
            ))
        }
    }
}

impl AgentRuntime {
    fn resolver(
        &self,
        key: &'static str,
        make: impl FnOnce() -> CredentialResolver,
    ) -> Arc<CredentialResolver> {
        match self.credentials.lock() {
            Ok(mut map) => Arc::clone(map.entry(key).or_insert_with(|| Arc::new(make()))),
            Err(_) => Arc::new(make()),
        }
    }
}

/// Marks a session busy for the length of a run.
struct ActiveGuard {
    runtime: Arc<AgentRuntime>,
    session: String,
}

impl ActiveGuard {
    fn acquire(runtime: &Arc<AgentRuntime>, session: &str) -> Result<Self, ActionError> {
        let mut active = runtime
            .active
            .lock()
            .map_err(|_| ActionError::internal("agent state lock poisoned"))?;
        if !active.insert(session.to_owned()) {
            return Err(ActionError::conflict(format!(
                "session {session} already has a run in progress"
            ))
            .with_details(serde_json::json!({ "id": session, "current_revision": null })));
        }
        Ok(Self {
            runtime: Arc::clone(runtime),
            session: session.to_owned(),
        })
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.runtime.active.lock() {
            active.remove(&self.session);
        }
    }
}

struct FinishedGuard {
    bus: EventBus,
    session: String,
    armed: bool,
}

impl Drop for FinishedGuard {
    fn drop(&mut self) {
        if self.armed {
            self.bus.emit(Event::AgentFinished {
                session: self.session.clone(),
                stop_reason: "cancelled".into(),
            });
        }
    }
}

fn session_error(e: SessionError) -> ActionError {
    match e {
        SessionError::InvalidId(_) | SessionError::ProviderMismatch { .. } => {
            ActionError::invalid_input(e.to_string())
        }
        SessionError::NotFound(_) => ActionError::not_found(e.to_string()),
        SessionError::Corrupt { .. } | SessionError::Io(_) => ActionError::failed(e.to_string()),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmptyInput {}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentSessionsOutput {
    /// Most recently updated first.
    pub sessions: Vec<SessionSummary>,
}

/// `agent.sessions`.
#[derive(Debug, Clone, Copy)]
pub struct AgentSessionsAction;

impl Action for AgentSessionsAction {
    const ID: &'static str = "agent.sessions";
    const TITLE: &'static str = "List Agent Sessions";
    const DESCRIPTION: &'static str = "Lists the built-in agent's chat sessions with their title (the first prompt), last update time and token usage.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = EmptyInput;
    type Output = AgentSessionsOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: EmptyInput,
    ) -> BoxFuture<'static, Result<AgentSessionsOutput, ActionError>> {
        async move {
            let runtime = cx.service::<AgentRuntime>()?;
            let store = SessionStore::new(&runtime.options.sessions_dir);
            Ok(AgentSessionsOutput {
                sessions: store.list(),
            })
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentSessionInput {
    pub session: String,
}

/// `agent.session`.
#[derive(Debug, Clone, Copy)]
pub struct AgentSessionAction;

impl Action for AgentSessionAction {
    const ID: &'static str = "agent.session";
    const TITLE: &'static str = "Show Agent Session";
    const DESCRIPTION: &'static str = "Returns one agent session's transcript in a normalized form: user prompts, answers, progress updates, tool calls (redacted) and tool results.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = AgentSessionInput;
    type Output = SessionView;

    fn run(
        &self,
        cx: ActionContext,
        input: AgentSessionInput,
    ) -> BoxFuture<'static, Result<SessionView, ActionError>> {
        async move {
            let runtime = cx.service::<AgentRuntime>()?;
            let store = SessionStore::new(&runtime.options.sessions_dir);
            let session = store.load(&input.session).map_err(session_error)?;
            Ok(session.view())
        }
        .boxed()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentConfigOutput {
    pub config: AgentConfig,
    pub config_path: String,
    pub sessions_dir: String,
}

/// `agent.config`.
#[derive(Debug, Clone, Copy)]
pub struct AgentConfigAction;

impl Action for AgentConfigAction {
    const ID: &'static str = "agent.config";
    const TITLE: &'static str = "Show Agent Settings";
    const DESCRIPTION: &'static str = "Returns the agent's default provider, model, effort and limits (agent.toml). Never includes API keys.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = EmptyInput;
    type Output = AgentConfigOutput;

    fn run(
        &self,
        cx: ActionContext,
        _input: EmptyInput,
    ) -> BoxFuture<'static, Result<AgentConfigOutput, ActionError>> {
        async move {
            let runtime = cx.service::<AgentRuntime>()?;
            let config = AgentConfig::load(&runtime.options.config_path)
                .map_err(|e| ActionError::failed(e.to_string()))?;
            Ok(AgentConfigOutput {
                config,
                config_path: runtime.options.config_path.display().to_string(),
                sessions_dir: runtime.options.sessions_dir.display().to_string(),
            })
        }
        .boxed()
    }
}

/// `agent.configure`.
#[derive(Debug, Clone, Copy)]
pub struct AgentConfigureAction;

impl Action for AgentConfigureAction {
    const ID: &'static str = "agent.configure";
    const TITLE: &'static str = "Change Agent Settings";
    const DESCRIPTION: &'static str = "Changes the agent's defaults in agent.toml (provider, model, effort, max_iterations, base URLs, fallbacks), keeping the file's comments. Fields left out are unchanged.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = ConfigPatch;
    type Output = AgentConfigOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ConfigPatch,
    ) -> BoxFuture<'static, Result<AgentConfigOutput, ActionError>> {
        async move {
            let runtime = cx.service::<AgentRuntime>()?;
            let config =
                config::apply_patch(&runtime.options.config_path, &input).map_err(|e| match e {
                    config::ConfigError::Invalid(_) => ActionError::invalid_input(e.to_string()),
                    _ => ActionError::failed(e.to_string()),
                })?;
            Ok(AgentConfigOutput {
                config,
                config_path: runtime.options.config_path.display().to_string(),
                sessions_dir: runtime.options.sessions_dir.display().to_string(),
            })
        }
        .boxed()
    }
}

// --- agent.credential_status -------------------------------------------------

/// Where a provider's credential comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSourceName {
    /// The keychain entry `dispatcher:providers` / `api-key/<provider>`.
    Keychain,
    /// `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` in the environment of the
    /// process running the action (the daemon, when there is one).
    Environment,
    /// `ant auth login` (Anthropic only).
    AntCli,
    /// Nothing found.
    None,
}

/// One provider's credential, without its value.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProviderCredential {
    pub provider: ProviderKind,
    /// The provider's configured model.
    pub model: Option<String>,
    /// This is the configured default provider.
    pub configured: bool,
    pub source: CredentialSourceName,
    /// For `ant_cli`: whether `ant` was asked for a token (`check_ant`);
    /// otherwise it was only found on PATH.
    #[serde(default)]
    pub verified: bool,
    /// The environment variable the provider reads.
    pub env_var: String,
    /// `secret.set` input that stores this provider's key in the keychain
    /// (`workspace_id`, `environment` and `name`; add `value`).
    pub secret: SecretLocation,
    /// A run with this provider would find a credential (an
    /// OpenAI-compatible server may need none).
    pub ready: bool,
}

/// Input of `agent.credential_status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CredentialStatusInput {
    /// Also run `ant auth print-credentials` to confirm an `ant auth login`
    /// works (it may take a few seconds). Default: only look for `ant` on
    /// PATH.
    #[serde(default)]
    pub check_ant: bool,
}

/// A keychain entry, as `secret.set` / `secret.delete` address it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SecretLocation {
    pub workspace_id: String,
    pub environment: String,
    pub name: String,
}

/// Output of `agent.credential_status`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CredentialStatusOutput {
    /// The configured default provider.
    pub provider: ProviderKind,
    pub providers: Vec<ProviderCredential>,
}

/// `agent.credential_status`.
#[derive(Debug, Clone, Copy)]
pub struct AgentCredentialStatusAction;

impl Action for AgentCredentialStatusAction {
    const ID: &'static str = "agent.credential_status";
    const TITLE: &'static str = "Show Agent Credentials";
    const DESCRIPTION: &'static str = "Where each provider's credential would come from for the built-in agent (keychain, environment, `ant auth login`, or none), checked in the process that runs the agent. Presence only: no key is read, and `ant` is only asked with check_ant. Never includes a value.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = CredentialStatusInput;
    type Output = CredentialStatusOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: CredentialStatusInput,
    ) -> BoxFuture<'static, Result<CredentialStatusOutput, ActionError>> {
        async move {
            let runtime = cx.service::<AgentRuntime>()?;
            let store = cx
                .service::<Arc<dyn SecretStore>>()
                .ok()
                .map(|s| Arc::clone(&*s));
            let config = AgentConfig::load(&runtime.options.config_path)
                .map_err(|e| ActionError::failed(e.to_string()))?;
            let env = runtime.options.env.clone();
            let mut providers = Vec::new();
            for (provider, kind) in [
                (ProviderKind::Anthropic, CredentialKind::Anthropic),
                (ProviderKind::OpenaiCompat, CredentialKind::OpenAi),
            ] {
                let (env_var, name) = match kind {
                    CredentialKind::Anthropic => ("ANTHROPIC_API_KEY", "anthropic"),
                    CredentialKind::OpenAi => ("OPENAI_API_KEY", "openai"),
                };
                // The resolver's order, presence only.
                let in_store = match &store {
                    Some(store) => {
                        let store = Arc::clone(store);
                        let key = crate::credentials::secret_key(name);
                        tokio::task::spawn_blocking(move || store.contains(&key))
                            .await
                            .ok()
                            .and_then(Result::ok)
                            .unwrap_or(false)
                    }
                    None => false,
                };
                let mut verified = false;
                let source = if in_store {
                    CredentialSourceName::Keychain
                } else if env.get(env_var).is_some() {
                    CredentialSourceName::Environment
                } else if kind == CredentialKind::Anthropic
                    && let Some(ant) = crate::credentials::find_on_path(&env, "ant")
                {
                    if input.check_ant {
                        verified = true;
                        match crate::credentials::ant_access_token(
                            &ant,
                            std::time::Duration::from_secs(10),
                        )
                        .await
                        {
                            Ok(_) => CredentialSourceName::AntCli,
                            Err(_) => CredentialSourceName::None,
                        }
                    } else {
                        CredentialSourceName::AntCli
                    }
                } else {
                    CredentialSourceName::None
                };
                providers.push(ProviderCredential {
                    provider,
                    model: config.model_for(provider),
                    configured: config.provider == provider,
                    source,
                    verified,
                    env_var: env_var.to_owned(),
                    secret: SecretLocation {
                        workspace_id: "providers".to_owned(),
                        environment: "api-key".to_owned(),
                        name: name.to_owned(),
                    },
                    ready: source != CredentialSourceName::None
                        || provider == ProviderKind::OpenaiCompat,
                });
            }
            Ok(CredentialStatusOutput {
                provider: config.provider,
                providers,
            })
        }
        .boxed()
    }
}
