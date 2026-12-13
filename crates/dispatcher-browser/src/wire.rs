//! The bridge message protocol, version 1 (ARCHITECTURE.md §8c, "Message
//! protocol"): JSON objects tagged by `type`.
//!
//! The same messages travel as native-messaging frames between Chrome and
//! the native host ([`crate::framing`]) and as JSON lines between the native
//! host and the daemon's bridge socket.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The protocol major version. A peer with another one is refused.
pub const PROTOCOL_VERSION: u32 = 1;

/// The native-messaging host name in the host manifest and in
/// `chrome.runtime.connectNative`.
pub const NATIVE_HOST_NAME: &str = "rs.dispatche.dispatcher";

/// The development build's id, pinned by the public `key` in
/// `extension/static/manifest.json`: `pnpm build` keeps the key, so an
/// unpacked load of `extension/dist` always gets this id.
pub const DEV_EXTENSION_ID: &str = "iomjdcjlfinnfpgcgbhglkopkcahgiok";

/// The Chrome Web Store build's id, assigned by the store at the first
/// upload (`pnpm build:store` drops the `key`). It is allowed in every host
/// manifest and trusted by the daemon. Other ids (a fork, a private build)
/// are allowed and trusted with `dispatch browser install --extension-id ID`
/// (or [`EXTENSION_IDS_ENV`]).
pub const STORE_EXTENSION_ID: Option<&str> = Some("cjggagjjhddnbcmflnhbbcfefbmchclf");

/// Extra extension ids for `dispatch browser install`, comma-separated,
/// when `--extension-id` isn't given.
pub const EXTENSION_IDS_ENV: &str = "DISPATCHER_EXTENSION_IDS";

/// The ids that are always allowed and trusted: the development id, then
/// the store id.
pub fn builtin_extension_ids() -> impl Iterator<Item = &'static str> {
    std::iter::once(DEV_EXTENSION_ID).chain(STORE_EXTENSION_ID)
}

/// Whether `id` is one of [`builtin_extension_ids`].
pub fn is_builtin_extension_id(id: &str) -> bool {
    builtin_extension_ids().any(|b| b == id)
}

/// Chrome refuses host → extension messages over 1 MiB (and closes the
/// port), so neither the daemon nor the native host sends one.
pub const MAX_TO_EXTENSION_BYTES: usize = 1024 * 1024;

/// Chrome's limit for extension → host messages; also the bridge's line cap.
pub const MAX_FROM_EXTENSION_BYTES: usize = 64 * 1024 * 1024;

/// `chrome-extension://<id>/` for `id`.
pub fn extension_origin(id: &str) -> String {
    format!("chrome-extension://{id}/")
}

/// The extension id in a `chrome-extension://<id>/` origin.
pub fn extension_id_of(origin: &str) -> Option<&str> {
    let id = origin
        .strip_prefix("chrome-extension://")?
        .trim_end_matches('/');
    is_extension_id(id).then_some(id)
}

/// Whether `id` looks like a Chrome extension id: 32 letters `a`–`p`.
pub fn is_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// A message to the daemon, from the native host or the extension.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToDaemon {
    /// The native host's first message: who Chrome says started it.
    NativeHello {
        protocol: u32,
        /// `chrome-extension://<id>/`, from Chrome's argv.
        origin: String,
        native_host: NativeHostInfo,
        /// The relay's environment looked like a coding agent's shell
        /// (`dispatch` detected `CLAUDECODE`, `CODEX_SANDBOX`, ...): the
        /// bridge then refuses popup actions from it. Best effort, like
        /// the detection; relays from before it never set it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        agent_env: bool,
    },
    /// The extension introduces itself (again after every reconnect).
    Hello {
        protocol: u32,
        extension: ExtensionInfo,
    },
    /// Captured requests, batched.
    Captured { requests: Vec<RawCapture> },
    /// A snapshot of one allowed domain's cookies.
    Cookies {
        domain: String,
        cookies: Vec<Cookie>,
    },
    /// The answer to a daemon request with the same `id`.
    Result {
        id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<WireError>,
    },
    /// The popup asks the daemon to run one of [`POPUP_ACTIONS`] for the
    /// user; answered with a `result`.
    Action {
        id: String,
        action: String,
        #[serde(default)]
        input: Value,
    },
    /// A type this version doesn't know: ignored.
    #[serde(other)]
    Unknown,
}

