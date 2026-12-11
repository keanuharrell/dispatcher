//! The prompt and eval file formats (ARCHITECTURE.md §8d).
//!
//! Field order matters for writing: scalars first, then tables, then arrays
//! of tables, so a new file reads top to bottom like the documented layout.

use dispatcher_agent::config::ProviderKind;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `prompts/<id>.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Prompt {
    /// Display name.
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `anthropic` or `openai_compat`. Default: from the model name
    /// (`claude-*` is Anthropic), else agent.toml's provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    /// Model id, optionally prefixed with `anthropic:` or `openai_compat:`.
    /// Default: agent.toml's model for the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// System prompt; may contain {{variables}}.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system: String,
    #[serde(default, skip_serializing_if = "PromptParams::is_empty")]
    pub params: PromptParams,
    /// Default values for {{variables}}.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// The conversation; the last message must be from the user.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<PromptMessage>,
    /// Tools offered to the model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<PromptTool>,
}

/// Model call settings. All optional.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PromptParams {
    /// Output token limit per model call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1))]
    pub max_tokens: Option<u32>,
    /// `low` | `medium` | `high` | `xhigh` | `max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Sampling temperature (OpenAI-compatible providers only; never sent to
    /// Anthropic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Model calls per run when tools answer (default 4, max 20).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 20))]
    pub max_turns: Option<u32>,
}

impl PromptParams {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// `self` with every field set in `other` replaced.
    pub fn overlay(&self, other: &PromptParams) -> PromptParams {
        PromptParams {
            max_tokens: other.max_tokens.or(self.max_tokens),
            effort: other.effort.clone().or_else(|| self.effort.clone()),
            temperature: other.temperature.or(self.temperature),
            max_turns: other.max_turns.or(self.max_turns),
        }
    }
}

/// Who wrote a message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    #[default]
    User,
    Assistant,
}

/// One message of a prompt.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PromptMessage {
    #[serde(default)]
    pub role: Role,
    /// Text; may contain {{variables}}.
    #[serde(default)]
    pub content: String,
}

/// A tool offered to the model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PromptTool {
    /// The tool name the model sees: `[A-Za-z0-9_-]`, 1 to 64 characters.
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// JSON Schema of the input, as JSON text. Default: the bound action's
    /// input schema, else `{"type": "object"}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<String>,
    /// A canned result, as JSON text (may contain {{variables}}). The model
    /// gets it whatever the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
    /// Run this Dispatcher action with the model's input instead (policy and
    /// approvals apply, as for the agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
}

/// `evals/<id>.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Eval {
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The prompt id under prompts/.
    pub prompt: String,
    /// Models to run every case on. Default: the prompt's model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// Model for `llm_judge` assertions without their own. Default: the
    /// prompt's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judge_model: Option<String>,
    /// Cases in flight at once (default 4, max 16).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 16))]
    pub concurrency: Option<u32>,
    /// Pass rate (0 to 1) the eval needs to pass. Default 1.0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0.0, max = 1.0))]
    pub threshold: Option<f64>,
    /// Assertions every case must pass.
    #[serde(default, rename = "assert", skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<Assertion>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cases: Vec<EvalCase>,
}

/// One dataset row.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EvalCase {
    /// Default: `case-<n>` (1-based).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Variables for the prompt.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    #[serde(default, rename = "assert", skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<Assertion>,
}

/// A check on a run's final text (or its tool calls).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Assertion {
    /// The text contains `value`.
    Contains {
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        case_sensitive: Option<bool>,
    },
    /// The text doesn't contain `value`.
    NotContains {
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        case_sensitive: Option<bool>,
    },
    /// The text, trimmed, equals `value`, trimmed.
    Equals {
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        case_sensitive: Option<bool>,
    },
    /// The text matches `pattern` (Rust `regex` syntax).
    Regex { pattern: String },
    /// The text (or its first ```json block) is valid JSON.
    JsonValid,
    /// The text (or its first ```json block) validates against `schema`
    /// (JSON text).
    JsonSchema { schema: String },
    /// The model called tool `name`, with an input containing
    /// `input_contains` (a subset match) if given.
    ToolCalled {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_contains: Option<Value>,
    },
    /// Another model grades the text against `rubric` and must answer PASS.
    LlmJudge {
        rubric: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl Assertion {
    /// The `type` tag.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Contains { .. } => "contains",
            Self::NotContains { .. } => "not_contains",
            Self::Equals { .. } => "equals",
            Self::Regex { .. } => "regex",
            Self::JsonValid => "json_valid",
            Self::JsonSchema { .. } => "json_schema",
            Self::ToolCalled { .. } => "tool_called",
            Self::LlmJudge { .. } => "llm_judge",
        }
    }
}

/// A change to a prompt: every field present replaces the stored one.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `""` removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `null` is not a patch value; to drop the provider, set the model with
    /// a prefix or edit the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<ProviderKind>,
    /// `""` removes it (the default model is used).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<PromptParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vars: Option<IndexMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<PromptMessage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<PromptTool>>,
}

impl PromptPatch {
    /// Applies the patch to `prompt`.
    pub fn apply(&self, prompt: &mut Prompt) {
        if let Some(name) = &self.name {
            prompt.name = name.clone();
        }
        if let Some(description) = &self.description {
            prompt.description = (!description.is_empty()).then(|| description.clone());
        }
        if let Some(provider) = self.provider {
            prompt.provider = Some(provider);
        }
        if let Some(model) = &self.model {
            prompt.model = (!model.trim().is_empty()).then(|| model.clone());
        }
        if let Some(system) = &self.system {
            prompt.system = system.clone();
        }
        if let Some(params) = &self.params {
            prompt.params = params.clone();
        }
        if let Some(vars) = &self.vars {
            prompt.vars = vars.clone();
        }
        if let Some(messages) = &self.messages {
            prompt.messages = messages.clone();
        }
        if let Some(tools) = &self.tools {
            prompt.tools = tools.clone();
        }
    }
}
