//! `<config dir>/dispatcher/agent.toml`: the agent's defaults.
//!
//! ```toml
//! provider = "anthropic"          # or "openai_compat"
//! effort = "medium"               # low | medium | high | xhigh | max
//! max_iterations = 50
//!
//! [anthropic]
//! model = "claude-opus-5-5"
//! base_url = "https://api.anthropic.com"
//! fallbacks = true                # server-side refusal fallbacks
//! thinking_display = "updates"    # progress updates between tool calls; "omitted" turns them off
//! eager_input_streaming = true
//!
//! [openai_compat]
//! model = "llama3.2"
//! base_url = "http://localhost:11434/v1"   # Ollama; no key needed
//! ```
//!
//! No secrets live here: keys come from the keychain or the environment.

use std::fs;
use std::io;
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::provider::{anthropic, openai};

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const DEFAULT_MAX_ITERATIONS: u32 = 50;

/// Which provider runs the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Anthropic,
    OpenaiCompat,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenaiCompat => "openai_compat",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct AnthropicConfig {
    pub model: String,
    pub base_url: String,
    pub fallbacks: bool,
    /// `updates` (default) or `omitted`.
    pub thinking_display: String,
    pub eager_input_streaming: bool,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            model: anthropic::DEFAULT_MODEL.into(),
            base_url: anthropic::DEFAULT_BASE_URL.into(),
            fallbacks: true,
            thinking_display: "updates".into(),
            eager_input_streaming: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct OpenAiCompatConfig {
    /// Required to use this provider (no universal default).
    pub model: Option<String>,
    pub base_url: String,
}

impl Default for OpenAiCompatConfig {
    fn default() -> Self {
        Self {
            model: None,
            base_url: openai::DEFAULT_BASE_URL.into(),
        }
    }
}

/// The agent's defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct AgentConfig {
    pub provider: ProviderKind,
    /// `output_config.effort` for Anthropic. Default `medium`.
    pub effort: String,
    /// Model calls per `agent.run` before it stops (a safety backstop).
    pub max_iterations: u32,
    pub anthropic: AnthropicConfig,
    pub openai_compat: OpenAiCompatConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            provider: ProviderKind::Anthropic,
            effort: "medium".into(),
            max_iterations: DEFAULT_MAX_ITERATIONS,
            anthropic: AnthropicConfig::default(),
            openai_compat: OpenAiCompatConfig::default(),
        }
    }
}

/// Errors loading or saving the config.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read { path: String, source: io::Error },
    #[error("{path} is not valid: {message}")]
    Parse { path: String, message: String },
    #[error("cannot write {path}: {source}")]
    Write { path: String, source: io::Error },
    #[error("{0}")]
    Invalid(String),
}

impl AgentConfig {
    /// Loads `path`; a missing file means the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.display().to_string(),
                    source,
                });
            }
        };
        let doc: toml_edit::DocumentMut =
            text.parse()
                .map_err(|e: toml_edit::TomlError| ConfigError::Parse {
                    path: path.display().to_string(),
                    message: e.to_string(),
                })?;
        let config: Self =
            toml::from_str::<AgentConfig>(&doc.to_string()).map_err(|e| ConfigError::Parse {
                path: path.display().to_string(),
                message: e.to_string(),
            })?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_effort(&self.effort)?;
        if self.max_iterations == 0 {
            return Err(ConfigError::Invalid(
                "max_iterations must be at least 1".into(),
            ));
        }
        if !matches!(
            self.anthropic.thinking_display.as_str(),
            "updates" | "omitted" | "summarized"
        ) {
            return Err(ConfigError::Invalid(format!(
                "anthropic.thinking_display must be updates, summarized or omitted, not {:?}",
                self.anthropic.thinking_display
            )));
        }
        Ok(())
    }

    /// The default model of `provider`, if configured.
    pub fn model_for(&self, provider: ProviderKind) -> Option<String> {
        match provider {
            ProviderKind::Anthropic => Some(self.anthropic.model.clone()),
            ProviderKind::OpenaiCompat => self.openai_compat.model.clone(),
        }
    }
}

pub fn validate_effort(effort: &str) -> Result<(), ConfigError> {
    if EFFORTS.contains(&effort) {
        Ok(())
    } else {
        Err(ConfigError::Invalid(format!(
            "effort must be one of {}, not {effort:?}",
            EFFORTS.join(", ")
        )))
    }
}

