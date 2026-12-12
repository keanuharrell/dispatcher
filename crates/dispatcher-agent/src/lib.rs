//! Dispatcher's built-in agent (ARCHITECTURE.md §8b).
//!
//! - [`provider`]: the streaming [`Provider`](provider::Provider) trait, with
//!   Anthropic (Messages API) and OpenAI-compatible implementations.
//! - [`credentials`]: keychain, environment, then `ant auth`.
//! - [`agent`]: the tool loop over a [`Backend`](dispatcher_protocol::Backend).
//! - [`session`]: JSONL transcripts.
//! - The `agent.*` actions, installed with [`register`] (and, once the
//!   registry is built, [`bind`], which hands the agent the registry it runs
//!   tools through).
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use dispatcher_core::action::{Registry, Spawner};
//! # fn spawner() -> Arc<dyn Spawner> { unimplemented!() }
//! let mut builder = Registry::builder();
//! dispatcher_core::actions::register(&mut builder)?;
//! dispatcher_agent::register(&mut builder)?;
//! let registry = builder.build();
//! dispatcher_agent::bind(&registry, spawner());
//! # Ok::<_, dispatcher_core::action::RegistryError>(())
//! ```

mod actions;
pub mod agent;
mod backend;
pub mod config;
pub mod credentials;
pub mod provider;
pub mod session;
pub mod tools;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use dispatcher_core::action::{Registry, RegistryBuilder, RegistryError, Spawner};
use dispatcher_protocol::Backend;

pub use actions::{
    AgentConfigAction, AgentConfigOutput, AgentConfigureAction, AgentCredentialStatusAction,
    AgentRunAction, AgentRunInput, AgentRunOutput, AgentSessionAction, AgentSessionInput,
    AgentSessionsAction, AgentSessionsOutput, CredentialSourceName, CredentialStatusOutput,
    ProviderCredential,
};
pub use backend::WeakRegistryBackend;
pub use credentials::EnvLookup;

/// Where the agent keeps its files, and what it reads credentials from.
#[derive(Debug, Clone)]
pub struct AgentOptions {
    /// `<state dir>/dispatcher/agent/sessions`.
    pub sessions_dir: PathBuf,
    /// `<config dir>/dispatcher/agent.toml`.
    pub config_path: PathBuf,
    /// Environment lookups for credentials (`ANTHROPIC_API_KEY`, `PATH` for
    /// `ant`). Tests pass a fixed map.
    pub env: EnvLookup,
}

impl Default for AgentOptions {
    fn default() -> Self {
        let fallback = || {
            dirs::home_dir()
                .map(|h| h.join(".dispatcher"))
                .unwrap_or_else(std::env::temp_dir)
        };
        let state = dirs::state_dir()
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(fallback);
        let config = dirs::config_dir().unwrap_or_else(fallback);
        Self {
            sessions_dir: state.join("dispatcher").join("agent").join("sessions"),
            config_path: config.join("dispatcher").join("agent.toml"),
            env: EnvLookup::Process,
        }
    }
}

/// The agent's shared state, installed as a registry service.
pub struct AgentRuntime {
    options: AgentOptions,
    backend: OnceLock<Arc<dyn Backend>>,
    /// Sessions with a run in progress.
    active: Mutex<HashSet<String>>,
    /// Credential resolvers by provider, so cached tokens survive runs.
    credentials: Mutex<HashMap<&'static str, Arc<credentials::CredentialResolver>>>,
    /// Test hook: use this provider instead of building one from the config.
    provider_override: OnceLock<Arc<dyn provider::Provider>>,
}

impl fmt::Debug for AgentRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentRuntime")
            .field("options", &self.options)
            .field("bound", &self.backend.get().is_some())
            .finish_non_exhaustive()
    }
}

impl AgentRuntime {
    pub fn new(options: AgentOptions) -> Self {
        Self {
            options,
            backend: OnceLock::new(),
            active: Mutex::new(HashSet::new()),
            credentials: Mutex::new(HashMap::new()),
            provider_override: OnceLock::new(),
        }
    }

    pub fn options(&self) -> &AgentOptions {
        &self.options
    }

    /// Sets the backend tools run through. Only the first call counts.
    pub fn set_backend(&self, backend: Arc<dyn Backend>) {
        let _ = self.backend.set(backend);
    }

    /// Uses `provider` for every run instead of building one from the config
    /// (tests, embedders with their own provider). Only the first call
    /// counts.
    pub fn set_provider(&self, provider: Arc<dyn provider::Provider>) {
        let _ = self.provider_override.set(provider);
    }
}

/// Registers the `agent.*` actions with the default [`AgentOptions`].
pub fn register(builder: &mut RegistryBuilder) -> Result<(), RegistryError> {
    register_with(builder, AgentOptions::default())
}

/// Registers the `agent.*` actions and installs the [`AgentRuntime`]
/// service. Call [`bind`] after building the registry.
pub fn register_with(
    builder: &mut RegistryBuilder,
    options: AgentOptions,
) -> Result<(), RegistryError> {
    builder.insert_service(AgentRuntime::new(options));
    builder.register(AgentRunAction)?;
    builder.register(AgentSessionsAction)?;
    builder.register(AgentSessionAction)?;
    builder.register(AgentConfigAction)?;
    builder.register(AgentConfigureAction)?;
    builder.register(actions::AgentCredentialStatusAction)?;
    Ok(())
}

/// Gives the agent its backend: `registry` itself, held weakly (the registry
/// owns the runtime service, so a strong handle would leak it). Does nothing
/// if the agent wasn't registered.
pub fn bind(registry: &Arc<Registry>, spawner: Arc<dyn Spawner>) {
    if let Some(runtime) = registry.services().get::<AgentRuntime>() {
        runtime.set_backend(Arc::new(WeakRegistryBackend::new(registry, spawner)));
    }
}
