//! `mcp.toml`: the external MCP servers the product connects to (where it
//! lives: [`ClientConfigLocation`](crate::ClientConfigLocation)).
//!
//! ```toml
//! [servers.github]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-github"]
//! env = { GITHUB_TOKEN = "{{secret:github_token}}" }
//!
//! [servers.docs]
//! url = "https://example.com/mcp"
//! headers = { Authorization = "Bearer {{secret:docs}}" }
//! enabled = true
//! side_effect_override = { search = "read" }
//! ```
//!
//! - A server is **stdio** (`command`, optional `args`, `env`, `cwd`) or
//!   **http** (`url`, optional `headers`), never both.
//! - `enabled` defaults to `true`.
//! - `side_effect_override` maps a tool name (as the server spells it, or its
//!   sanitized action segment) to `read`, `write` or `external`. Every other
//!   tool is `external`, so agents and MCP clients need approval to call it.
//! - `{{secret:NAME}}` in `args`, `env` values, `url` and `headers` values is
//!   replaced by a secret from the host's `SecretStore` (see
//!   [`secret_key`]), so no key is stored in the file.
//!
//! A server entry that doesn't parse is kept as an error (the server is
//! listed as failed) instead of failing the whole file.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use windlass_core::action::SideEffect;
use windlass_core::secrets::{SecretKey, SecretStore};
use windlass_protocol::AppIdentity;

/// The `SecretKey` workspace id for MCP secrets: keychain service
/// `<keychain service>:mcp`.
pub const SECRET_WORKSPACE: &str = "mcp";
/// The `SecretKey` environment for MCP secrets: keychain account
/// `secrets/<name>`.
pub const SECRET_ENVIRONMENT: &str = "secrets";

/// The secret store key for `{{secret:<name>}}`: keychain service
/// `<keychain service>:mcp`, account `secrets/<name>`; with a host's env
/// fallback, also [`secret_var_name`].
pub fn secret_key(name: &str) -> SecretKey {
    SecretKey::new(SECRET_WORKSPACE, SECRET_ENVIRONMENT, name)
}

/// The environment variable a product's env secret store reads for the
/// secret `name`: `<PREFIX>_SECRET_<NAME>`, with `NAME` uppercased and
/// every character other than a letter or digit replaced by `_`.
pub fn secret_var_name(identity: &AppIdentity, name: &str) -> String {
    let suffix: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{}{suffix}", identity.secret_env_prefix())
}

/// Errors reading `mcp.toml`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} is not valid TOML: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("cannot write {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

/// The parsed file: every server by its name in the file. A server whose
/// entry is invalid maps to the error message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpConfig {
    pub servers: BTreeMap<String, Result<ServerConfig, String>>,
}

impl McpConfig {
    /// Reads `path`; a missing file is an empty config.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).map_err(|message| ConfigError::Parse {
                path: path.to_owned(),
                message,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// Parses the file's text. Fails only if it isn't TOML or `servers`
    /// isn't a table; a bad server entry becomes that server's error.
    pub fn parse(text: &str) -> Result<Self, String> {
        let root: toml::Table = toml::from_str(text).map_err(|e| e.message().to_owned())?;
        let mut config = Self::default();
        let Some(servers) = root.get("servers") else {
            return Ok(config);
        };
        let servers = servers
            .as_table()
            .ok_or_else(|| "`servers` must be a table of [servers.<name>] entries".to_owned())?;
        for (name, value) in servers {
            let parsed = value
                .clone()
                .try_into::<ServerConfig>()
                .map_err(|e| e.message().to_owned())
                .and_then(|server| server.check().map(|()| server));
            config.servers.insert(name.clone(), parsed);
        }
        Ok(config)
    }
}

/// One `[servers.<name>]` entry.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// stdio: the program to run.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// stdio: the working directory (default: the daemon's).
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// http: the streamable HTTP endpoint.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
    /// Tool name → side effect. Unlisted tools are `external`.
    #[serde(default)]
    pub side_effect_override: BTreeMap<String, SideEffect>,
}

fn enabled_default() -> bool {
    true
}

// Hand-written so env and header values (which may hold literal keys
// despite the docs) never reach logs.
impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("command", &self.command)
            .field("args", &self.args.len())
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("cwd", &self.cwd)
            .field("url", &self.url.as_ref().map(|_| "…"))
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("enabled", &self.enabled)
            .field("side_effect_override", &self.side_effect_override)
            .finish()
    }
}

/// How a server is reached.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ServerKind {
    Stdio,
    Http,
}

