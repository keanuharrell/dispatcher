//! Provider credentials.
//!
//! Anthropic, in order:
//! 1. the secret store (keychain), service `dispatcher:providers`, account
//!    `api-key/anthropic` (`SecretKey::new("providers", "api-key", "anthropic")`);
//! 2. `ANTHROPIC_API_KEY`;
//! 3. `ant auth print-credentials --access-token` (an `ant auth login` OAuth
//!    token, sent as `Authorization: Bearer`), only if `ant` is on `PATH`.
//!
//! OpenAI-compatible: the secret store (`api-key/openai`), then
//! `OPENAI_API_KEY`; none at all is fine for local servers (Ollama).
//!
//! The resolved credential is cached until [`CredentialResolver::invalidate`]
//! (called on a 401). Values are [`Secret`]s and never logged.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dispatcher_core::secrets::{Secret, SecretKey, SecretStore};

use crate::provider::ProviderError;

/// The keychain key for `provider`'s API key: service
/// `dispatcher:providers`, account `api-key/<provider>`. With the env
/// fallback of the host's secret chain this also reads
/// `DISPATCHER_SECRET_<PROVIDER>`.
pub fn secret_key(provider: &str) -> SecretKey {
    SecretKey::new("providers", "api-key", provider)
}

/// How to authenticate.
#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    /// `x-api-key` (Anthropic) or `Authorization: Bearer` (OpenAI).
    ApiKey(Secret),
    /// An OAuth access token: `Authorization: Bearer`.
    Bearer(Secret),
    /// No credential (local servers).
    None,
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ApiKey(_) => "ApiKey(***)",
            Self::Bearer(_) => "Bearer(***)",
            Self::None => "None",
        })
    }
}

/// Where a credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialSource {
    SecretStore,
    Env,
    AntCli,
    None,
}

/// Reads environment variables. Tests inject a fixed map so they never see
/// the real environment.
#[derive(Clone)]
pub enum EnvLookup {
    Process,
    Fixed(Arc<HashMap<String, String>>),
}

impl fmt::Debug for EnvLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Process => f.write_str("Process"),
            Self::Fixed(map) => {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                f.debug_tuple("Fixed").field(&keys).finish()
            }
        }
    }
}

impl EnvLookup {
    pub fn fixed<K: Into<String>, V: Into<String>>(vars: impl IntoIterator<Item = (K, V)>) -> Self {
        Self::Fixed(Arc::new(
            vars.into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        ))
    }

    pub fn get(&self, name: &str) -> Option<String> {
        let value = match self {
            Self::Process => std::env::var(name).ok(),
            Self::Fixed(map) => map.get(name).cloned(),
        };
        value.filter(|v| !v.trim().is_empty())
    }
}

/// Which provider's credentials to look up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    Anthropic,
    OpenAi,
}

impl CredentialKind {
    fn name(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
        }
    }

    fn env_var(self) -> &'static str {
        match self {
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::OpenAi => "OPENAI_API_KEY",
        }
    }
}

/// Resolves and caches one provider's credential.
pub struct CredentialResolver {
    kind: CredentialKind,
    store: Option<Arc<dyn SecretStore>>,
    env: EnvLookup,
    ant_timeout: Duration,
    /// Whether finding nothing is acceptable (`Credential::None`).
    optional: bool,
    cache: Mutex<Option<(Credential, CredentialSource)>>,
}

impl fmt::Debug for CredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialResolver")
            .field("kind", &self.kind)
            .field("has_store", &self.store.is_some())
            .field("env", &self.env)
            .finish_non_exhaustive()
    }
}

impl CredentialResolver {
    pub fn new(kind: CredentialKind, store: Option<Arc<dyn SecretStore>>, env: EnvLookup) -> Self {
        Self {
            kind,
            store,
            env,
            ant_timeout: Duration::from_secs(10),
            optional: false,
            cache: Mutex::new(None),
        }
    }

