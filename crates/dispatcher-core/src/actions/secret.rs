//! `secret.set` and `secret.delete`: write to the secret store (the OS
//! keychain in the default host) so clients such as `dispatch agent login`
//! and the app can store provider API keys through the daemon.
//!
//! - The key is a [`SecretKey`]: `{ workspace_id, environment, name }`, i.e.
//!   keychain service `dispatcher:<workspace_id>`, account
//!   `<environment>/<name>`. The agent's Anthropic key is
//!   `{ "workspace_id": "providers", "environment": "api-key", "name": "anthropic" }`.
//! - The value is never echoed: the outputs are `{ "stored": true }` and
//!   `{ "deleted": true }`, errors never contain it, and the input's `Debug`
//!   hides it.
//! - Agents and MCP clients may never run `secret.set` or `secret.delete`
//!   ([`InteractivePolicy`](crate::action::InteractivePolicy) denies
//!   `secret.*` writes before any rule; `secret.list` is a read), and approval events and audit records mask the whole
//!   input ([`redact_action_input`](crate::action::redact_action_input)).
//!
//! There is no `secret.get`: values only leave the store inside a send.
//! `secret.list` lists the secrets environments declare and which store
//! holds each one (keychain, environment variable), never the values.

use std::fmt;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::environment::{reload, unknown_environment};
use super::resolve;
use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::secrets::{EnvSecretStore, Secret, SecretError, SecretKey, SecretKeyExt, SecretStore};

/// Input of `secret.set`.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetSecretInput {
    /// Keychain service `dispatcher:<workspace_id>`: a workspace id, or
    /// `providers` for model provider keys.
    pub workspace_id: String,
    /// The environment key, or `api-key` for provider keys.
    pub environment: String,
    /// The secret's name, or the provider (`anthropic`, `openai`).
    pub name: String,
    /// The value to store. Never echoed back.
    pub value: String,
}

impl fmt::Debug for SetSecretInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SetSecretInput")
            .field("workspace_id", &self.workspace_id)
            .field("environment", &self.environment)
            .field("name", &self.name)
            .field("value", &"••••")
            .finish()
    }
}

/// Output of `secret.set`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SetSecretOutput {
    /// Always `true` on success.
    pub stored: bool,
}

/// Input of `secret.delete`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteSecretInput {
    pub workspace_id: String,
    pub environment: String,
    pub name: String,
}

/// Output of `secret.delete`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeleteSecretOutput {
    /// Always `true` on success (deleting a missing value is not an error).
    pub deleted: bool,
}

fn key_of(workspace_id: &str, environment: &str, name: &str) -> Result<SecretKey, ActionError> {
    for (field, value) in [
        ("workspace_id", workspace_id),
        ("environment", environment),
        ("name", name),
    ] {
        if value.trim().is_empty() {
            return Err(
                ActionError::invalid_input(format!("{field} must not be empty")).with_details(
                    serde_json::json!([{
                        "path": format!("/{field}"),
                        "message": "must not be empty",
                    }]),
                ),
            );
        }
    }
    Ok(SecretKey::new(workspace_id, environment, name))
}

fn store(cx: &ActionContext) -> Result<Arc<dyn SecretStore>, ActionError> {
    cx.secret_store()
}

fn store_error(key: &SecretKey, e: SecretError) -> ActionError {
    // SecretError messages never contain values.
    let message = format!("cannot write {} / {}: {e}", key.service(), key.account());
    match e {
        SecretError::ReadOnly { .. } | SecretError::NoWritableStore => {
            ActionError::unsupported(message)
        }
        SecretError::Backend(_) => ActionError::failed(message),
    }
}

/// `secret.set`: stores a value in the secret store.
#[derive(Debug, Clone, Copy, Default)]
pub struct SetSecret;

impl Action for SetSecret {
    const ID: &'static str = "secret.set";
    const TITLE: &'static str = "Store Secret";
    const DESCRIPTION: &'static str = "Store a secret value in the OS keychain (service \
dispatcher:<workspace_id>, account <environment>/<name>). Provider API keys use workspace_id \
\"providers\", environment \"api-key\", name \"anthropic\" or \"openai\". The value is never \
returned or logged. Only the user's own clients (app, CLI) may call this.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = SetSecretInput;
    type Output = SetSecretOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: SetSecretInput,
    ) -> BoxFuture<'static, Result<SetSecretOutput, ActionError>> {
        async move {
            let key = key_of(&input.workspace_id, &input.environment, &input.name)?;
            let value = input.value.trim();
            if value.is_empty() {
                return Err(
                    ActionError::invalid_input("value must not be empty").with_details(
                        serde_json::json!([{
                            "path": "/value",
                            "message": "must not be empty",
                        }]),
                    ),
                );
            }
            store(&cx)?
                .set(&key, &Secret::new(value))
                .map_err(|e| store_error(&key, e))?;
            Ok(SetSecretOutput { stored: true })
        }
        .boxed()
    }
}

