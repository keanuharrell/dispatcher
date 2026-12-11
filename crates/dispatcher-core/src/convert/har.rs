//! Turning a HAR 1.2 log (browser devtools "Save all as HAR", proxies) into
//! requests.
//!
//! Each entry's request becomes a [`Request`]: method, URL (query split
//! into parameters), headers and body. Static assets (scripts, styles,
//! images, fonts, media), non-HTTP URLs (`data:`, `blob:`, extensions) and
//! WebSockets are skipped by default, and so are exact duplicates. HTTP/2
//! pseudo-headers and headers the transport sets itself (`Host`,
//! `Content-Length`, `Connection`, `Accept-Encoding`) are left out.
//! Credentials are left as they are here; [`super::CredentialScrubber`]
//! takes them out.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;

use super::{body_from, default_name, split_url};
use crate::model::{Body, KeyValue, Method, Request};

/// Which entries to import.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarFilter {
    /// Only these hosts (case-insensitive; `example.com` also matches its
    /// subdomains). Empty: every host.
    pub hosts: Vec<String>,
    /// Only these methods (case-insensitive). Empty: every method.
    pub methods: Vec<String>,
    /// Only entries whose response (or, without one, request) content type
    /// contains one of these, case-insensitively (`json` matches
    /// `application/json` and `application/problem+json`). Empty: any.
    pub content_types: Vec<String>,
    /// Keep scripts, styles, images, fonts and media.
    pub include_static: bool,
    /// Keep entries identical to an earlier one (method, URL and body).
    pub keep_duplicates: bool,
}

/// One imported entry.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportedEntry {
    /// The entry's index in the HAR log.
    pub index: usize,
    /// The request, named from its method and path.
    pub request: Request,
}

/// The result of reading a HAR log.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HarImport {
    /// Entries that passed the filter, in log order.
    pub entries: Vec<ImportedEntry>,
    /// How many entries the log has.
    pub total: usize,
    /// Skipped entries by reason: `static`, `scheme`, `websocket`, `host`,
    /// `method`, `content_type`, `duplicate`, `invalid`.
    pub skipped: BTreeMap<String, usize>,
    /// What was left out of imported entries.
    pub warnings: Vec<String>,
}

/// Why a HAR file can't be read.
#[derive(Debug, thiserror::Error)]
pub enum HarError {
    /// Not JSON, or not shaped like a HAR log.
    #[error("not a HAR file: {0}")]
    Parse(#[from] serde_json::Error),
}

#[derive(Deserialize)]
struct Har {
    log: Log,
}

#[derive(Deserialize)]
struct Log {
    #[serde(default)]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
struct Entry {
    request: HarRequest,
    #[serde(default)]
    response: Option<HarResponse>,
    /// Chrome's resource type: `document`, `xhr`, `fetch`, `script`, ...
    #[serde(default, rename = "_resourceType")]
    resource_type: Option<String>,
}

#[derive(Deserialize)]
struct HarRequest {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<NameValue>,
    #[serde(default, rename = "postData")]
    post_data: Option<PostData>,
}

#[derive(Deserialize)]
struct NameValue {
    name: String,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct PostData {
    #[serde(default, rename = "mimeType")]
    mime_type: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    params: Vec<Param>,
}

#[derive(Deserialize)]
struct Param {
    name: String,
    #[serde(default)]
    value: Option<String>,
    #[serde(default, rename = "fileName")]
    file_name: Option<String>,
}

#[derive(Deserialize)]
struct HarResponse {
    #[serde(default)]
    content: Option<Content>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default, rename = "mimeType")]
    mime_type: Option<String>,
}

const STATIC_RESOURCE_TYPES: &[&str] = &[
    "stylesheet",
    "script",
    "image",
    "font",
    "media",
    "manifest",
    "texttrack",
];

const STATIC_EXTENSIONS: &[&str] = &[
    "css", "js", "mjs", "map", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "avif", "bmp",
    "woff", "woff2", "ttf", "otf", "eot", "mp4", "webm", "mp3", "ogg", "wav", "m4a",
];

const STATIC_MIME_PREFIXES: &[&str] = &[
    "image/",
    "font/",
    "audio/",
    "video/",
    "text/css",
    "text/javascript",
    "application/javascript",
    "application/x-javascript",
    "application/font",
];

/// Headers a transport sets itself, or HTTP/2 framing.
fn is_dropped_header(name: &str) -> bool {
    name.starts_with(':')
        || ["host", "content-length", "connection", "accept-encoding"]
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h))
}

fn url_host(url: &str) -> Option<String> {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
}

fn url_extension(url: &str) -> Option<String> {
    let path = url::Url::parse(url).ok()?.path().to_owned();
    let last = path.rsplit('/').next()?;
    let (_, ext) = last.rsplit_once('.')?;
    Some(ext.to_ascii_lowercase())
}

impl Entry {
    fn response_type(&self) -> Option<&str> {
        self.response
            .as_ref()
            .and_then(|r| r.content.as_ref())
            .and_then(|c| c.mime_type.as_deref())
            .filter(|t| !t.is_empty())
    }

