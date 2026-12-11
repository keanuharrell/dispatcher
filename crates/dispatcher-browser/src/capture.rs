//! Captured requests: masked on arrival, kept in memory, convertible into
//! workspace requests (ARCHITECTURE.md §8c, "Capture").

use std::collections::VecDeque;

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
}

/// Header names whose values are credentials even though
/// [`is_sensitive_key`] doesn't recognize them.
const EXTRA_SENSITIVE_HEADERS: &[&str] =
    &["x-api-key", "api-key", "x-auth", "x-amz-security-token"];

/// Whether a header's value must be masked.
pub fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_sensitive_key(&lower) || EXTRA_SENSITIVE_HEADERS.contains(&lower.as_str())
}

fn mask_headers(headers: Vec<NameValue>) -> Vec<NameValue> {
    headers
        .into_iter()
        .map(|h| {
            if is_sensitive_header(&h.name) {
                NameValue {
                    name: h.name,
                    value: REDACTED.to_owned(),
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
    if url.query().is_none() || !url.query_pairs().any(|(k, _)| is_sensitive_key(&k)) {
        return raw.to_owned();
    }
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .map(|(k, v)| {
            let v = if is_sensitive_key(&k) {
                REDACTED.to_owned()
            } else {
                v.into_owned()
            };
            (k.into_owned(), v)
        })
        .collect();
    url.query_pairs_mut().clear().extend_pairs(pairs);
    url.into()
}

fn header<'a>(headers: &'a [NameValue], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

fn mask_body(body: String, content_type: Option<&str>) -> String {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    if ct.contains("json")
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&body)
    {
        let masked = redact(&value);
        if masked != value {
            return serde_json::to_string(&masked).unwrap_or(body);
        }
        return body;
    }
    if ct.contains("x-www-form-urlencoded") {
        let pairs: Vec<(String, String)> = form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        if pairs.iter().any(|(k, _)| is_sensitive_key(k)) {
            return form_urlencoded::Serializer::new(String::new())
                .extend_pairs(pairs.into_iter().map(|(k, v)| {
                    let v = if is_sensitive_key(&k) {
                        REDACTED.to_owned()
                    } else {
                        v
                    };
                    (k, v)
                }))
                .finish();
        }
    }
    body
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
        let request_body = match (raw.request_body, raw.body_encoding.as_deref()) {
            (Some(body), Some("base64")) => Some(body),
            (Some(body), _) => Some(mask_body(body, content_type.as_deref())),
            (None, _) => None,
        };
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
            body_encoding: raw.body_encoding,
            status: raw.status,
            response_headers: mask_headers(raw.response_headers),
            error: raw.error,
            duration_ms: raw.duration_ms,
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

    fn body(&self) -> Option<Body> {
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
/// credentials, nor `Content-Type` (the body type sets it).
fn keep_header(h: &NameValue) -> bool {
    const DROP: &[&str] = &[
        "host",
        "content-length",
        "content-type",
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
            status: Some(200),
            response_headers: vec![nv("Set-Cookie", "sid=s3cret; HttpOnly")],
            error: None,
            duration_ms: Some(12.5),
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
        assert_eq!(
            header(&c.request_headers, "accept"),
            Some("application/json")
        );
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