impl ServerConfig {
    /// A stdio server.
    pub fn stdio(command: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            command: Some(command.into()),
            ..Self::empty()
        }
        .with_args(args)
    }

    /// An http server.
    pub fn http(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            ..Self::empty()
        }
    }

    fn empty() -> Self {
        Self {
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            side_effect_override: BTreeMap::new(),
        }
    }

    fn with_args(mut self, args: Vec<String>) -> Self {
        self.args = args;
        self
    }

    pub fn kind(&self) -> ServerKind {
        if self.url.is_some() {
            ServerKind::Http
        } else {
            ServerKind::Stdio
        }
    }

    /// Exactly one of `command` and `url`, and no stdio-only keys on an
    /// http server or the reverse.
    pub fn check(&self) -> Result<(), String> {
        match (&self.command, &self.url) {
            (Some(_), Some(_)) => {
                Err("set either `command` (stdio) or `url` (http), not both".into())
            }
            (None, None) => Err("set `command` (a stdio server) or `url` (an http server)".into()),
            (Some(command), None) if command.trim().is_empty() => Err("`command` is empty".into()),
            (Some(_), None) if !self.headers.is_empty() => {
                Err("`headers` only applies to http servers (`url`)".into())
            }
            (None, Some(_))
                if !self.args.is_empty() || !self.env.is_empty() || self.cwd.is_some() =>
            {
                Err("`args`, `env` and `cwd` only apply to stdio servers (`command`)".into())
            }
            _ => Ok(()),
        }
    }

    /// The side effect for a tool: the override for its name or its
    /// sanitized segment, else `external`.
    pub fn side_effect(&self, tool: &str, segment: &str) -> SideEffect {
        self.side_effect_override
            .get(tool)
            .or_else(|| self.side_effect_override.get(segment))
            .copied()
            .unwrap_or(SideEffect::External)
    }

    /// Replaces every `{{secret:NAME}}` from `store`. The result's `Debug`
    /// and [`ResolvedServer::redact`] hide the values. A missing secret's
    /// error names where `identity` keeps it.
    pub fn resolve(
        &self,
        store: Option<&dyn SecretStore>,
        identity: &AppIdentity,
    ) -> Result<ResolvedServer, String> {
        let mut secrets = Vec::new();
        let mut sub = |text: &str| substitute(text, store, identity, &mut secrets);
        let args = self
            .args
            .iter()
            .map(|a| sub(a))
            .collect::<Result<Vec<_>, _>>()?;
        let env = self
            .env
            .iter()
            .map(|(k, v)| Ok((k.clone(), sub(v)?)))
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        let url = self.url.as_deref().map(&mut sub).transpose()?;
        let headers = self
            .headers
            .iter()
            .map(|(k, v)| Ok((k.clone(), sub(v)?)))
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        Ok(ResolvedServer {
            command: self.command.clone(),
            args,
            env,
            cwd: self.cwd.clone(),
            url,
            headers,
            secrets,
        })
    }
}

/// A server with its secrets filled in.
#[derive(Clone)]
pub struct ResolvedServer {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    /// The secret values used, for [`redact`](Self::redact).
    secrets: Vec<String>,
}

impl fmt::Debug for ResolvedServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedServer")
            .field("command", &self.command)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

impl ResolvedServer {
    /// `text` with every resolved secret value masked, for error messages
    /// (a spawn or HTTP error may quote an argument or the URL).
    pub fn redact(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for secret in &self.secrets {
            if !secret.is_empty() {
                text = text.replace(secret.as_str(), windlass_core::action::REDACTED);
            }
        }
        text
    }
}

const SECRET_OPEN: &str = "{{secret:";

/// Replaces `{{secret:NAME}}` references; other text, including other
/// `{{...}}`, is kept as is.
fn substitute(
    text: &str,
    store: Option<&dyn SecretStore>,
    identity: &AppIdentity,
    used: &mut Vec<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(SECRET_OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + SECRET_OPEN.len()..];
        let end = after
            .find("}}")
            .ok_or_else(|| format!("unclosed `{SECRET_OPEN}` in a server setting"))?;
        let name = after[..end].trim();
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            return Err(format!(
                "invalid secret name {name:?}: use letters, digits, `_`, `-` or `.`"
            ));
        }
        let value = lookup(store, identity, name)?;
        out.push_str(&value);
        used.push(value);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn lookup(
    store: Option<&dyn SecretStore>,
    identity: &AppIdentity,
    name: &str,
) -> Result<String, String> {
    let key = secret_key(name);
    let missing = || {
        format!(
            "secret `{name}` is not set: store it in the keychain (service `{}`, account `{}`) \
             or set {}",
            key.service_in(identity.keychain_service),
            key.account(),
            secret_var_name(identity, name)
        )
    };
    let Some(store) = store else {
        return Err(missing());
    };
    match store.get(&key) {
        Ok(Some(secret)) => Ok(secret.expose().to_owned()),
        Ok(None) => Err(missing()),
        Err(e) => Err(format!("cannot read secret `{name}`: {e}")),
    }
}

