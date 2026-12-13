//! Captured requests: masked on arrival, kept in memory, convertible into
//! workspace requests (ARCHITECTURE.md §8c, "Capture").

use std::collections::VecDeque;
use std::io::Read;

use base64::Engine as _;

use dispatcher_core::action::{REDACTED, is_sensitive_key, redact};
use dispatcher_core::actions::{KeyValueOp, RequestPatch};
use dispatcher_core::{Body, KeyValue, Method};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::config::covers;
use crate::wire::{NameValue, RawCapture};

/// Default number of captures kept.
pub const DEFAULT_MAX_CAPTURES: usize = 500;
/// The most captures `browser.capture.start` may ask to keep.
pub const MAX_CAPTURES_LIMIT: usize = 5_000;
/// Request bodies the extension sends at most (larger ones are dropped).
pub const MAX_CAPTURE_BODY_BYTES: u64 = 256 * 1024;
/// The most a `Content-Encoding` body may decode to; larger ones (and
/// decompression bombs) are dropped with a reason.
pub const MAX_DECODED_BODY_BYTES: u64 = 1024 * 1024;

/// A captured request, with credentials masked as `••••`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Capture {
    /// Pass to browser.capture.save.
    pub id: String,
    /// When the request started, in Unix milliseconds.
    pub ts_ms: u64,
    pub method: String,
    /// The URL; values of sensitive query parameters are masked.
    pub url: String,
    /// The URL's host.
    pub host: String,
    /// The page that made the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_url: Option<String>,
    /// `xmlhttprequest` (includes fetch), `other`, …
    pub resource_type: String,
    /// Request headers; credential values (Cookie, Authorization, …) are masked.
    pub request_headers: Vec<NameValue>,
    /// The request body (text, or base64 when `body_encoding` is `base64`);
    /// sensitive JSON and form fields are masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_encoding: Option<String>,
    /// The `Content-Encoding` (`gzip`, `deflate`, `br`) the page sent the
    /// body with; `request_body` is the decoded body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_decoded_from: Option<String>,
    /// Why the request body is missing although the request had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_omitted: Option<String>,
    /// The response status, if a response arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Response headers; credential values (Set-Cookie, …) are masked.
    pub response_headers: Vec<NameValue>,
    /// The network error, if the request failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    /// The response body as text, sensitive JSON and form fields masked
    /// (captures from a CDP session only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// Why the response body is missing (too large, binary).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body_omitted: Option<String>,
    /// `extension`, or `cdp:<session>` for a Dispatcher browser session.
    pub source: String,
}

/// Header names whose values are credentials even though
/// [`is_sensitive_key`] doesn't recognize them. Identifiers that aren't
/// credentials (`X-Goog-Visitor-Id`, `X-Goog-AuthUser`) are kept.
const EXTRA_SENSITIVE_HEADERS: &[&str] = &[
    "x-api-key",
    "api-key",
    "x-auth",
    "x-amz-security-token",
    "x-goog-api-key",
];

/// Field, parameter and header names that are credentials beyond
/// [`is_sensitive_key`]'s fragments, matched whole (after lowercasing and
/// `-` → `_`): short words that would match too much as fragments.
const EXTRA_SENSITIVE_NAMES: &[&str] = &[
    "pwd",
    "passwd",
    "pass",
    "otp",
    "code",
    "pin",
    "sid",
    "sig",
    "signature",
    "csrf",
    "xsrf",
    "mfa_code",
    "totp",
    "x_csrf",
    "x_xsrf",
];

/// Fragments that make a name a credential wherever they appear.
const EXTRA_SENSITIVE_FRAGMENTS: &[&str] = &[
    "session",
    "csrf",
    "xsrf",
    "refresh_token",
    "client_secret",
    "signature",
    "passcode",
    "passwd",
];

/// Whether a captured field, query parameter or header named `name` holds
/// a credential: [`is_sensitive_key`], plus capture's own names (`pwd`,
/// `otp`, `code`, `pin`, `sid`, `sig`, …) and fragments (`session`,
/// `csrf`, `xsrf`, `client_secret`, …). Captures see whatever a page
/// sends, so they mask more than Dispatcher's own redaction.
pub fn is_capture_sensitive_key(name: &str) -> bool {
    let lower = name.to_ascii_lowercase().replace('-', "_");
    is_sensitive_key(&lower)
        || EXTRA_SENSITIVE_NAMES.contains(&lower.as_str())
        || EXTRA_SENSITIVE_FRAGMENTS.iter().any(|f| lower.contains(f))
}

