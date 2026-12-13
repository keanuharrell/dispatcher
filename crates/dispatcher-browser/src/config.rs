//! `browser.toml`: the user's per-domain consent and extra trusted extension
//! ids (ARCHITECTURE.md §8c, "Consent").
//!
//! Written through `toml_edit`, so comments and hand edits survive.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::wire::DEV_EXTENSION_ID;
use crate::wire::{PeerDomain, is_builtin_extension_id, is_extension_id};

/// Overrides the config file path.
pub const CONFIG_PATH_ENV: &str = "DISPATCHER_BROWSER_CONFIG";

/// `$DISPATCHER_BROWSER_CONFIG`, else `<config dir>/dispatcher/browser.toml`.
pub fn default_config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CONFIG_PATH_ENV).filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    dirs::config_dir().map(|d| d.join("dispatcher").join("browser.toml"))
}

/// Whether agents and MCP clients need approval for browser actions on a
/// domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentAccess {
    /// Every browser action an agent runs on this domain is asked (default).
    #[default]
    Ask,
    /// Agents may run browser actions on this domain without approval.
    Allow,
}

/// What the user allowed for one domain (and its subdomains).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DomainSettings {
    /// Sync this domain's cookies into the keychain.
    #[serde(default)]
    pub cookies: bool,
    /// Allow `request.send` with `mode = "in_page"` to this domain.
    #[serde(default)]
    pub in_page: bool,
    /// Allow `request.send` with `mode = "impersonated"` to this domain.
    #[serde(default)]
    pub impersonate: bool,
    /// Whether agents and MCP clients need approval here.
    #[serde(default)]
    pub agents: AgentAccess,
    /// Let in-page sends over CDP borrow the `Authorization` header the
    /// page's own scripts computed (ARCHITECTURE.md §8d, "Page-computed
    /// auth headers").
    #[serde(default)]
    pub page_auth: bool,
}

impl DomainSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The parsed file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserConfig {
    /// Extension ids trusted besides the built-in ones
    /// ([`crate::wire::builtin_extension_ids`]).
    #[serde(default)]
    pub extension_ids: Vec<String>,
    /// Settings by normalized domain.
    #[serde(default)]
    pub domains: BTreeMap<String, DomainSettings>,
    /// Register the agent browsing actions (`browser.session.*`,
    /// `browser.navigate`, `browser.eval`, ...; ARCHITECTURE.md §8d). Parked
    /// and off by default (§14); read when the host is built, so a change
    /// needs a daemon restart. `$DISPATCHER_AGENT_BROWSING=1` also turns it on.
    #[serde(default)]
    pub agent_browsing: bool,
    /// How captures are filtered and grouped before they are saved
    /// (`[capture]`).
    #[serde(default)]
    pub capture: CaptureConfig,
}

/// `[capture]` in `browser.toml`: which captured requests count as noise
/// (left out of `browser.capture.groups` and `browser.capture.import`
/// unless `include_noise` is set).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureConfig {
    /// Use the built-in noise list: CORS preflights, beacons, websockets,
    /// static assets, dev-server traffic and well-known analytics,
    /// monitoring and ad hosts (default true).
    #[serde(default = "yes")]
    pub builtin_noise: bool,
    /// More hosts to ignore; each covers its subdomains.
    #[serde(default)]
    pub ignore_hosts: Vec<String>,
    /// Paths to ignore: globs where `*` matches any characters
    /// (`/healthz`, `/api/poll/*`).
    #[serde(default)]
    pub ignore_paths: Vec<String>,
}

fn yes() -> bool {
    true
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            builtin_noise: true,
            ignore_hosts: Vec::new(),
            ignore_paths: Vec::new(),
        }
    }
}