    /// Accept having no credential at all (local OpenAI-compatible servers).
    #[must_use]
    pub fn optional(mut self, optional: bool) -> Self {
        self.optional = optional;
        self
    }

    /// A fixed credential (tests, callers that already hold a key).
    pub fn fixed(kind: CredentialKind, credential: Credential) -> Self {
        let resolver = Self::new(kind, None, EnvLookup::fixed(Vec::<(String, String)>::new()));
        if let Ok(mut cache) = resolver.cache.lock() {
            *cache = Some((credential, CredentialSource::None));
        }
        resolver
    }

    /// Forgets the cached credential, so the next call resolves again (an
    /// `ant` token is fetched afresh).
    pub fn invalidate(&self) {
        if let Ok(mut cache) = self.cache.lock() {
            *cache = None;
        }
    }

    /// The credential, from the cache or the sources in order.
    pub async fn resolve(&self) -> Result<(Credential, CredentialSource), ProviderError> {
        if let Some(hit) = self.cache.lock().ok().and_then(|c| c.clone()) {
            return Ok(hit);
        }
        let found = self.lookup().await?;
        if let Ok(mut cache) = self.cache.lock() {
            *cache = Some(found.clone());
        }
        Ok(found)
    }

    async fn lookup(&self) -> Result<(Credential, CredentialSource), ProviderError> {
        let provider = self.kind.name();
        if let Some(store) = &self.store {
            let store = Arc::clone(store);
            let key = secret_key(provider);
            let got = tokio::task::spawn_blocking(move || store.get(&key))
                .await
                .map_err(|e| ProviderError::NoCredentials {
                    provider: provider.into(),
                    hint: format!("secret store lookup failed: {e}"),
                })?;
            match got {
                Ok(Some(secret)) if !secret.expose().trim().is_empty() => {
                    tracing::debug!(provider, "using the API key from the secret store");
                    return Ok((
                        Credential::ApiKey(Secret::new(secret.expose().trim())),
                        CredentialSource::SecretStore,
                    ));
                }
                Ok(_) => {}
                Err(e) => tracing::debug!(provider, error = %e, "secret store lookup failed"),
            }
        }
        if let Some(key) = self.env.get(self.kind.env_var()) {
            tracing::debug!(
                provider,
                var = self.kind.env_var(),
                "using the API key from the environment"
            );
            return Ok((
                Credential::ApiKey(Secret::new(key.trim())),
                CredentialSource::Env,
            ));
        }
        if self.kind == CredentialKind::Anthropic
            && let Some(ant) = find_on_path(&self.env, "ant")
        {
            match ant_access_token(&ant, self.ant_timeout).await {
                Ok(token) => {
                    tracing::debug!("using the `ant auth` access token");
                    return Ok((Credential::Bearer(token), CredentialSource::AntCli));
                }
                Err(e) => tracing::debug!(error = %e, "`ant auth print-credentials` gave no token"),
            }
        }
        if self.optional {
            return Ok((Credential::None, CredentialSource::None));
        }
        Err(ProviderError::NoCredentials {
            provider: provider.into(),
            hint: match self.kind {
                CredentialKind::Anthropic => "store a key in the keychain (service dispatcher:providers, account api-key/anthropic), set ANTHROPIC_API_KEY, or run `ant auth login`".into(),
                CredentialKind::OpenAi => "store a key in the keychain (service dispatcher:providers, account api-key/openai) or set OPENAI_API_KEY".into(),
            },
        })
    }
}