/// Whether a header's value must be masked.
pub fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_capture_sensitive_key(&lower) || EXTRA_SENSITIVE_HEADERS.contains(&lower.as_str())
}

/// Query parameters and fields that hold JSON (GraphQL's `variables` and
/// `extensions`): masked inside with the same key rules.
const JSON_PARAMS: &[&str] = &["variables", "extensions"];

/// Masks credential values in a JSON value, in place: [`redact`]'s rules,
/// plus [`is_capture_sensitive_key`] for any scalar (`"pin": 1234`) or
/// nested value under such a key, and name/value pairs with such a name.
/// GraphQL `variables` given as a JSON string are parsed and masked too.
fn mask_json(value: &mut serde_json::Value) {
    use serde_json::Value;
    *value = redact(value);
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                let pair_name = map
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(is_capture_sensitive_key);
                for (key, v) in map.iter_mut() {
                    let sensitive = is_capture_sensitive_key(key) || (pair_name && key == "value");
                    if sensitive && !v.is_null() && v.as_str() != Some(REDACTED) {
                        *v = Value::String(REDACTED.to_owned());
                    } else if JSON_PARAMS.contains(&key.as_str())
                        && let Value::String(text) = v
                        && let Ok(mut inner) = serde_json::from_str::<Value>(text)
                    {
                        walk(&mut inner);
                        if let Ok(masked) = serde_json::to_string(&inner) {
                            *text = masked;
                        }
                    } else {
                        walk(v);
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(value);
}

/// A query or form value: masked whole when its name is sensitive, masked
/// inside when it is GraphQL JSON.
fn mask_param(name: &str, value: String) -> String {
    if is_capture_sensitive_key(name) {
        return REDACTED.to_owned();
    }
    if JSON_PARAMS.contains(&name)
        && let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&value)
    {
        let before = json.clone();
        mask_json(&mut json);
        if json != before {
            return serde_json::to_string(&json).unwrap_or(value);
        }
    }
    value
}

/// The masked value of a sensitive header: `••••`, keeping the scheme of
/// an `Authorization` value (`Bearer ••••`), so a saved request can say
/// `Bearer {{token}}`. Only a short, plain scheme word is kept.
fn masked_value(name: &str, value: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if (lower == "authorization" || lower == "proxy-authorization")
        && let Some((scheme, rest)) = value.split_once(' ')
        && !rest.trim().is_empty()
        && (1..=20).contains(&scheme.len())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return format!("{scheme} {REDACTED}");
    }
    REDACTED.to_owned()
}

fn mask_headers(headers: Vec<NameValue>) -> Vec<NameValue> {
    headers
        .into_iter()
        .map(|h| {
            if is_sensitive_header(&h.name) {
                NameValue {
                    value: masked_value(&h.name, &h.value),
                    name: h.name,
                }
            } else {
                h
            }
        })
        .collect()
}

/// Masks the values of sensitive query parameters, keeping everything else
/// byte for byte.
fn mask_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return raw.to_owned();
    };
    if url.query().is_none() {
        return raw.to_owned();
    }
    let pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let masked: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.clone(), mask_param(k, v.clone())))
        .collect();
    if masked == pairs {
        return raw.to_owned();
    }
    url.query_pairs_mut().clear().extend_pairs(masked);
    url.into()
}

fn header<'a>(headers: &'a [NameValue], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

/// Masks credentials in a body: JSON whatever its content type says
/// (pages send JSON as `text/plain` to skip CORS preflights), form fields,
/// GraphQL variables included.
fn mask_body(body: String, content_type: Option<&str>) -> String {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    let trimmed = body.trim_start();
    if (ct.contains("json") || trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&body)
    {
        let mut masked = value.clone();
        mask_json(&mut masked);
        if masked != value {
            return serde_json::to_string(&masked).unwrap_or(body);
        }
        return body;
    }
    if ct.contains("x-www-form-urlencoded") {
        let pairs: Vec<(String, String)> = form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let masked: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.clone(), mask_param(k, v.clone())))
            .collect();
        if masked != pairs {
            return form_urlencoded::Serializer::new(String::new())
                .extend_pairs(masked)
                .finish();
        }
    }
    body
}