impl BrowserConfig {
    /// Parses the file's text. Domain keys are normalized; an invalid one
    /// is an error.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let raw: BrowserConfig = toml::from_str(text)?;
        let mut domains = BTreeMap::new();
        for (key, settings) in raw.domains {
            domains.insert(normalize_domain(&key)?, settings);
        }
        Ok(Self {
            extension_ids: raw.extension_ids,
            domains,
            agent_browsing: raw.agent_browsing,
            capture: raw.capture,
        })
    }

    /// Loads `path`; a missing file is the default (nothing allowed).
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(source) => Err(ConfigError::Io {
                path: path.to_owned(),
                source,
            }),
        }
    }

    /// Whether `id` may talk to the daemon: a built-in id (the development
    /// build, and the store build once its id is known), or one listed in
    /// `extension_ids`.
    pub fn trusts(&self, id: &str) -> bool {
        is_builtin_extension_id(id) || self.extension_ids.iter().any(|t| t == id)
    }

    /// The most specific entry covering `host`: the entry for `host`
    /// itself, else for its closest parent domain.
    pub fn for_host(&self, host: &str) -> Option<(&str, &DomainSettings)> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.domains
            .iter()
            .filter(|(domain, _)| covers(domain, &host))
            .max_by_key(|(domain, _)| domain.len())
            .map(|(domain, settings)| (domain.as_str(), settings))
    }

    /// Settings for `host` (the default when no entry covers it).
    pub fn settings_for_host(&self, host: &str) -> DomainSettings {
        self.for_host(host).map(|(_, s)| *s).unwrap_or_default()
    }

    /// The domains as the extension sees them.
    pub fn peer_domains(&self) -> Vec<PeerDomain> {
        self.domains
            .iter()
            .filter(|(_, s)| s.cookies || s.in_page)
            .map(|(domain, s)| PeerDomain {
                domain: domain.clone(),
                cookies: s.cookies,
                in_page: s.in_page,
            })
            .collect()
    }
}

/// Whether the entry `domain` covers `host`: equal, or `host` is a
/// subdomain.
pub fn covers(domain: &str, host: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Errors from reading or writing `browser.toml`.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot access {}: {source}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid browser.toml: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid browser.toml: {0}")]
    Edit(#[from] toml_edit::TomlError),
    #[error(transparent)]
    Domain(#[from] DomainError),
    #[error("{0:?} is not a Chrome extension id (32 letters a-p)")]
    ExtensionId(String),
    #[error("no config directory; set {CONFIG_PATH_ENV}")]
    NoPath,
}

/// An invalid domain.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{input:?} is not a domain: {reason}")]
pub struct DomainError {
    pub input: String,
    pub reason: &'static str,
}

/// Normalizes a domain as the user typed it: lowercase, without a scheme,
/// port, path, leading `*.` or `.`, or trailing `.`. `https://App.Example.com:8443/x`
/// becomes `app.example.com`. Accepts host names, `localhost` and IP
/// addresses (IPv6 in brackets).
pub fn normalize_domain(input: &str) -> Result<String, DomainError> {
    let err = |reason| DomainError {
        input: input.to_owned(),
        reason,
    };
    let mut s = input.trim().to_ascii_lowercase();
    if let Some((_, rest)) = s.split_once("://") {
        s = rest.to_owned();
    }
    if let Some(i) = s.find(['/', '?', '#']) {
        s.truncate(i);
    }
    if let Some(i) = s.rfind('@') {
        s = s[i + 1..].to_owned();
    }
    if s.starts_with('[') {
        // IPv6: keep the brackets, drop a port.
        let end = s
            .find(']')
            .ok_or_else(|| err("unterminated IPv6 address"))?;
        let addr = &s[1..end];
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(err("invalid IPv6 address"));
        }
        return Ok(format!("[{addr}]"));
    }
    if let Some((host, port)) = s.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(err("invalid port"));
        }
        s = host.to_owned();
    }
    let s = s.trim_start_matches("*.").trim_start_matches('.');
    let s = s.trim_end_matches('.');
    if s.is_empty() {
        return Err(err("empty"));
    }
    if s.len() > 253 {
        return Err(err("too long"));
    }
    for label in s.split('.') {
        if label.is_empty() {
            return Err(err("empty label"));
        }
        if label.len() > 63 {
            return Err(err("label too long"));
        }
        if !label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(err("only letters, digits, '-', '_' and '.' are allowed"));
        }
        if label.starts_with('-') || label.ends_with('-') {
            return Err(err("a label can't start or end with '-'"));
        }
    }
    Ok(s.to_owned())
}

