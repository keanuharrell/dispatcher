//! Dispatcher's AI module (ARCHITECTURE.md §8d): prompt files, recorded
//! runs, model comparison and evals.
//!
//! - [`model`]: the `prompts/<id>.toml` and `evals/<id>.toml` formats.
//! - [`files`]: reading and writing them through the workspace store.
//! - [`runner`]: rendering a prompt and running it on a provider, with tool
//!   calls answered by canned results or Dispatcher actions.
//! - [`grade`]: eval assertions.
//! - [`record`]: run records and the in-memory [`AiRuns`] store.
//! - The `prompt.*` and `eval.*` actions, installed with [`register`]; then
//!   [`bind`] once the registry is built (for tools bound to actions).
//!
//! Providers and credentials are the built-in agent's
//! ([`dispatcher_agent::ProviderFactory`]), configured from the same
//! `agent.toml`.

mod actions;
pub mod files;
pub mod grade;
pub mod model;
pub mod record;
pub mod runner;

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use dispatcher_agent::{AgentOptions, EnvLookup, ProviderFactory, WeakRegistryBackend};
use dispatcher_core::action::{Registry, RegistryBuilder, RegistryError, Spawner};
use dispatcher_protocol::Backend;

pub use actions::{
    CompareOutput, EvalGetAction, EvalListAction, EvalResultAction, EvalRunAction, EvalRunInput,
    PromptCompareAction, PromptCompareInput, PromptCreateAction, PromptDeleteAction,
    PromptGetAction, PromptListAction, PromptResultAction, PromptRunAction, PromptRunInput,
    PromptRunsAction, PromptUpdateAction,
};
pub use record::{AiRuns, EvalResult, RunRecord};

/// Where the AI module reads its defaults and credentials from.
#[derive(Debug, Clone)]
pub struct AiOptions {
    /// The agent's `agent.toml` (provider, models, effort, base URLs).
    pub config_path: PathBuf,
    /// Environment lookups for credentials. Tests pass a fixed map.
    pub env: EnvLookup,
}

impl Default for AiOptions {
    fn default() -> Self {
        let agent = AgentOptions::default();
        Self {
            config_path: agent.config_path,
            env: agent.env,
        }
    }
}

/// The module's shared state, a registry service.
pub struct AiRuntime {
    options: AiOptions,
    providers: ProviderFactory,
    backend: OnceLock<Arc<dyn Backend>>,
}

impl fmt::Debug for AiRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AiRuntime")
            .field("options", &self.options)
            .field("bound", &self.backend.get().is_some())
            .finish_non_exhaustive()
    }
}

impl AiRuntime {
    pub fn new(options: AiOptions) -> Self {
        Self {
            providers: ProviderFactory::new(options.env.clone()),
            options,
            backend: OnceLock::new(),
        }
    }

    pub fn options(&self) -> &AiOptions {
        &self.options
    }

    /// The provider factory (tests can set an override provider on it).
    pub fn providers(&self) -> &ProviderFactory {
        &self.providers
    }

    /// Sets the backend action-bound tools run through. Only the first call
    /// counts.
    pub fn set_backend(&self, backend: Arc<dyn Backend>) {
        let _ = self.backend.set(backend);
    }
}

/// Registers the `prompt.*` and `eval.*` actions with the default options.
pub fn register(builder: &mut RegistryBuilder) -> Result<(), RegistryError> {
    register_with(builder, AiOptions::default())
}

/// Registers the actions and installs the [`AiRuntime`] and [`AiRuns`]
/// services. Call [`bind`] after building the registry.
pub fn register_with(
    builder: &mut RegistryBuilder,
    options: AiOptions,
) -> Result<(), RegistryError> {
    builder.insert_service(AiRuntime::new(options));
    builder.insert_service(AiRuns::new());
    builder
        .register(PromptListAction)?
        .register(PromptGetAction)?
        .register(PromptCreateAction)?
        .register(PromptUpdateAction)?
        .register(PromptDeleteAction)?
        .register(PromptRunAction)?
        .register(PromptCompareAction)?
        .register(PromptRunsAction)?
        .register(PromptResultAction)?
        .register(EvalListAction)?
        .register(EvalGetAction)?
        .register(EvalRunAction)?
        .register(EvalResultAction)?;
    Ok(())
}

/// Gives action-bound tools their backend: `registry` itself, held weakly.
/// Does nothing if the module wasn't registered.
pub fn bind(registry: &Arc<Registry>, spawner: Arc<dyn Spawner>) {
    if let Some(runtime) = registry.services().get::<AiRuntime>() {
        runtime.set_backend(Arc::new(WeakRegistryBackend::new(registry, spawner)));
    }
}
