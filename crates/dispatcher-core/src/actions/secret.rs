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
//! - Agents and MCP clients may never run `secret.*`
//!   ([`InteractivePolicy`](crate::action::InteractivePolicy) denies them
//!   before any rule), and approval events and audit records mask the whole
//!   input ([`redact_action_input`](crate::action::redact_action_input)).
//!
//! There is no `secret.get`: values only leave the store inside a send.

use std::fmt;
use std::sync::Arc;

use futures::future::{BoxFuture, FutureExt};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::{Action, ActionContext, ActionError, SideEffect};
use crate::secrets::{Secret, SecretError, SecretKey, SecretStore};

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
    Ok(Arc::clone(&*cx.service::<Arc<dyn SecretStore>>()?))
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