/// Which setting a `browser.*.allow` / `revoke` action changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Cookies,
    InPage,
    Impersonate,
    Agents,
    PageAuth,
}

impl Setting {
    /// The key in `browser.toml`.
    pub fn key(self) -> &'static str {
        match self {
            Self::Cookies => "cookies",
            Self::InPage => "in_page",
            Self::Impersonate => "impersonate",
            Self::Agents => "agents",
            Self::PageAuth => "page_auth",
        }
    }

    fn apply(self, settings: &mut DomainSettings, on: bool) {
        match self {
            Self::Cookies => settings.cookies = on,
            Self::InPage => settings.in_page = on,
            Self::Impersonate => settings.impersonate = on,
            Self::Agents => {
                settings.agents = if on {
                    AgentAccess::Allow
                } else {
                    AgentAccess::Ask
                }
            }
            Self::PageAuth => settings.page_auth = on,
        }
    }
}

/// Sets one domain setting in the file at `path`, keeping everything else
/// (comments included). An entry left with only defaults is removed.
/// Returns the domain's new settings.
pub fn set_domain(
    path: &Path,
    domain: &str,
    setting: Setting,
    on: bool,
) -> Result<DomainSettings, ConfigError> {
    let domain = normalize_domain(domain)?;
    let mut doc = read_doc(path)?;
    let current = BrowserConfig::parse(&doc.to_string())?;
    let mut settings = current.domains.get(&domain).copied().unwrap_or_default();
    setting.apply(&mut settings, on);

    let domains = doc
        .entry("domains")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .ok_or_else(|| shape_error(path))?;
    // A hand-written key may differ from the normalized one (case, scheme).
    let existing = domains
        .iter()
        .find(|(key, _)| normalize_domain(key).ok().as_deref() == Some(domain.as_str()))
        .map(|(key, _)| key.to_owned());
    if settings.is_default() {
        if let Some(key) = existing {
            domains.remove(&key);
        }
    } else {
        let key = existing.unwrap_or_else(|| domain.clone());
        let entry = domains
            .entry(&key)
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()));
        let table = entry.as_table_like_mut().ok_or_else(|| shape_error(path))?;
        match setting {
            Setting::Cookies => table.insert("cookies", toml_edit::value(settings.cookies)),
            Setting::InPage => table.insert("in_page", toml_edit::value(settings.in_page)),
            Setting::Impersonate => {
                table.insert("impersonate", toml_edit::value(settings.impersonate))
            }
            Setting::PageAuth => table.insert("page_auth", toml_edit::value(settings.page_auth)),
            Setting::Agents => table.insert(
                "agents",
                toml_edit::value(match settings.agents {
                    AgentAccess::Ask => "ask",
                    AgentAccess::Allow => "allow",
                }),
            ),
        };
    }
    write_doc(path, &doc)?;
    Ok(settings)
}

/// Adds `id` to `extension_ids` unless it is trusted already.
pub fn add_extension_id(path: &Path, id: &str) -> Result<bool, ConfigError> {
    if !is_extension_id(id) {
        return Err(ConfigError::ExtensionId(id.to_owned()));
    }
    let mut doc = read_doc(path)?;
    let current = BrowserConfig::parse(&doc.to_string())?;
    if current.trusts(id) {
        return Ok(false);
    }
    let ids = doc
        .entry("extension_ids")
        .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
        .as_array_mut()
        .ok_or_else(|| shape_error(path))?;
    ids.push(id);
    write_doc(path, &doc)?;
    Ok(true)
}

fn shape_error(path: &Path) -> ConfigError {
    ConfigError::Io {
        path: path.to_owned(),
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            "unexpected shape: `domains` and each domain entry must be tables, `extension_ids` an array",
        ),
    }
}

