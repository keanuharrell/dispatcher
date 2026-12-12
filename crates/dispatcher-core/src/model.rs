//! Workspace data model: the serde types behind every workspace file.
//!
//! Field order and `skip_serializing_if` attributes shape the TOML that gets
//! written, so change them with care (round-trip tests cover the fixtures).

use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;

use indexmap::IndexMap;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::MethodError;
use crate::expect::{Capture, Expect};

/// The workspace file-format version this build reads and writes.
pub const FORMAT_VERSION: u32 = 1;

/// One HTTP request, stored as `requests/<id>.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Request {
    /// Display name shown in the sidebar and palette.
    pub name: String,
    /// HTTP method, such as `GET` or `POST`. Any valid token is allowed.
    pub method: Method,
    /// Request URL. May contain `{{variables}}`.
    pub url: String,
    /// How the request is sent. Defaults to `direct`.
    #[serde(default, skip_serializing_if = "SendMode::is_direct")]
    pub mode: SendMode,
    /// The browser to impersonate with `mode = "impersonated"`: a family
    /// such as "chrome", "firefox", "safari" or "edge" (its newest version),
    /// or a versioned profile such as "chrome_149" (`transport.list` lists
    /// them). Defaults to "chrome". Ignored by other modes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Where cookies come from. `browser` adds the cookies synced from your
    /// browser for the URL's domain (only for domains you allowed cookie
    /// sync on); defaults to `none`. In-page requests always use the tab's
    /// own cookies.
    #[serde(default, skip_serializing_if = "CookieSource::is_none")]
    pub cookies: CookieSource,
    /// Query parameters, in order. Duplicates are allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<KeyValue>,
    /// Request headers, in order. Duplicates are allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<KeyValue>,
    /// Request body. Defaults to no body.
    #[serde(default, skip_serializing_if = "Body::is_none")]
    pub body: Body,
    /// Per-request transport settings.
    #[serde(default, skip_serializing_if = "RequestSettings::is_default")]
    pub settings: RequestSettings,
    /// What the response must look like (`[expect]`): status, max_ms,
    /// body_contains, headers, json. A failed check fails the request in
    /// `dispatch run`.
    #[serde(default, skip_serializing_if = "Expect::is_empty")]
    pub expect: Expect,
    /// Values to take from the response (`[capture]`), by variable name:
    /// later requests of the same run use them as `{{name}}`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub capture: IndexMap<String, Capture>,
}

impl Request {
    /// A request with the given name, method and URL, and nothing else.
    pub fn new(name: impl Into<String>, method: Method, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            method,
            url: url.into(),
            mode: SendMode::default(),
            profile: None,
            cookies: CookieSource::default(),
            query: Vec::new(),
            headers: Vec::new(),
            body: Body::None,
            settings: RequestSettings::default(),
            expect: Expect::default(),
            capture: IndexMap::new(),
        }
    }
}

/// An HTTP method token, normalized to uppercase (`get` becomes `GET`).
/// Custom methods such as `PURGE` are allowed.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Method(String);

impl Method {
    /// `GET`
    pub fn get() -> Self {
        Self("GET".to_owned())
    }

    /// `POST`
    pub fn post() -> Self {
        Self("POST".to_owned())
    }

    /// `HEAD`
    pub fn head() -> Self {
        Self("HEAD".to_owned())
    }

    /// Validates an HTTP token (RFC 9110 `tchar`s) and uppercases it.
    pub fn new(method: &str) -> Result<Self, MethodError> {
        let valid = !method.is_empty()
            && method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if valid {
            Ok(Self(method.to_ascii_uppercase()))
        } else {
            Err(MethodError(method.to_owned()))
        }
    }

    /// The method as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Method {
    fn default() -> Self {
        Self::get()
    }
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Method({})", self.0)
    }
}

impl FromStr for Method {
    type Err = MethodError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl Serialize for Method {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Method {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::new(&s).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Method {
    fn schema_name() -> Cow<'static, str> {
        "Method".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "description": "HTTP method token, normalized to uppercase. Custom methods are allowed.",
            "pattern": "^[!#$%&'*+.^_`|~0-9A-Za-z-]+$",
            "examples": ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"]
        })
    }
}

/// How a request is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// A plain HTTP client request from Dispatcher.
    #[default]
    Direct,
    /// A request that impersonates a browser's TLS and HTTP fingerprint.
    Impersonated,
    /// A request sent from inside a browser page, with its cookies.
    InPage,
}

impl SendMode {
    /// Whether this is [`SendMode::Direct`].
    pub fn is_direct(&self) -> bool {
        matches!(self, Self::Direct)
    }
}

/// Where a request's cookies come from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CookieSource {
    /// Only `Cookie` headers written in the request.
    #[default]
    None,
    /// Also the cookies synced from the browser for the URL's domain
    /// (`browser.toml` cookie consent; ARCHITECTURE.md §8c).
    Browser,
}

impl CookieSource {
    /// Whether this is [`CookieSource::None`].
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// A name/value pair: a header, a query parameter or a form field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KeyValue {
    /// Name. May contain `{{variables}}`.
    pub name: String,
    /// Value. May contain `{{variables}}`.
    pub value: String,
    /// Disabled entries stay in the file but aren't sent. Defaults to `true`.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
}

impl KeyValue {
    /// An enabled entry.
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            enabled: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

/// Request body, tagged by `type`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Body {
    /// No body.
    #[default]
    None,
    /// A JSON body, stored as text so formatting, key order and `null` survive.
    Json {
        /// The JSON text. May contain `{{variables}}`.
        content: String,
    },
    /// A plain text body.
    Text {
        /// The text. May contain `{{variables}}`.
        content: String,
        /// `Content-Type` to send; defaults to `text/plain` when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_type: Option<String>,
    },
    /// A URL-encoded form (`application/x-www-form-urlencoded`).
    Form {
        /// Form fields, in order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        fields: Vec<KeyValue>,
    },
}