/// Content codings in the order they were applied, without `identity`.
fn content_codings(headers: &[NameValue]) -> Vec<String> {
    header(headers, "content-encoding")
        .unwrap_or("")
        .split(',')
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty() && c != "identity")
        .collect()
}

/// Reads at most [`MAX_DECODED_BODY_BYTES`] from `reader`.
fn read_capped(mut reader: impl Read, coding: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    reader
        .by_ref()
        .take(MAX_DECODED_BODY_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| format!("it could not be decoded as {coding}: {e}"))?;
    if out.len() as u64 > MAX_DECODED_BODY_BYTES {
        return Err(format!(
            "it decodes to more than {} KiB",
            MAX_DECODED_BODY_BYTES / 1024
        ));
    }
    Ok(out)
}

/// Whether `bytes` start with a zlib header (RFC 1950: method 8, check bits).
fn is_zlib(bytes: &[u8]) -> bool {
    matches!(bytes, [cmf, flg, ..] if cmf & 0x0f == 8 && (u16::from(*cmf) << 8 | u16::from(*flg)) % 31 == 0)
}

/// Undoes one content coding.
fn decode_coding(bytes: &[u8], coding: &str) -> Result<Vec<u8>, String> {
    match coding {
        "gzip" | "x-gzip" => read_capped(flate2::read::MultiGzDecoder::new(bytes), coding),
        // HTTP's `deflate` is zlib-wrapped, but some clients send raw
        // deflate (CompressionStream's `deflate-raw`): tell them apart by
        // the zlib header.
        "deflate" if is_zlib(bytes) => read_capped(flate2::read::ZlibDecoder::new(bytes), coding),
        "deflate" => read_capped(flate2::read::DeflateDecoder::new(bytes), coding),
        "br" => read_capped(brotli_decompressor::Decompressor::new(bytes, 4096), coding),
        other => Err(format!("its Content-Encoding `{other}` is not supported")),
    }
}

/// Decodes a base64 body sent with `codings` (in the order applied) into
/// text. The error says why it can't be kept.
fn decode_body(base64: &str, codings: &[String]) -> Result<String, String> {
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(base64)
        .map_err(|_| "it was not valid base64".to_owned())?;
    for coding in codings.iter().rev() {
        bytes = decode_coding(&bytes, coding)?;
    }
    String::from_utf8(bytes).map_err(|_| "it decodes to binary data, not text".to_owned())
}

/// At most 200 characters of a reason the extension sent.
fn short(reason: String) -> String {
    if reason.chars().count() <= 200 {
        reason
    } else {
        reason.chars().take(200).collect()
    }
}

impl Capture {
    /// Masks `raw`. Returns `None` for a request without a valid http(s) URL.
    pub fn from_raw(id: String, raw: RawCapture) -> Option<Self> {
        let url = url::Url::parse(&raw.url).ok()?;
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let content_type = header(&raw.request_headers, "content-type").map(str::to_owned);
        let codings = content_codings(&raw.request_headers);
        let mut body_omitted = raw.body_omitted.map(short);
        let mut body_decoded_from = None;
        let mut body_encoding = raw.body_encoding;
        let request_body = match raw.request_body {
            None => None,
            // A compressed body: decode it so it can be masked and saved.
            // One that can't be decoded is dropped rather than kept as
            // opaque (and unmasked) bytes.
            Some(body) if body_encoding.as_deref() == Some("base64") && !codings.is_empty() => {
                match decode_body(&body, &codings) {
                    Ok(text) => {
                        body_decoded_from = Some(codings.join(", "));
                        body_encoding = Some("utf8".into());
                        Some(mask_body(text, content_type.as_deref()))
                    }
                    Err(reason) => {
                        body_omitted = Some(reason);
                        body_encoding = None;
                        None
                    }
                }
            }
            Some(body) if body_encoding.as_deref() == Some("base64") => Some(body),
            Some(body) => Some(mask_body(body, content_type.as_deref())),
        };
        let response_type = header(&raw.response_headers, "content-type").map(str::to_owned);
        Some(Self {
            id,
            ts_ms: if raw.ts_ms.is_finite() && raw.ts_ms > 0.0 {
                raw.ts_ms as u64
            } else {
                0
            },
            method: raw.method.to_ascii_uppercase(),
            url: mask_url(&raw.url),
            host,
            tab_url: raw.tab_url.map(|u| mask_url(&u)),
            resource_type: raw.resource_type,
            request_headers: mask_headers(raw.request_headers),
            request_body,
            body_encoding,
            body_decoded_from,
            body_omitted,
            status: raw.status,
            response_headers: mask_headers(raw.response_headers),
            error: raw.error,
            duration_ms: raw.duration_ms,
            response_body: raw
                .response_body
                .map(|body| mask_body(body, response_type.as_deref())),
            response_body_omitted: raw.response_body_omitted.map(short),
            source: raw.source.unwrap_or_else(|| "extension".to_owned()),
        })
    }