fn read_doc(path: &Path) -> Result<toml_edit::DocumentMut, ConfigError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text.parse()?),
        // A new file gets HEADER when it is written.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(toml_edit::DocumentMut::new()),
        Err(source) => Err(ConfigError::Io {
            path: path.to_owned(),
            source,
        }),
    }
}

/// The comment a new `browser.toml` starts with.
const HEADER: &str = "# Dispatcher browser bridge: per-domain consent (ARCHITECTURE.md §8c).\n\
                      # Managed by `dispatch browser`; hand edits and comments are kept.\n\n";

/// Writes through a temporary file and a rename, so a crash never leaves a
/// half-written file. A new file starts with [`HEADER`].
fn write_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<(), ConfigError> {
    let io_err = |source| ConfigError::Io {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir).map_err(io_err)?;
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "browser.toml".into());
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));
    let text = if path.exists() {
        doc.to_string()
    } else {
        format!("{HEADER}{doc}")
    };
    fs::write(&tmp, text).map_err(io_err)?;
    fs::rename(&tmp, path).map_err(io_err)
}

/// The config file and its last loaded contents, shared by the bridge, the
/// actions, the policy and the transport.
pub struct ConfigStore {
    path: Option<PathBuf>,
    current: RwLock<BrowserConfig>,
}