    fn is_static(&self) -> bool {
        if let Some(t) = &self.resource_type {
            return STATIC_RESOURCE_TYPES.contains(&t.to_ascii_lowercase().as_str());
        }
        if let Some(t) = self.response_type() {
            let t = t.to_ascii_lowercase();
            if STATIC_MIME_PREFIXES.iter().any(|p| t.starts_with(p)) {
                return true;
            }
        }
        url_extension(&self.request.url).is_some_and(|e| STATIC_EXTENSIONS.contains(&e.as_str()))
    }

    /// Why the filter rejects this entry, if it does.
    fn skip_reason(&self, filter: &HarFilter) -> Option<&'static str> {
        let url = &self.request.url;
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("ws://") || lower.starts_with("wss://") {
            return Some("websocket");
        }
        if !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Some("scheme");
        }
        if self
            .resource_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("websocket"))
        {
            return Some("websocket");
        }
        if !filter.include_static && self.is_static() {
            return Some("static");
        }
        if !filter.hosts.is_empty() {
            let host = url_host(url).unwrap_or_default();
            let matches = filter.hosts.iter().any(|h| {
                let h = h.trim().trim_start_matches("*.").to_ascii_lowercase();
                host == h || host.ends_with(&format!(".{h}"))
            });
            if !matches {
                return Some("host");
            }
        }
        if !filter.methods.is_empty()
            && !filter
                .methods
                .iter()
                .any(|m| m.trim().eq_ignore_ascii_case(&self.request.method))
        {
            return Some("method");
        }
        if !filter.content_types.is_empty() {
            let content_type = self
                .response_type()
                .or_else(|| {
                    self.request
                        .post_data
                        .as_ref()
                        .map(|p| p.mime_type.as_str())
                })
                .unwrap_or_default()
                .to_ascii_lowercase();
            if !filter
                .content_types
                .iter()
                .any(|t| content_type.contains(&t.trim().to_ascii_lowercase()))
            {
                return Some("content_type");
            }
        }
        None
    }

    fn to_request(&self, warnings: &mut Vec<String>) -> Option<Request> {
        let method = Method::new(&self.request.method).ok()?;
        let mut headers: Vec<KeyValue> = self
            .request
            .headers
            .iter()
            .filter(|h| !is_dropped_header(&h.name))
            .map(|h| KeyValue::new(&h.name, &h.value))
            .collect();
        let body = match &self.request.post_data {
            None => Body::None,
            Some(post) => {
                if !post.mime_type.is_empty()
                    && !headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case("content-type"))
                {
                    headers.push(KeyValue::new("Content-Type", &post.mime_type));
                }
                match (&post.text, post.params.is_empty()) {
                    (Some(text), _) => body_from(text.clone(), &mut headers),
                    (None, false) if post.params.iter().all(|p| p.file_name.is_none()) => {
                        headers.retain(|h| !h.name.eq_ignore_ascii_case("content-type"));
                        Body::Form {
                            fields: post
                                .params
                                .iter()
                                .map(|p| {
                                    KeyValue::new(&p.name, p.value.clone().unwrap_or_default())
                                })
                                .collect(),
                        }
                    }
                    (None, false) => {
                        let message =
                            "multipart file uploads are not supported yet; their bodies were left out"
                                .to_owned();
                        if !warnings.contains(&message) {
                            warnings.push(message);
                        }
                        Body::None
                    }
                    (None, true) => Body::None,
                }
            }
        };
        let (url, query) = split_url(&self.request.url);
        let mut request = Request::new(default_name(method.as_str(), &url), method, url);
        request.query = query;
        request.headers = headers;
        request.body = body;
        Some(request)
    }

    fn dedupe_key(&self) -> (String, String, String) {
        let body = self
            .request
            .post_data
            .as_ref()
            .and_then(|p| p.text.clone())
            .unwrap_or_default();
        (
            self.request.method.to_ascii_uppercase(),
            self.request.url.clone(),
            body,
        )
    }
}