/// `program` in one of `PATH`'s directories (as `env` sees it).
pub(crate) fn find_on_path(env: &EnvLookup, program: &str) -> Option<PathBuf> {
    let path = env.get("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file() || path.with_extension("exe").is_file()
}

/// Runs `ant auth print-credentials --access-token` with a timeout.
pub(crate) async fn ant_access_token(ant: &Path, timeout: Duration) -> Result<Secret, String> {
    let mut command = tokio::process::Command::new(ant);
    command
        .args(["auth", "print-credentials", "--access-token"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(timeout, command.output())
        .await
        .map_err(|_| format!("timed out after {}s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!("exited with {}", output.status));
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err("no token in the output".into());
    }
    Ok(Secret::new(token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dispatcher_core::secrets::MemorySecretStore;

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn key_of(c: &Credential) -> String {
        match c {
            Credential::ApiKey(s) => format!("key:{}", s.expose()),
            Credential::Bearer(s) => format!("bearer:{}", s.expose()),
            Credential::None => "none".into(),
        }
    }

    #[test]
    fn secret_store_wins_over_env() {
        let store: Arc<dyn SecretStore> =
            Arc::new(MemorySecretStore::new().with(secret_key("anthropic"), "from-store"));
        let r = CredentialResolver::new(
            CredentialKind::Anthropic,
            Some(store),
            EnvLookup::fixed([("ANTHROPIC_API_KEY", "from-env")]),
        );
        let (c, src) = block_on(r.resolve()).unwrap();
        assert_eq!(key_of(&c), "key:from-store");
        assert_eq!(src, CredentialSource::SecretStore);
    }

    #[test]
    fn env_is_second() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let r = CredentialResolver::new(
            CredentialKind::Anthropic,
            Some(store),
            EnvLookup::fixed([("ANTHROPIC_API_KEY", "from-env"), ("PATH", "")]),
        );
        let (c, src) = block_on(r.resolve()).unwrap();
        assert_eq!(key_of(&c), "key:from-env");
        assert_eq!(src, CredentialSource::Env);
    }

    #[cfg(unix)]
    #[test]
    fn ant_cli_is_third_and_cached_until_invalidated() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        let script = dir.path().join("ant");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"$1 $2 $3\" = \"auth print-credentials --access-token\" ] || exit 2\necho x >> '{}'\necho tok-123\n",
                counter.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let r = CredentialResolver::new(
            CredentialKind::Anthropic,
            None,
            EnvLookup::fixed([("PATH", dir.path().display().to_string())]),
        );
        let (c, src) = block_on(r.resolve()).unwrap();
        assert_eq!(key_of(&c), "bearer:tok-123");
        assert_eq!(src, CredentialSource::AntCli);
        block_on(r.resolve()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap().lines().count(),
            1,
            "cached"
        );
        r.invalidate();
        block_on(r.resolve()).unwrap();
        assert_eq!(
            std::fs::read_to_string(&counter).unwrap().lines().count(),
            2
        );
    }

    #[test]
    fn nothing_found_is_a_clear_error_unless_optional() {
        let env = EnvLookup::fixed([("PATH", "/nonexistent")]);
        let r = CredentialResolver::new(CredentialKind::Anthropic, None, env.clone());
        let err = block_on(r.resolve()).unwrap_err();
        assert_eq!(err.kind(), "no_credentials");
        assert!(err.to_string().contains("ANTHROPIC_API_KEY"));
        let r = CredentialResolver::new(CredentialKind::OpenAi, None, env).optional(true);
        assert_eq!(block_on(r.resolve()).unwrap().0, Credential::None);
    }

    #[test]
    fn openai_uses_its_own_key() {
        let store: Arc<dyn SecretStore> =
            Arc::new(MemorySecretStore::new().with(secret_key("anthropic"), "wrong"));
        let r = CredentialResolver::new(
            CredentialKind::OpenAi,
            Some(store),
            EnvLookup::fixed([("OPENAI_API_KEY", "sk-oa"), ("ANTHROPIC_API_KEY", "nope")]),
        );
        assert_eq!(key_of(&block_on(r.resolve()).unwrap().0), "key:sk-oa");
    }

    #[test]
    fn debug_never_shows_values() {
        let c = Credential::ApiKey(Secret::new("sk-secret"));
        assert!(!format!("{c:?}").contains("sk-secret"));
    }
}