/// The actions the extension's popup may run, as a `Ui` caller (the user
/// clicked in the browser's own UI, which pages can't reach). Those that
/// grant consent wait for the user's confirmation in Dispatcher first
/// ([`crate::consent`]).
pub const POPUP_ACTIONS: &[&str] = &[
    "browser.cookies.allow",
    "browser.cookies.revoke",
    "browser.in_page.allow",
    "browser.in_page.revoke",
    "browser.capture.start",
    "browser.capture.stop",
    "browser.capture.groups",
    "browser.capture.import",
];

/// A message from the daemon to the extension (relayed by the native host).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToExtension {
    /// The answer to `hello`.
    Welcome {
        protocol: u32,
        daemon: DaemonInfo,
        config: PeerConfig,
    },
    /// The configuration changed.
    Config(PeerConfig),
    /// Run `fetch` in a tab of the URL's origin.
    Fetch(FetchCommand),
    /// Send a snapshot of `domain`'s cookies as the result.
    #[serde(rename = "cookies.get")]
    CookiesGet { id: String, domain: String },
    /// The connection is refused (protocol mismatch, untrusted extension).
    Error { code: String, message: String },
}

/// Native host details in `native_hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NativeHostInfo {
    pub version: String,
    pub pid: u32,
}

/// Extension details in `hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExtensionInfo {
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub user_agent: String,
}

/// Daemon details in `welcome`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub version: String,
}

/// What the extension needs to know: allowed domains and the capture state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerConfig {
    pub domains: Vec<PeerDomain>,
    pub capture: PeerCapture,
    /// Consent changes from the popup waiting for the user's confirmation
    /// in Dispatcher, and recently denied or expired ones (§8c,
    /// "Confirming consent from the popup").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consents: Vec<crate::consent::PeerConsent>,
}

/// One configured domain, as the extension sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerDomain {
    pub domain: String,
    pub cookies: bool,
    pub in_page: bool,
}

/// The capture state, as the extension sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCapture {
    pub active: bool,
    /// Empty: every site.
    pub domains: Vec<String>,
    pub max_body_bytes: u64,
}

/// An error in a `result`, or from the bridge itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    /// `no_tab`, `fetch_failed`, `timeout`, `script_failed`, `too_large`,
    /// `not_allowed`, `no_host_access` (the user hasn't granted the extension
    /// access to the site), `bad_request`, …
    pub code: String,
    pub message: String,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// A header or form field.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NameValue {
    pub name: String,
    pub value: String,
}

/// Header values may be credentials: `Debug` shows names only.
impl fmt::Debug for NameValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NameValue")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// `fetch` in a page.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchCommand {
    pub id: String,
    pub url: String,
    pub method: String,
    pub headers: Vec<NameValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_base64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub redirect: Redirect,
}

/// The command carries the request's secrets: `Debug` shows the method,
/// the URL's origin and sizes only.
impl fmt::Debug for FetchCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let origin = url::Url::parse(&self.url)
            .map(|u| u.origin().ascii_serialization())
            .unwrap_or_else(|_| "<invalid url>".into());
        f.debug_struct("FetchCommand")
            .field("id", &self.id)
            .field("method", &self.method)
            .field("origin", &origin)
            .field("headers", &self.headers.len())
            .field(
                "body_base64_len",
                &self.body_base64.as_ref().map(String::len),
            )
            .finish_non_exhaustive()
    }
}

/// `fetch`'s `redirect` option.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Redirect {
    Follow,
    Manual,
}

/// The `result` of a `fetch`.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchResult {
    pub status: u16,
    #[serde(default)]
    pub status_text: String,
    /// The final URL.
    pub url: String,
    #[serde(default)]
    pub redirected: bool,
    /// The headers the page can read.
    #[serde(default)]
    pub headers: Vec<NameValue>,
    #[serde(default)]
    pub body_base64: String,
    #[serde(default)]
    pub body_truncated: bool,
    #[serde(default)]
    pub duration_ms: f64,
    /// The tab the fetch ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<i64>,
}

impl fmt::Debug for FetchResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchResult")
            .field("status", &self.status)
            .field("headers", &self.headers.len())
            .field("body_base64_len", &self.body_base64.len())
            .finish_non_exhaustive()
    }
}