/// Reads a HAR log and converts the entries that pass `filter`.
pub fn from_har(json: &str, filter: &HarFilter) -> Result<HarImport, HarError> {
    let har: Har = serde_json::from_str(json)?;
    let mut out = HarImport {
        total: har.log.entries.len(),
        ..HarImport::default()
    };
    let mut seen = HashSet::new();
    for (index, entry) in har.log.entries.iter().enumerate() {
        let mut reason = entry.skip_reason(filter);
        if reason.is_none() && !filter.keep_duplicates && !seen.insert(entry.dedupe_key()) {
            reason = Some("duplicate");
        }
        let request = match reason {
            Some(_) => None,
            None => {
                let request = entry.to_request(&mut out.warnings);
                if request.is_none() {
                    reason = Some("invalid");
                }
                request
            }
        };
        match (reason, request) {
            (None, Some(request)) => out.entries.push(ImportedEntry { index, request }),
            (reason, _) => {
                *out.skipped
                    .entry(reason.unwrap_or("invalid").to_owned())
                    .or_default() += 1;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn har(entries: serde_json::Value) -> String {
        json!({ "log": { "version": "1.2", "creator": { "name": "t", "version": "1" }, "entries": entries } })
            .to_string()
    }

    fn entry(method: &str, url: &str, resource_type: &str, mime: &str) -> serde_json::Value {
        json!({
            "request": { "method": method, "url": url, "headers": [], "queryString": [] },
            "response": { "status": 200, "content": { "mimeType": mime } },
            "_resourceType": resource_type,
        })
    }

    #[test]
    fn filters_static_duplicates_and_schemes() {
        let text = har(json!([
            entry("GET", "https://app.io/", "document", "text/html"),
            entry("GET", "https://app.io/app.js", "script", "text/javascript"),
            entry("GET", "https://cdn.io/logo.png", "image", "image/png"),
            entry(
                "GET",
                "https://api.app.io/v1/me",
                "fetch",
                "application/json"
            ),
            entry(
                "GET",
                "https://api.app.io/v1/me",
                "fetch",
                "application/json"
            ),
            entry("GET", "data:image/png;base64,xx", "image", "image/png"),
            entry("GET", "wss://app.io/socket", "websocket", ""),
            entry("BAD METHOD", "https://app.io/x", "fetch", ""),
        ]));
        let out = from_har(&text, &HarFilter::default()).unwrap();
        assert_eq!(out.total, 8);
        let ids: Vec<_> = out.entries.iter().map(|e| e.index).collect();
        assert_eq!(ids, [0, 3]);
        assert_eq!(out.skipped["static"], 2);
        assert_eq!(out.skipped["duplicate"], 1);
        assert_eq!(out.skipped["scheme"], 1);
        assert_eq!(out.skipped["websocket"], 1);
        assert_eq!(out.skipped["invalid"], 1);

        let all = HarFilter {
            include_static: true,
            keep_duplicates: true,
            ..HarFilter::default()
        };
        assert_eq!(from_har(&text, &all).unwrap().entries.len(), 5);
    }

    #[test]
    fn filters_by_host_method_and_content_type() {
        let text = har(json!([
            entry("GET", "https://api.app.io/a", "fetch", "application/json"),
            entry(
                "POST",
                "https://app.io/b",
                "xhr",
                "application/problem+json"
            ),
            entry("GET", "https://other.io/c", "fetch", "text/html"),
        ]));
        let by_host = HarFilter {
            hosts: vec!["app.io".into()],
            ..HarFilter::default()
        };
        assert_eq!(from_har(&text, &by_host).unwrap().entries.len(), 2);
        let by_method = HarFilter {
            methods: vec!["post".into()],
            ..HarFilter::default()
        };
        assert_eq!(from_har(&text, &by_method).unwrap().entries[0].index, 1);
        let by_type = HarFilter {
            content_types: vec!["JSON".into()],
            ..HarFilter::default()
        };
        let out = from_har(&text, &by_type).unwrap();
        assert_eq!(out.entries.len(), 2);
        assert_eq!(out.skipped["content_type"], 1);
    }

    #[test]
    fn converts_headers_and_bodies() {
        let text = har(json!([
            {
                "request": {
                    "method": "POST",
                    "url": "https://api.app.io/v1/items?draft=true",
                    "headers": [
                        { "name": ":authority", "value": "api.app.io" },
                        { "name": "content-type", "value": "application/json" },
                        { "name": "content-length", "value": "9" },
                        { "name": "accept", "value": "*/*" },
                    ],
                    "postData": { "mimeType": "application/json", "text": "{\"a\":1}" },
                },
            },
            {
                "request": {
                    "method": "POST",
                    "url": "https://api.app.io/login",
                    "headers": [],
                    "postData": {
                        "mimeType": "application/x-www-form-urlencoded",
                        "params": [{ "name": "user", "value": "ada" }],
                    },
                },
            },
            {
                "request": {
                    "method": "POST",
                    "url": "https://api.app.io/upload",
                    "headers": [],
                    "postData": {
                        "mimeType": "multipart/form-data",
                        "params": [{ "name": "f", "fileName": "a.png" }],
                    },
                },
            },
        ]));
        let out = from_har(&text, &HarFilter::default()).unwrap();
        let json = &out.entries[0].request;
        assert_eq!(json.name, "POST /v1/items");
        assert_eq!(json.query, [KeyValue::new("draft", "true")]);
        assert_eq!(json.headers, [KeyValue::new("accept", "*/*")]);
        assert_eq!(
            json.body,
            Body::Json {
                content: "{\"a\":1}".into()
            }
        );
        assert_eq!(
            out.entries[1].request.body,
            Body::Form {
                fields: vec![KeyValue::new("user", "ada")]
            }
        );
        assert!(out.entries[2].request.body.is_none());
        assert_eq!(out.warnings.len(), 1);
    }

    #[test]
    fn rejects_non_har() {
        assert!(from_har("{}", &HarFilter::default()).is_err());
        assert!(from_har("nope", &HarFilter::default()).is_err());
        assert_eq!(
            from_har(r#"{"log":{}}"#, &HarFilter::default())
                .unwrap()
                .total,
            0
        );
    }
}