/// A partial update of the config file (`agent.configure`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigPatch {
    pub provider: Option<ProviderKind>,
    /// Sets the model of `provider` (or of the configured provider).
    pub model: Option<String>,
    pub effort: Option<String>,
    pub max_iterations: Option<u32>,
    pub anthropic_base_url: Option<String>,
    pub anthropic_fallbacks: Option<bool>,
    pub anthropic_thinking_display: Option<String>,
    pub openai_compat_base_url: Option<String>,
}

/// Applies `patch` to the file at `path`, keeping its comments and key
/// order, and returns the new config.
pub fn apply_patch(path: &Path, patch: &ConfigPatch) -> Result<AgentConfig, ConfigError> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let mut doc: toml_edit::DocumentMut =
        text.parse()
            .map_err(|e: toml_edit::TomlError| ConfigError::Parse {
                path: path.display().to_string(),
                message: e.to_string(),
            })?;
    let current: AgentConfig =
        toml::from_str::<AgentConfig>(&doc.to_string()).map_err(|e| ConfigError::Parse {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
    if let Some(provider) = patch.provider {
        doc["provider"] = toml_edit::value(provider.as_str());
    }
    if let Some(effort) = &patch.effort {
        validate_effort(effort)?;
        doc["effort"] = toml_edit::value(effort.as_str());
    }
    if let Some(n) = patch.max_iterations {
        doc["max_iterations"] = toml_edit::value(i64::from(n));
    }
    let provider = patch.provider.unwrap_or(current.provider);
    let mut set = |table: &str, key: &str, value: toml_edit::Item| {
        if !doc.contains_table(table) {
            doc[table] = toml_edit::table();
        }
        doc[table][key] = value;
    };
    if let Some(model) = &patch.model {
        if model.trim().is_empty() {
            return Err(ConfigError::Invalid("model must not be empty".into()));
        }
        set(provider.as_str(), "model", toml_edit::value(model.as_str()));
    }
    if let Some(url) = &patch.anthropic_base_url {
        set("anthropic", "base_url", toml_edit::value(url.as_str()));
    }
    if let Some(on) = patch.anthropic_fallbacks {
        set("anthropic", "fallbacks", toml_edit::value(on));
    }
    if let Some(display) = &patch.anthropic_thinking_display {
        set(
            "anthropic",
            "thinking_display",
            toml_edit::value(display.as_str()),
        );
    }
    if let Some(url) = &patch.openai_compat_base_url {
        set("openai_compat", "base_url", toml_edit::value(url.as_str()));
    }
    let config: AgentConfig = toml::from_str::<AgentConfig>(&doc.to_string())
        .map_err(|e| ConfigError::Invalid(e.to_string()))?;
    config.validate()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
            path: parent.display().to_string(),
            source,
        })?;
    }
    fs::write(path, doc.to_string()).map_err(|source| ConfigError::Write {
        path: path.display().to_string(),
        source,
    })?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_default() {
        let dir = tempfile::tempdir().unwrap();
        let c = AgentConfig::load(&dir.path().join("agent.toml")).unwrap();
        assert_eq!(c, AgentConfig::default());
        assert_eq!(c.anthropic.model, "claude-opus-5-5");
        assert_eq!(c.effort, "medium");
    }

    #[test]
    fn patch_keeps_comments_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent.toml");
        fs::write(&path, "# mine\neffort = \"high\" # keep\n").unwrap();
        let c = apply_patch(
            &path,
            &ConfigPatch {
                provider: Some(ProviderKind::OpenaiCompat),
                model: Some("llama3.2".into()),
                openai_compat_base_url: Some("http://localhost:11434/v1".into()),
                ..ConfigPatch::default()
            },
        )
        .unwrap();
        assert_eq!(c.provider, ProviderKind::OpenaiCompat);
        assert_eq!(c.openai_compat.model.as_deref(), Some("llama3.2"));
        assert_eq!(c.effort, "high");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine") && text.contains("# keep"), "{text}");
        assert_eq!(AgentConfig::load(&path).unwrap(), c);
        let bad = apply_patch(
            &path,
            &ConfigPatch {
                effort: Some("huge".into()),
                ..ConfigPatch::default()
            },
        );
        assert!(matches!(bad, Err(ConfigError::Invalid(_))));
    }
}
