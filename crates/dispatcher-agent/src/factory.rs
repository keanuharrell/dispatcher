//! [`ProviderFactory`]: builds providers from `agent.toml` and the host's
//! secret store. Shared by the agent and the AI module (`dispatcher-ai`).

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock};

use dispatcher_core::secrets::SecretStore;

use crate::config::{AgentConfig, ProviderKind};
use crate::credentials::{CredentialKind, CredentialResolver, EnvLookup};
use crate::provider::{
    AnthropicOptions, AnthropicProvider, OpenAiCompatOptions, OpenAiCompatProvider, Provider,
};

/// Builds [`Provider`]s. Keeps one [`CredentialResolver`] per provider, so a
/// cached credential (an `ant` token) survives across runs.
pub struct ProviderFactory {
    env: EnvLookup,
    credentials: Mutex<HashMap<&'static str, Arc<CredentialResolver>>>,
    /// Test hook: every `build` returns this provider.
    override_provider: OnceLock<Arc<dyn Provider>>,
}

impl fmt::Debug for ProviderFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderFactory")
            .field("env", &self.env)
            .field("overridden", &self.override_provider.get().is_some())
            .finish_non_exhaustive()
    }
}

impl ProviderFactory {
    /// A factory reading credentials from the secret store passed to
    /// [`build`](Self::build), then from `env`.
    pub fn new(env: EnvLookup) -> Self {
        Self {
            env,
            credentials: Mutex::new(HashMap::new()),
            override_provider: OnceLock::new(),
        }
    }

    /// The environment lookups credentials come from.
    pub fn env(&self) -> &EnvLookup {
        &self.env
    }

    /// Makes every [`build`](Self::build) return `provider` (tests,
    /// embedders with their own provider). Only the first call counts.
    pub fn set_override(&self, provider: Arc<dyn Provider>) {
        let _ = self.override_provider.set(provider);
    }

    /// The provider for `kind`, configured from `config` (base URL,
    /// fallbacks, thinking display, eager input streaming).
    pub fn build(
        &self,
        kind: ProviderKind,
        config: &AgentConfig,
        store: Option<Arc<dyn SecretStore>>,
    ) -> Arc<dyn Provider> {
        if let Some(provider) = self.override_provider.get() {
            return Arc::clone(provider);
        }
        match kind {
            ProviderKind::Anthropic => {
                let creds = self.resolver("anthropic", || {
                    CredentialResolver::new(CredentialKind::Anthropic, store, self.env.clone())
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
                let creds = self.resolver(key, || {
                    CredentialResolver::new(CredentialKind::OpenAi, store, self.env.clone())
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