/// Adds (or replaces) `[servers.<name>]` in the file at `path`, keeping its
/// comments and the order of everything else (`toml_edit`). Creates the
/// file and its directory if needed.
pub fn add_server(path: &Path, name: &str, server: &ServerConfig) -> Result<(), ConfigError> {
    if name.is_empty() || name.contains(['.', '"', '\'', '[', ']']) {
        return Err(ConfigError::Invalid(format!(
            "invalid server name {name:?}: use letters, digits, `_` or `-`"
        )));
    }
    server.check().map_err(ConfigError::Invalid)?;
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };
    let mut doc: toml_edit::DocumentMut =
        text.parse()
            .map_err(|e: toml_edit::TomlError| ConfigError::Parse {
                path: path.to_owned(),
                message: e.message().to_owned(),
            })?;
    let servers = doc
        .entry("servers")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| ConfigError::Invalid("`servers` in the file is not a table".into()))?;
    servers.insert(name, toml_edit::Item::Table(server_table(server)));

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| ConfigError::Write {
            path: path.to_owned(),
            source,
        })?;
    }
    std::fs::write(path, doc.to_string()).map_err(|source| ConfigError::Write {
        path: path.to_owned(),
        source,
    })
}

fn server_table(server: &ServerConfig) -> toml_edit::Table {
    let mut t = toml_edit::Table::new();
    let inline = |map: &BTreeMap<String, String>| {
        let mut table = toml_edit::InlineTable::new();
        for (k, v) in map {
            table.insert(k, v.as_str().into());
        }
        toml_edit::value(table)
    };
    if let Some(command) = &server.command {
        t.insert("command", toml_edit::value(command.as_str()));
        if !server.args.is_empty() {
            let args: toml_edit::Array = server.args.iter().map(String::as_str).collect();
            t.insert("args", toml_edit::value(args));
        }
        if !server.env.is_empty() {
            t.insert("env", inline(&server.env));
        }
        if let Some(cwd) = &server.cwd {
            t.insert("cwd", toml_edit::value(cwd.display().to_string()));
        }
    }
    if let Some(url) = &server.url {
        t.insert("url", toml_edit::value(url.as_str()));
        if !server.headers.is_empty() {
            t.insert("headers", inline(&server.headers));
        }
    }
    if !server.enabled {
        t.insert("enabled", toml_edit::value(false));
    }
    if !server.side_effect_override.is_empty() {
        let mut table = toml_edit::InlineTable::new();
        for (tool, effect) in &server.side_effect_override {
            let effect = match effect {
                SideEffect::Read => "read",
                SideEffect::Write => "write",
                SideEffect::External => "external",
            };
            table.insert(tool, effect.into());
        }
        t.insert("side_effect_override", toml_edit::value(table));
    }
    t
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use windlass_core::secrets::MemorySecretStore;

    const APP: AppIdentity =
        AppIdentity::new("app", "App", "APP", "1.0.0").with_keychain_service("app-keys");

    use super::*;

    const EXAMPLE: &str = r#"
# My MCP servers.
[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_TOKEN = "{{secret:github_token}}" }

[servers.docs]
url = "https://example.com/mcp?key={{secret:docs}}"
headers = { Authorization = "Bearer {{secret:docs}}" }
enabled = true
side_effect_override = { search = "read", "create-page" = "write" }

[servers.broken]
command = "x"
url = "https://x"

[servers.typo]
comand = "x"
"#;

    #[test]
    fn parses_servers_and_keeps_bad_entries_as_errors() {
        let config = McpConfig::parse(EXAMPLE).unwrap();
        assert_eq!(
            config.servers.keys().collect::<Vec<_>>(),
            ["broken", "docs", "github", "typo"]
        );
        let github = config.servers["github"].as_ref().unwrap();
        assert_eq!(github.kind(), ServerKind::Stdio);
        assert_eq!(github.command.as_deref(), Some("npx"));
        assert!(github.enabled);
        assert_eq!(
            github.side_effect("anything", "anything"),
            SideEffect::External
        );

        let docs = config.servers["docs"].as_ref().unwrap();
        assert_eq!(docs.kind(), ServerKind::Http);
        assert_eq!(docs.side_effect("search", "search"), SideEffect::Read);
        assert_eq!(
            docs.side_effect("create-page", "create_page"),
            SideEffect::Write
        );
        assert_eq!(docs.side_effect("x", "create_page"), SideEffect::External);

        assert!(
            config.servers["broken"]
                .as_ref()
                .unwrap_err()
                .contains("not both")
        );
        assert!(
            config.servers["typo"]
                .as_ref()
                .unwrap_err()
                .contains("comand")
        );

        assert!(McpConfig::parse("servers = 1").is_err());
        assert!(McpConfig::parse("not toml [").is_err());
        assert_eq!(McpConfig::parse("").unwrap(), McpConfig::default());
    }

    #[test]
    fn resolves_secret_references_from_the_store() {
        let config = McpConfig::parse(EXAMPLE).unwrap();
        let store = MemorySecretStore::new()
            .with(secret_key("github_token"), "ghp_123")
            .with(secret_key("docs"), "d0cs");
        assert_eq!(secret_key("docs").service_in("app-keys"), "app-keys:mcp");
        assert_eq!(secret_key("docs").account(), "secrets/docs");

        let github = config.servers["github"].as_ref().unwrap();
        let resolved = github.resolve(Some(&store), &APP).unwrap();
        assert_eq!(resolved.env["GITHUB_TOKEN"], "ghp_123");
        assert_eq!(resolved.args, ["-y", "@modelcontextprotocol/server-github"]);
        assert!(!format!("{resolved:?}").contains("ghp_123"));
        assert!(!format!("{github:?}").contains("secret"));

        let docs = config.servers["docs"].as_ref().unwrap();
        let resolved = docs.resolve(Some(&store), &APP).unwrap();
        assert_eq!(resolved.headers["Authorization"], "Bearer d0cs");
        assert_eq!(
            resolved.url.as_deref(),
            Some("https://example.com/mcp?key=d0cs")
        );
        assert_eq!(
            resolved.redact("GET https://example.com/mcp?key=d0cs failed"),
            "GET https://example.com/mcp?key=•••• failed"
        );

        // Missing secrets name the keychain entry and the env var.
        let err = github
            .resolve(Some(&MemorySecretStore::new()), &APP)
            .unwrap_err();
        assert!(err.contains("app-keys:mcp"), "{err}");
        assert!(err.contains("secrets/github_token"), "{err}");
        assert!(err.contains("APP_SECRET_GITHUB_TOKEN"), "{err}");
        assert!(github.resolve(None, &APP).is_err());

        // Other braces are left alone; malformed references are errors.
        let mut plain = ServerConfig::stdio("x", vec!["{{not_a_secret}}".into()]);
        assert_eq!(
            plain.resolve(None, &APP).unwrap().args,
            ["{{not_a_secret}}"]
        );
        plain.args = vec!["{{secret:".into()];
        assert!(plain.resolve(None, &APP).unwrap_err().contains("unclosed"));
        plain.args = vec!["{{secret:a b}}".into()];
        assert!(
            plain
                .resolve(None, &APP)
                .unwrap_err()
                .contains("invalid secret name")
        );
    }

    #[test]
    fn add_server_preserves_comments_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("mcp.toml");

        add_server(
            &path,
            "fs",
            &ServerConfig::stdio("npx", vec!["-y".into(), "server-fs".into()]),
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[servers.fs]"), "{text}");
        assert!(text.contains(r#"args = ["-y", "server-fs"]"#), "{text}");

        let edited = format!("# top comment\n{text}# trailing comment\n");
        std::fs::write(&path, &edited).unwrap();
        let mut http = ServerConfig::http("https://x/mcp");
        http.headers
            .insert("Authorization".into(), "Bearer {{secret:x}}".into());
        add_server(&path, "docs", &http).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# top comment\n[servers.fs]"), "{text}");
        assert!(text.contains("# trailing comment"), "{text}");
        assert!(
            text.find("[servers.fs]") < text.find("[servers.docs]"),
            "{text}"
        );

        let config = McpConfig::load(&path).unwrap();
        assert_eq!(config.servers.len(), 2);
        assert_eq!(
            config.servers["docs"].as_ref().unwrap().headers["Authorization"],
            "Bearer {{secret:x}}"
        );

        // Replacing keeps the position.
        add_server(&path, "fs", &ServerConfig::stdio("uvx", vec![])).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.find("[servers.fs]") < text.find("[servers.docs]"),
            "{text}"
        );
        assert!(text.contains(r#"command = "uvx""#), "{text}");

        assert!(add_server(&path, "a.b", &ServerConfig::stdio("x", vec![])).is_err());
        let both = ServerConfig {
            url: Some("https://x".into()),
            ..ServerConfig::stdio("x", vec![])
        };
        assert!(add_server(&path, "d", &both).is_err());
    }
}