impl fmt::Debug for ConfigStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConfigStore {
    /// Loads `path` (`None`: no file, nothing allowed). A file that can't be
    /// read or parsed is logged and treated as empty, so a typo never
    /// grants anything.
    pub fn open(path: Option<PathBuf>) -> Self {
        let current = match &path {
            Some(path) => BrowserConfig::load(path).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), error = %e, "ignoring browser.toml");
                BrowserConfig::default()
            }),
            None => BrowserConfig::default(),
        };
        Self {
            path,
            current: RwLock::new(current),
        }
    }

    /// A store with fixed contents and no file (tests).
    pub fn fixed(config: BrowserConfig) -> Self {
        Self {
            path: None,
            current: RwLock::new(config),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// A snapshot of the current contents.
    pub fn get(&self) -> BrowserConfig {
        self.current
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Re-reads the file.
    pub fn reload(&self) -> Result<(), ConfigError> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let config = BrowserConfig::load(path)?;
        *self.current.write().unwrap_or_else(PoisonError::into_inner) = config;
        Ok(())
    }

    /// Changes one setting of `domain` in the file (or only in memory
    /// without a file) and returns the normalized domain and its settings.
    pub fn set(
        &self,
        domain: &str,
        setting: Setting,
        on: bool,
    ) -> Result<(String, DomainSettings), ConfigError> {
        let domain = normalize_domain(domain)?;
        let settings = match &self.path {
            Some(path) => {
                let settings = set_domain(path, &domain, setting, on)?;
                self.reload()?;
                settings
            }
            None => {
                let mut config = self.current.write().unwrap_or_else(PoisonError::into_inner);
                let mut settings = config.domains.get(&domain).copied().unwrap_or_default();
                setting.apply(&mut settings, on);
                if settings.is_default() {
                    config.domains.remove(&domain);
                } else {
                    config.domains.insert(domain.clone(), settings);
                }
                settings
            }
        };
        Ok((domain, settings))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains_normalize() {
        for (input, want) in [
            ("Example.COM", "example.com"),
            ("https://App.Example.com:8443/x?y", "app.example.com"),
            ("*.example.com", "example.com"),
            (".example.com.", "example.com"),
            ("localhost:3000", "localhost"),
            ("127.0.0.1", "127.0.0.1"),
            ("http://[::1]:8080/", "[::1]"),
            ("user@example.com", "example.com"),
        ] {
            assert_eq!(normalize_domain(input).unwrap(), want, "{input}");
        }
        for bad in [
            "",
            "exa mple.com",
            "a..b",
            "-a.com",
            "example.com:x",
            "[zz]",
        ] {
            assert!(normalize_domain(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn most_specific_entry_wins() {
        let config = BrowserConfig::parse(
            r#"
            [domains."example.com"]
            cookies = true
            [domains."API.example.com"]
            in_page = true
            agents = "allow"
            "#,
        )
        .unwrap();
        assert_eq!(config.for_host("example.com").unwrap().0, "example.com");
        assert_eq!(config.for_host("www.example.com").unwrap().0, "example.com");
        let (domain, s) = config.for_host("v2.api.example.com").unwrap();
        assert_eq!(domain, "api.example.com");
        assert!(s.in_page && !s.cookies && s.agents == AgentAccess::Allow);
        assert!(config.for_host("notexample.com").is_none());
        assert!(config.for_host("example.com.evil.org").is_none());
        assert!(!config.settings_for_host("other.org").in_page);
    }

    #[test]
    fn edits_keep_comments_and_remove_empty_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser.toml");
        fs::write(
            &path,
            "# my notes\nextension_ids = [] # extra\n\n[domains.\"Example.com\"] # hand\ncookies = true\n",
        )
        .unwrap();
        let s = set_domain(&path, "https://example.com/", Setting::InPage, true).unwrap();
        assert!(s.cookies && s.in_page);
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("# my notes") && text.contains("# hand"),
            "{text}"
        );
        assert!(text.contains("[domains.\"Example.com\"]"), "{text}");

        set_domain(&path, "new.org", Setting::Agents, true).unwrap();
        set_domain(&path, "new.org", Setting::Impersonate, true).unwrap();
        assert!(BrowserConfig::load(&path).unwrap().domains["new.org"].impersonate);
        set_domain(&path, "new.org", Setting::PageAuth, true).unwrap();
        let config = BrowserConfig::load(&path).unwrap();
        assert_eq!(config.domains["new.org"].agents, AgentAccess::Allow);
        assert!(config.domains["new.org"].page_auth);

        set_domain(&path, "example.com", Setting::Cookies, false).unwrap();
        set_domain(&path, "example.com", Setting::InPage, false).unwrap();
        let config = BrowserConfig::load(&path).unwrap();
        assert!(!config.domains.contains_key("example.com"));
        assert!(fs::read_to_string(&path).unwrap().contains("# my notes"));
    }

    #[test]
    fn a_new_file_starts_with_the_header() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser.toml");
        set_domain(&path, "app.test", Setting::InPage, true).unwrap();
        set_domain(&path, "b.test", Setting::Cookies, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Dispatcher browser bridge"), "{text}");
        assert_eq!(text.matches("# Dispatcher").count(), 1, "{text}");
        assert!(BrowserConfig::parse(&text).unwrap().domains["app.test"].in_page);
    }

    #[test]
    fn extension_ids_are_validated_and_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("browser.toml");
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert!(add_extension_id(&path, "nope").is_err());
        assert!(add_extension_id(&path, id).unwrap());
        assert!(!add_extension_id(&path, id).unwrap(), "already there");
        assert!(
            !add_extension_id(&path, DEV_EXTENSION_ID).unwrap(),
            "built in"
        );
        let config = BrowserConfig::load(&path).unwrap();
        assert!(config.trusts(id) && config.trusts(DEV_EXTENSION_ID));
        assert!(!config.trusts("ppppppppppppppppppppppppppppppp"));
    }

    #[test]
    fn store_without_file_edits_memory() {
        let store = ConfigStore::open(None);
        let (domain, s) = store.set("Example.com", Setting::Cookies, true).unwrap();
        assert_eq!(domain, "example.com");
        assert!(s.cookies);
        assert!(store.get().domains["example.com"].cookies);
        store.set("example.com", Setting::Cookies, false).unwrap();
        assert!(store.get().domains.is_empty());
    }

    #[test]
    fn a_broken_file_grants_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("browser.toml");
        fs::write(&path, "[domains.\"x.com\"]\ncookies = \"yes\"\n").unwrap();
        let store = ConfigStore::open(Some(path));
        assert!(store.get().domains.is_empty());
    }
}
