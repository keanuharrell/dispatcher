//! Quarry's own environment-variable secret store.
//!
//! The kernel's `EnvSecretStore` reads `DISPATCHER_SECRET_<NAME>`, a fixed
//! prefix, so Quarry has its own: `QUARRY_PASSWORD_<CONNECTION>` (the
//! connection name uppercased, every other character `_`). Read-only, for
//! CI and tests.

use std::collections::HashMap;

use dispatcher_core::secrets::{Secret, SecretError, SecretKey, SecretStore};

#[derive(Debug, Default)]
pub struct EnvPasswords {
    /// `None` reads the process environment.
    fixed: Option<HashMap<String, String>>,
}

impl EnvPasswords {
    pub const PREFIX: &'static str = "QUARRY_PASSWORD_";

    /// Reads the process environment.
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads `vars` instead (tests).
    pub fn from_vars<K: Into<String>, V: Into<String>>(
        vars: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        Self {
            fixed: Some(
                vars.into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect(),
            ),
        }
    }

    /// The variable holding `connection`'s password.
    pub fn var_name(connection: &str) -> String {
        let suffix: String = connection
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        format!("{}{suffix}", Self::PREFIX)
    }
}

impl SecretStore for EnvPasswords {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        let var = Self::var_name(&key.name);
        let value = match &self.fixed {
            Some(vars) => vars.get(&var).cloned(),
            None => std::env::var(&var).ok(),
        };
        Ok(value.filter(|v| !v.is_empty()).map(Secret::from))
    }

    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        Err(SecretError::ReadOnly {
            store: "environment",
        })
    }

    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        Err(SecretError::ReadOnly {
            store: "environment",
        })
    }

    fn is_writable(&self) -> bool {
        false
    }

    fn kind(&self) -> &'static str {
        "environment variable"
    }
}