impl Body {
    /// Whether this is [`Body::None`].
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// Per-request transport settings. Unset fields use the defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestSettings {
    /// Total timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Whether to follow redirects (up to 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_redirects: Option<bool>,
    /// Trace the send: open a fresh connection and time its DNS, TCP and
    /// TLS phases (direct mode only; default false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace: Option<bool>,
}

impl RequestSettings {
    /// Whether every setting is unset.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The workspace manifest, `dispatcher.toml`. Its presence marks the workspace root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Manifest {
    /// File-format version. Currently `1`; other values are rejected.
    pub format: u32,
    /// Workspace display name.
    pub name: String,
    /// Stable workspace id (a UUID). Namespaces keychain entries.
    pub id: String,
    /// Environment selected when none is given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_environment: Option<String>,
    /// Workspace-wide variables, lowest precedence.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
}

/// An environment, `environments/<key>.toml`. The key is the file stem.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Environment {
    /// Display name; the key is shown when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Environment variables.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
    /// Secrets this environment needs, by name. Values are never stored in
    /// workspace files; they live in the OS keychain.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub secrets: IndexMap<String, SecretSpec>,
    /// How direct-mode requests reach the network in this environment:
    /// proxy, extra trusted CAs, client certificate (`[network]`).
    #[serde(default, skip_serializing_if = "NetworkSettings::is_empty")]
    pub network: NetworkSettings,
}

/// An environment's `[network]` table: what corporate networks need
/// (ARCHITECTURE.md §6, "Networks at work"). Every key is optional; an
/// empty table changes nothing. Applies to direct mode (and its trace
/// path); impersonated and in-page sends ignore it.
///
/// Values may contain `{{variables}}`. Paths are relative to the workspace
/// root (`~/` is your home directory).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NetworkSettings {
    /// `"system"` (the default: `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` and
    /// `NO_PROXY`, else the macOS/Windows proxy settings), `"none"` (always
    /// connect directly, ignoring both), or a proxy URL such as
    /// `"http://proxy.corp.example.com:8080"`. A password in the URL must be
    /// a secret: `"http://me:{{proxy_password}}@proxy.corp.example.com:8080"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// Hosts that bypass `proxy` (a proxy URL only), like `NO_PROXY`: a
    /// domain also matches its subdomains (`corp.example.com`,
    /// `.corp.example.com`), IP addresses and CIDR ranges
    /// (`10.0.0.0/8`), and `*` for everything.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_proxy: Vec<String>,
    /// A PEM file of extra root certificates to trust, on top of the
    /// system's (a TLS-inspecting proxy's or an internal CA's root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_file: Option<String>,
    /// Client certificate for mTLS: a PEM file (the certificate, then any
    /// intermediates). Needs `client_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    /// The client certificate's private key: an unencrypted PEM file
    /// (PKCS#8, PKCS#1 or SEC1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    /// Client certificate and key as one PKCS#12 file (`.p12`, `.pfx`),
    /// instead of `client_cert` + `client_key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_pkcs12: Option<String>,
    /// The PKCS#12 file's password. Must be a secret, such as
    /// `"{{p12_password}}"`; omit it for a file without a password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_pkcs12_password: Option<String>,
}

impl NetworkSettings {
    /// Whether no key is set.
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Declaration of a secret. Holds no value.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SecretSpec {
    /// What the secret is for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Folder metadata, `requests/<folder>/folder.toml` (`requests/folder.toml`
/// for the top level). Both keys are optional; defaults (headers, auth) may
/// come later.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Folder {
    /// Display name in the tree; the directory name when absent. Ignored
    /// for the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Children by slug (a request's file stem or a subfolder's directory
    /// name), in the order to show and run them. Unlisted children follow
    /// in the default order; unknown slugs are ignored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
}

/// Per-developer overrides, `.dispatcher/local.toml` (gitignored).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LocalConfig {
    /// Local variables; they override environment and workspace variables.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub vars: IndexMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_is_normalized_and_validated() {
        assert_eq!(Method::new("get").unwrap().as_str(), "GET");
        assert_eq!(Method::new("Purge").unwrap().as_str(), "PURGE");
        assert!(Method::new("").is_err());
        assert!(Method::new("GE T").is_err());
        assert!(Method::new("GET\n").is_err());
        let r: Request = toml::from_str("name = \"x\"\nmethod = \"patch\"\nurl = \"/\"\n").unwrap();
        assert_eq!(r.method.as_str(), "PATCH");
        assert!(
            toml::from_str::<Request>("name = \"x\"\nmethod = \"a b\"\nurl = \"/\"\n").is_err()
        );
    }

    #[test]
    fn defaults_are_skipped() {
        let r = Request::new("Health", Method::get(), "{{base_url}}/health");
        let s = toml::to_string_pretty(&r).unwrap();
        assert_eq!(
            s,
            "name = \"Health\"\nmethod = \"GET\"\nurl = \"{{base_url}}/health\"\n"
        );
    }

    #[test]
    fn schema_generates() {
        let schema = schemars::schema_for!(Request);
        let json = serde_json_like(&schema);
        assert!(json.contains("\"method\""));
        assert!(json.contains("Display name"));
    }

    fn serde_json_like(schema: &Schema) -> String {
        format!("{schema:?}")
    }
}