/// `secret.delete`: removes a value from the secret store.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeleteSecret;

impl Action for DeleteSecret {
    const ID: &'static str = "secret.delete";
    const TITLE: &'static str = "Delete Secret";
    const DESCRIPTION: &'static str = "Remove a secret value from the OS keychain (service \
dispatcher:<workspace_id>, account <environment>/<name>). Deleting a missing value succeeds. \
Only the user's own clients (app, CLI) may call this.";
    const SIDE_EFFECT: SideEffect = SideEffect::Write;
    type Input = DeleteSecretInput;
    type Output = DeleteSecretOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: DeleteSecretInput,
    ) -> BoxFuture<'static, Result<DeleteSecretOutput, ActionError>> {
        async move {
            let key = key_of(&input.workspace_id, &input.environment, &input.name)?;
            store(&cx)?.delete(&key).map_err(|e| store_error(&key, e))?;
            Ok(DeleteSecretOutput { deleted: true })
        }
        .boxed()
    }
}

/// Input of `secret.list`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListSecretsInput {
    /// Workspace id or root path. Optional when exactly one workspace is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Only this environment. Default: every environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
}

/// One declared secret in `secret.list`. Never holds the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SecretEntry {
    /// The environment key.
    pub env: String,
    /// The secret's name, as `{{name}}` uses it.
    pub name: String,
    /// The declaration's description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Where the value comes from: "keychain", "environment variable" (see
    /// `variable`), "memory", or null when no value is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The environment variable that can provide it (CI): DISPATCHER_SECRET_<NAME>.
    pub variable: String,
}

/// Output of `secret.list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ListSecretsOutput {
    /// The workspace id (the keychain service is dispatcher:<workspace_id>).
    pub workspace_id: String,
    /// Declared secrets, by environment then in file order.
    pub secrets: Vec<SecretEntry>,
    /// The store could not be read for some entries (keychain locked, ...);
    /// their `source` is null.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// `secret.list`: declared secrets and where their values come from.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListSecrets;

impl Action for ListSecrets {
    const ID: &'static str = "secret.list";
    const TITLE: &'static str = "List Secrets";
    const DESCRIPTION: &'static str = "List the secrets a workspace's environments declare, and for each where its \
value comes from (keychain, environment variable) or that none is set. Values are never returned.";
    const SIDE_EFFECT: SideEffect = SideEffect::Read;
    type Input = ListSecretsInput;
    type Output = ListSecretsOutput;

    fn run(
        &self,
        cx: ActionContext,
        input: ListSecretsInput,
    ) -> BoxFuture<'static, Result<ListSecretsOutput, ActionError>> {
        async move {
            let handle = resolve(&cx, input.workspace.as_deref())?;
            let workspace_id = handle.id().to_owned();
            let declared: Vec<(String, String, Option<String>)> = {
                let mut ws = handle.write();
                let keys: Vec<String> = match &input.env {
                    Some(env) => {
                        reload(&mut ws, env)?;
                        if ws.environment(env).is_none() {
                            return Err(unknown_environment(&ws, env));
                        }
                        vec![env.clone()]
                    }
                    None => ws.environments().map(|(k, _)| k.to_owned()).collect(),
                };
                for key in &keys {
                    reload(&mut ws, key)?;
                }
                keys.iter()
                    .filter_map(|key| ws.environment(key).map(|env| (key, env)))
                    .flat_map(|(key, env)| {
                        env.secrets.iter().map(move |(name, spec)| {
                            (key.clone(), name.clone(), spec.description.clone())
                        })
                    })
                    .collect()
            };
            // Outside the workspace lock: a keychain may prompt.
            let store = cx.secret_store()?;
            let mut warnings = Vec::new();
            let secrets = declared
                .into_iter()
                .map(|(env, name, description)| {
                    let key = SecretKey::new(&workspace_id, &env, &name);
                    let source = match store.locate(&key) {
                        Ok(source) => source.map(str::to_owned),
                        Err(e) => {
                            warnings.push(format!("{env}/{name}: {e}"));
                            None
                        }
                    };
                    SecretEntry {
                        variable: EnvSecretStore::var_name(&name),
                        env,
                        name,
                        description,
                        source,
                    }
                })
                .collect();
            Ok(ListSecretsOutput {
                workspace_id,
                secrets,
                warnings,
            })
        }
        .boxed()
    }
}