    /// A display name: `GET /api/users`.
    pub fn default_name(&self) -> String {
        let path = url::Url::parse(&self.url)
            .map(|u| u.path().to_owned())
            .unwrap_or_else(|_| "/".into());
        format!("{} {path}", self.method)
    }

    /// The patch that turns a new, empty request into this capture: method,
    /// URL, the headers worth keeping and the body.
    pub fn to_patch(&self) -> RequestPatch {
        let headers: Vec<KeyValue> = self
            .request_headers
            .iter()
            .filter(|h| keep_header(h))
            .map(|h| KeyValue::new(&h.name, &h.value))
            .collect();
        RequestPatch {
            method: Method::new(&self.method).ok(),
            url: Some(self.url.clone()),
            headers: if headers.is_empty() {
                Vec::new()
            } else {
                vec![KeyValueOp::ReplaceAll { items: headers }]
            },
            body: self.body(),
            ..RequestPatch::default()
        }
    }

    /// What the saved request lacks, for the person saving it.
    pub fn save_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(reason) = &self.body_omitted {
            warnings.push(format!(
                "the request body was not captured ({reason}); the saved request has no body"
            ));
        } else if self.body_encoding.as_deref() == Some("base64") {
            let size = self.request_body.as_deref().map_or(0, |b| b.len() / 4 * 3);
            warnings.push(format!(
                "the request body is binary (about {size} bytes) and was not saved; the saved request has no body"
            ));
        } else if self.request_body.is_none()
            && !matches!(self.method.as_str(), "GET" | "HEAD" | "OPTIONS")
            && let Some(ct) = header(&self.request_headers, "content-type")
        {
            warnings.push(format!(
                "the request had a body (Content-Type: {ct}) but the browser did not report it; the saved request has no body"
            ));
        }
        warnings
    }

    pub(crate) fn body(&self) -> Option<Body> {
        let content = self.request_body.as_ref()?;
        if self.body_encoding.as_deref() == Some("base64") {
            return None;
        }
        let content_type = header(&self.request_headers, "content-type");
        let lower = content_type
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if lower.contains("json") && serde_json::from_str::<serde_json::Value>(content).is_ok() {
            return Some(Body::Json {
                content: content.clone(),
            });
        }
        if lower.contains("x-www-form-urlencoded") {
            return Some(Body::Form {
                fields: form_urlencoded::parse(content.as_bytes())
                    .map(|(k, v)| KeyValue::new(k, v))
                    .collect(),
            });
        }
        Some(Body::Text {
            content: content.clone(),
            content_type: content_type.map(str::to_owned),
        })
    }
}

/// Headers the browser controls, or that only make sense for one
/// connection, are not copied into a saved request. Neither are masked
/// credentials, nor `Content-Type` (the body type sets it), nor
/// `Content-Encoding` and `Content-Length`: the saved body is the decoded
/// one, or none, and Dispatcher sends it plain.
pub(crate) fn keep_header(h: &NameValue) -> bool {
    const DROP: &[&str] = &[
        "host",
        "content-length",
        "content-encoding",
        "content-type",
        "x-client-data",
        "connection",
        "keep-alive",
        "transfer-encoding",
        "te",
        "upgrade",
        "accept-encoding",
        "priority",
        "cookie",
        "user-agent",
    ];
    let name = h.name.to_ascii_lowercase();
    !(DROP.contains(&name.as_str())
        || name.starts_with("sec-")
        || name.starts_with(':')
        || h.value == REDACTED
        || is_sensitive_header(&name))
}