/// A request captured by the extension, before the daemon masks it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct RawCapture {
    /// `chrome.webRequest`'s request id.
    #[serde(default)]
    pub request_id: String,
    /// When the request started, in Unix milliseconds.
    #[serde(default)]
    pub ts_ms: f64,
    pub method: String,
    pub url: String,
    /// The URL of the page that made the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_url: Option<String>,
    #[serde(default)]
    pub resource_type: String,
    #[serde(default)]
    pub request_headers: Vec<NameValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// `utf8` or `base64`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_encoding: Option<String>,
    /// Why the extension sent no body although the request had one (too
    /// large, a file part, …).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_omitted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default)]
    pub response_headers: Vec<NameValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// The response body as text (CDP captures only; masked on arrival).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// Why the response body is missing (too large, binary).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body_omitted: Option<String>,
    /// Where it came from: `extension` (default) or `cdp:<session>`. Set
    /// by the daemon, never trusted from the extension.
    #[serde(skip)]
    pub source: Option<String>,
}

impl fmt::Debug for RawCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawCapture")
            .field("method", &self.method)
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// One browser cookie. A credential: `Debug` never shows the value.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    #[serde(default = "root_path")]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    #[serde(default)]
    pub http_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub same_site: Option<String>,
    /// Expiry in Unix seconds; `None` for a session cookie.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<f64>,
}

fn root_path() -> String {
    "/".to_owned()
}

impl fmt::Debug for Cookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cookie")
            .field("name", &self.name)
            .field("value", &"••••")
            .field("domain", &self.domain)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_types_parse_as_unknown() {
        let msg: ToDaemon = serde_json::from_value(json!({"type": "later", "x": 1})).unwrap();
        assert!(matches!(msg, ToDaemon::Unknown));
    }

    #[test]
    fn messages_round_trip() {
        let hello: ToDaemon = serde_json::from_value(json!({
            "type": "hello", "protocol": 1,
            "extension": {"id": DEV_EXTENSION_ID, "version": "0.1.0"}
        }))
        .unwrap();
        let ToDaemon::Hello { extension, .. } = hello else {
            panic!("not a hello");
        };
        assert_eq!(extension.user_agent, "");

        let get = ToExtension::CookiesGet {
            id: "1".into(),
            domain: "example.com".into(),
        };
        assert_eq!(
            serde_json::to_value(&get).unwrap(),
            json!({"type": "cookies.get", "id": "1", "domain": "example.com"})
        );
        let config = ToExtension::Config(PeerConfig::default());
        assert_eq!(
            serde_json::to_value(&config).unwrap(),
            json!({"type": "config", "domains": [],
                   "capture": {"active": false, "domains": [], "max_body_bytes": 0}})
        );
    }

    #[test]
    fn debug_hides_credentials() {
        let cookie = Cookie {
            name: "sid".into(),
            value: "s3cret".into(),
            domain: "example.com".into(),
            path: "/".into(),
            secure: true,
            http_only: true,
            same_site: None,
            expires: None,
        };
        let fetch = FetchCommand {
            id: "1".into(),
            url: "https://example.com/a?token=s3cret".into(),
            method: "GET".into(),
            headers: vec![NameValue {
                name: "Authorization".into(),
                value: "Bearer s3cret".into(),
            }],
            body_base64: None,
            timeout_ms: None,
            redirect: Redirect::Follow,
        };
        for text in [format!("{cookie:?}"), format!("{fetch:?}")] {
            assert!(!text.contains("s3cret"), "{text}");
        }
    }

    #[test]
    fn extension_ids() {
        for id in builtin_extension_ids() {
            assert!(is_extension_id(id), "{id}");
        }
        assert!(is_builtin_extension_id(DEV_EXTENSION_ID));
        assert!(is_builtin_extension_id("cjggagjjhddnbcmflnhbbcfefbmchclf"));
        assert_eq!(builtin_extension_ids().count(), 2);
        assert!(!is_builtin_extension_id("abcdefghijklmnopabcdefghijklmnop"));
        assert!(is_extension_id(DEV_EXTENSION_ID));
        assert!(!is_extension_id("abc"));
        assert_eq!(
            extension_id_of(&extension_origin(DEV_EXTENSION_ID)),
            Some(DEV_EXTENSION_ID)
        );
        assert_eq!(extension_id_of("https://example.com/"), None);
    }
}