/// Whether `host` is covered by the capture filter (`domains` empty: all).
pub fn in_filter(domains: &[String], host: &str) -> bool {
    domains.is_empty() || domains.iter().any(|d| covers(d, host))
}

/// The capture state and buffer.
#[derive(Debug, Default)]
pub struct CaptureBuffer {
    pub active: bool,
    pub domains: Vec<String>,
    pub max: usize,
    items: VecDeque<Capture>,
    next_id: u64,
}

impl CaptureBuffer {
    pub fn start(&mut self, domains: Vec<String>, max: usize) {
        self.active = true;
        self.domains = domains;
        self.max = max.clamp(1, MAX_CAPTURES_LIMIT);
        self.trim();
    }

    pub fn stop(&mut self) {
        self.active = false;
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn clear(&mut self) -> usize {
        let n = self.items.len();
        self.items.clear();
        n
    }

    /// Masks and stores what arrived. Ignored while capture is off, and
    /// for hosts outside the filter. Returns how many were kept.
    pub fn ingest(&mut self, raws: Vec<RawCapture>) -> usize {
        if !self.active {
            return 0;
        }
        let mut kept = 0;
        for raw in raws {
            self.next_id += 1;
            let Some(capture) = Capture::from_raw(format!("c{}", self.next_id), raw) else {
                continue;
            };
            if !in_filter(&self.domains, &capture.host) {
                continue;
            }
            self.items.push_back(capture);
            kept += 1;
        }
        self.trim();
        kept
    }

    fn trim(&mut self) {
        let max = if self.max == 0 {
            DEFAULT_MAX_CAPTURES
        } else {
            self.max
        };
        while self.items.len() > max {
            self.items.pop_front();
        }
    }

    pub fn get(&self, id: &str) -> Option<&Capture> {
        self.items.iter().find(|c| c.id == id)
    }

    /// The newest `limit` captures after `after` (an id), optionally for one
    /// domain, oldest first.
    pub fn list(&self, limit: usize, after: Option<&str>, domain: Option<&str>) -> Vec<Capture> {
        let start = after
            .and_then(|id| self.items.iter().position(|c| c.id == id))
            .map_or(0, |i| i + 1);
        let matching: Vec<&Capture> = self
            .items
            .iter()
            .skip(start)
            .filter(|c| domain.is_none_or(|d| covers(d, &c.host)))
            .collect();
        let skip = matching.len().saturating_sub(limit);
        matching.into_iter().skip(skip).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nv(name: &str, value: &str) -> NameValue {
        NameValue {
            name: name.into(),
            value: value.into(),
        }
    }

    fn raw(url: &str) -> RawCapture {
        RawCapture {
            request_id: "1".into(),
            ts_ms: 1_700_000_000_000.0,
            method: "post".into(),
            url: url.into(),
            tab_url: None,
            resource_type: "xmlhttprequest".into(),
            request_headers: vec![
                nv("Cookie", "sid=s3cret"),
                nv("Authorization", "Bearer s3cret"),
                nv("X-API-Key", "s3cret"),
                nv("Content-Type", "application/json"),
                nv("Accept", "application/json"),
                nv("Sec-Fetch-Mode", "cors"),
            ],
            request_body: Some(r#"{"user":"ada","password":"s3cret"}"#.into()),
            body_encoding: Some("utf8".into()),
            body_omitted: None,
            status: Some(200),
            response_headers: vec![nv("Set-Cookie", "sid=s3cret; HttpOnly")],
            error: None,
            duration_ms: Some(12.5),
            response_body: None,
            response_body_omitted: None,
            source: None,
        }
    }

    #[test]
    fn credentials_are_masked_on_arrival() {
        let c = Capture::from_raw(
            "c1".into(),
            raw("https://api.example.com/login?access_token=s3cret&page=2"),
        )
        .unwrap();
        let text = serde_json::to_string(&c).unwrap();
        assert!(!text.contains("s3cret"), "{text}");
        assert_eq!(c.method, "POST");
        assert_eq!(c.host, "api.example.com");
        assert!(c.url.contains("page=2"));
        // The scheme stays, so a saved request can say `Bearer {{token}}`.
        assert_eq!(
            header(&c.request_headers, "authorization"),
            Some("Bearer ••••")
        );
        assert_eq!(header(&c.request_headers, "cookie"), Some(REDACTED));
        assert_eq!(
            header(&c.request_headers, "accept"),
            Some("application/json")
        );
    }

    #[test]
    fn response_bodies_are_masked_and_sources_recorded() {
        let mut r = raw("https://api.example.com/login");
        r.response_headers = vec![nv("Content-Type", "application/json")];
        r.response_body = Some(r#"{"access_token":"s3cret","user":"ada"}"#.into());
        r.source = Some("cdp:s1".into());
        let c = Capture::from_raw("c1".into(), r).unwrap();
        let body = c.response_body.as_deref().unwrap();
        assert!(!body.contains("s3cret") && body.contains("ada"), "{body}");
        assert_eq!(c.source, "cdp:s1");
        let c = Capture::from_raw("c2".into(), raw("https://api.example.com/")).unwrap();
        assert_eq!(c.source, "extension");
    }

    #[test]
    fn capture_masks_more_names_graphql_variables_and_plain_text_json() {
        for key in [
            "pwd",
            "passwd",
            "otp",
            "code",
            "pin",
            "session_id",
            "sid",
            "csrf",
            "xsrf",
            "refresh_token",
            "client_secret",
            "signature",
            "sig",
            "X-CSRF-Token",
            "X-Session",
        ] {
            assert!(is_capture_sensitive_key(key), "{key}");
        }
        for key in ["page", "country_code", "name", "pinned_at", "signed"] {
            assert!(!is_capture_sensitive_key(key), "{key}");
        }
        // GraphQL over POST, JSON sent as text/plain, numbers masked too.
        let body = mask_body(
            r#"{"query":"mutation L($otp:Int){x}","variables":{"user":"ada","otp":123456,"input":{"pwd":"s3cret"}}}"#.into(),
            Some("text/plain;charset=UTF-8"),
        );
        assert!(
            !body.contains("123456") && !body.contains("s3cret"),
            "{body}"
        );
        assert!(body.contains("ada") && body.contains("mutation"), "{body}");
        // GraphQL over GET: `variables` is JSON in the query string.
        let url = mask_url(
            "https://app.test/graphql?query=q&variables=%7B%22code%22%3A%22s3cret%22%2C%22id%22%3A7%7D&sig=s3cret",
        );
        assert!(!url.contains("s3cret"), "{url}");
        let variables = url::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "variables")
            .unwrap()
            .1
            .into_owned();
        assert_eq!(variables, r#"{"code":"••••","id":7}"#);
        // Form fields and name/value pairs.
        let form = mask_body(
            "user=ada&csrf_token=s3cret&pin=1234".into(),
            Some("application/x-www-form-urlencoded"),
        );
        assert!(!form.contains("s3cret") && !form.contains("1234"), "{form}");
        let pairs = mask_body(r#"[{"name":"X-Session","value":"s3cret"}]"#.into(), None);
        assert!(!pairs.contains("s3cret"), "{pairs}");
    }

    #[test]
    fn form_bodies_are_masked() {
        let body = mask_body(
            "user=ada&password=s3cret".into(),
            Some("application/x-www-form-urlencoded"),
        );
        assert!(
            !body.contains("s3cret") && body.contains("user=ada"),
            "{body}"
        );
    }

    #[test]
    fn patch_keeps_useful_headers_and_the_body() {
        let c = Capture::from_raw("c1".into(), raw("https://api.example.com/users")).unwrap();
        assert_eq!(c.default_name(), "POST /users");
        let patch = c.to_patch();
        assert_eq!(patch.method, Some(Method::post()));
        let [KeyValueOp::ReplaceAll { items }] = patch.headers.as_slice() else {
            panic!("{:?}", patch.headers);
        };
        let names: Vec<&str> = items.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["Accept"]);
        assert!(matches!(patch.body, Some(Body::Json { .. })));
    }

    fn compress(coding: &str, data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        match coding {
            "gzip" => {
                let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            "deflate" => {
                let mut e =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            "deflate-raw" => {
                let mut e =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            other => panic!("{other}"),
        }
    }

    /// A capture whose body was sent with `Content-Encoding: coding`, as the
    /// extension reports it (base64, since compressed bytes aren't UTF-8).
    fn encoded(coding: &str, bytes: &[u8]) -> RawCapture {
        let mut r = raw("https://www.youtube.com/youtubei/v1/next?prettyPrint=false");
        r.request_headers.extend([
            nv("Content-Encoding", coding),
            nv("Content-Length", &bytes.len().to_string()),
            nv("X-Goog-Visitor-Id", "Cgt2aXNpdG9y"),
            nv("X-Goog-Api-Key", "s3cret"),
            nv("X-Client-Data", "CJa2yQE="),
        ]);
        r.request_body = Some(base64::engine::general_purpose::STANDARD.encode(bytes));
        r.body_encoding = Some("base64".into());
        r
    }

    const JSON_BODY: &str =
        r#"{"context":{"client":{"hl":"en"}},"videoId":"abc","password":"s3cret"}"#;

    fn header_names(patch: &RequestPatch) -> Vec<String> {
        match patch.headers.as_slice() {
            [KeyValueOp::ReplaceAll { items }] => items.iter().map(|h| h.name.clone()).collect(),
            [] => Vec::new(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn compressed_bodies_are_decoded_masked_and_saved_plain() {
        for (coding, header_value) in [
            ("gzip", "gzip"),
            ("deflate", "deflate"),
            ("deflate-raw", "deflate"),
        ] {
            let raw = encoded(header_value, &compress(coding, JSON_BODY.as_bytes()));
            let c = Capture::from_raw("c1".into(), raw).unwrap();
            assert_eq!(
                c.body_decoded_from.as_deref(),
                Some(header_value),
                "{coding}"
            );
            assert_eq!(c.body_encoding.as_deref(), Some("utf8"));
            let body = c.request_body.as_deref().unwrap();
            assert!(body.contains(r#""videoId":"abc""#), "{coding}: {body}");
            assert!(!body.contains("s3cret"), "masked after decoding: {body}");
            assert!(!serde_json::to_string(&c).unwrap().contains("s3cret"));

            let patch = c.to_patch();
            let Some(Body::Json { content }) = &patch.body else {
                panic!("{coding}: {:?}", patch.body);
            };
            assert!(content.contains("videoId"));
            let names = header_names(&patch);
            assert_eq!(names, ["Accept", "X-Goog-Visitor-Id"], "{coding}");
            assert!(c.save_warnings().is_empty(), "{:?}", c.save_warnings());
        }
    }

    #[test]
    fn brotli_bodies_are_decoded() {
        let mut compressed = Vec::new();
        {
            use std::io::Write;
            let mut w = brotli::CompressorWriter::new(&mut compressed, 4096, 5, 22);
            w.write_all(JSON_BODY.as_bytes()).unwrap();
        }
        let c = Capture::from_raw("c1".into(), encoded("br", &compressed)).unwrap();
        assert_eq!(c.body_decoded_from.as_deref(), Some("br"));
        let body = c.request_body.as_deref().unwrap();
        assert!(
            body.contains("videoId") && !body.contains("s3cret"),
            "{body}"
        );

        let c = Capture::from_raw("c1".into(), encoded("br", b"not brotli")).unwrap();
        assert_eq!(c.request_body, None);
        assert!(c.body_omitted.as_deref().unwrap().contains("br"));
    }

    #[test]
    fn decoding_is_capped() {
        let big = vec![b'a'; MAX_DECODED_BODY_BYTES as usize + 1];
        let c = Capture::from_raw("c1".into(), encoded("gzip", &compress("gzip", &big))).unwrap();
        assert_eq!(c.request_body, None);
        assert_eq!(c.body_encoding, None);
        assert!(c.body_omitted.as_deref().unwrap().contains("1024 KiB"));
        let patch = c.to_patch();
        assert_eq!(patch.body, None);
        let names = header_names(&patch);
        assert!(
            !names
                .iter()
                .any(|n| n.eq_ignore_ascii_case("content-encoding")
                    || n.eq_ignore_ascii_case("content-length")),
            "{names:?}"
        );
        let deflated = encoded("deflate", &compress("deflate", &big));
        let c = Capture::from_raw("c2".into(), deflated).unwrap();
        assert!(c.body_omitted.as_deref().unwrap().contains("1024 KiB"));

        let c = Capture::from_raw("c1".into(), encoded("gzip", &compress("gzip", &big))).unwrap();
        let warnings = c.save_warnings();
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("not captured") && warnings[0].contains("KiB"),
            "{warnings:?}"
        );
    }

    #[test]
    fn undecodable_bodies_are_dropped_with_a_reason() {
        for (coding, bytes, expect) in [
            ("gzip", b"plainly not gzip".to_vec(), "gzip"),
            ("zstd", vec![1, 2, 3], "zstd"),
            ("gzip", compress("gzip", &[0xff, 0xfe, 0x00]), "binary"),
        ] {
            let c = Capture::from_raw("c1".into(), encoded(coding, &bytes)).unwrap();
            assert_eq!(c.request_body, None, "{coding}");
            let reason = c.body_omitted.as_deref().unwrap();
            assert!(reason.contains(expect), "{coding}: {reason}");
            assert!(c.save_warnings()[0].contains(reason));
        }
    }

    #[test]
    fn missing_bodies_are_explained() {
        // The extension said why.
        let mut r = raw("https://api.example.com/upload");
        r.request_body = None;
        r.body_encoding = None;
        r.body_omitted = Some("larger than the 256 KiB capture limit".into());
        let c = Capture::from_raw("c1".into(), r).unwrap();
        assert!(c.save_warnings()[0].contains("256 KiB"));

        // An older extension: no body, no reason, but a Content-Type.
        let mut r = raw("https://api.example.com/upload");
        r.request_body = None;
        r.body_encoding = None;
        let c = Capture::from_raw("c1".into(), r).unwrap();
        assert!(c.save_warnings()[0].contains("did not report"));

        // Binary bodies without a Content-Encoding are kept but not saved.
        let mut r = raw("https://api.example.com/upload");
        r.request_body = Some("/wCA".into());
        r.body_encoding = Some("base64".into());
        let c = Capture::from_raw("c1".into(), r).unwrap();
        assert_eq!(c.to_patch().body, None);
        assert!(c.save_warnings()[0].contains("binary"));

        // A GET without a body needs no warning.
        let mut r = raw("https://api.example.com/");
        r.method = "GET".into();
        r.request_body = None;
        assert!(
            Capture::from_raw("c1".into(), r)
                .unwrap()
                .save_warnings()
                .is_empty()
        );
    }

    #[test]
    fn google_api_keys_are_masked_and_identifiers_kept() {
        let c = Capture::from_raw("c1".into(), encoded("gzip", &compress("gzip", b"{}"))).unwrap();
        assert_eq!(header(&c.request_headers, "x-goog-api-key"), Some(REDACTED));
        assert_eq!(
            header(&c.request_headers, "x-goog-visitor-id"),
            Some("Cgt2aXNpdG9y")
        );
    }

    #[test]
    fn buffer_filters_trims_and_pages() {
        let mut buf = CaptureBuffer::default();
        assert_eq!(buf.ingest(vec![raw("https://example.com/")]), 0, "off");
        buf.start(vec!["example.com".into()], 2);
        let kept = buf.ingest(vec![
            raw("https://example.com/1"),
            raw("https://other.org/x"),
            raw("https://api.example.com/2"),
            raw("https://example.com/3"),
            raw("chrome://settings"),
        ]);
        assert_eq!(kept, 3);
        assert_eq!(buf.len(), 2, "trimmed to max");
        let all = buf.list(10, None, None);
        assert!(all[0].url.ends_with("/2") && all[1].url.ends_with("/3"));
        let after = buf.list(10, Some(&all[0].id), None);
        assert_eq!(after.len(), 1);
        assert_eq!(buf.list(1, None, Some("api.example.com")).len(), 1);
        assert!(buf.get(&all[1].id).is_some());
        assert_eq!(buf.clear(), 2);
    }
}
