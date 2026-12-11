//! Turning `Network.*` events into captures (ARCHITECTURE.md §8d,
//! "Full-fidelity capture over CDP"), and spotting the page's own
//! `Authorization` headers ("Page-computed auth headers").
//!
//! [`NetworkTracker`] is pure: it correlates events by request id and
//! hands back what is complete; the session fetches bodies and ingests the
//! result into the capture buffer, which masks credentials on arrival.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::Value;

use super::client::CdpEvent;
use crate::capture::MAX_CAPTURE_BODY_BYTES;
use crate::wire::{NameValue, RawCapture};

/// Requests followed at once; more are not captured until some finish.
const MAX_IN_FLIGHT: usize = 2_000;
/// Response bodies kept at most (like request bodies).
pub const MAX_RESPONSE_BODY_BYTES: usize = MAX_CAPTURE_BODY_BYTES as usize;

struct InFlight {
    raw: RawCapture,
    /// `Network.MonotonicTime` in seconds.
    started: f64,
    /// The body exists but wasn't in the event.
    post_data_pending: bool,
    mime_type: Option<String>,
}

/// A request that finished: what the session still has to fetch.
#[derive(Debug)]
pub struct Completed {
    pub raw: RawCapture,
    /// The target's flat session and the request id, for
    /// `Network.getRequestPostData` / `Network.getResponseBody`.
    pub session_id: String,
    pub request_id: String,
    pub fetch_post_data: bool,
    pub fetch_response_body: bool,
}

/// Correlates `Network.*` events into captures.
#[derive(Default)]
pub struct NetworkTracker {
    in_flight: HashMap<String, InFlight>,
    /// `requestWillBeSentExtraInfo` that arrived first.
    early_headers: HashMap<String, Vec<NameValue>>,
}

impl std::fmt::Debug for NetworkTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NetworkTracker")
            .field("in_flight", &self.in_flight.len())
            .finish_non_exhaustive()
    }
}

/// A CDP `Headers` object as name/value pairs.
pub fn headers_of(value: Option<&Value>) -> Vec<NameValue> {
    value
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                .map(|(name, v)| NameValue {
                    name: name.clone(),
                    value: match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}

fn header<'a>(headers: &'a [NameValue], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_str())
}

/// The request body of a `Request` object: `postDataEntries` (base64
/// bytes) when present, else `postData`. Compressed or binary bodies come
/// back as base64 so capture can decode or drop them.
fn request_body(
    request: &Value,
    headers: &[NameValue],
) -> (Option<String>, Option<String>, Option<String>) {
    let mut bytes = Vec::new();
    let mut from_entries = false;
    if let Some(entries) = request.get("postDataEntries").and_then(Value::as_array) {
        for e in entries {
            if let Some(b) = e.get("bytes").and_then(Value::as_str)
                && let Ok(decoded) = BASE64.decode(b)
            {
                bytes.extend(decoded);
                from_entries = true;
            }
        }
    }
    if !from_entries {
        match request.get("postData").and_then(Value::as_str) {
            Some(text) => bytes = text.as_bytes().to_vec(),
            None => return (None, None, None),
        }
    }
    if bytes.len() as u64 > MAX_CAPTURE_BODY_BYTES {
        return (
            None,
            None,
            Some(format!(
                "larger than the {} KiB capture limit",
                MAX_CAPTURE_BODY_BYTES / 1024
            )),
        );
    }
    let encoded = header(headers, "content-encoding").is_some_and(|c| !c.trim().is_empty());
    match String::from_utf8(bytes) {
        Ok(text) if !encoded => (Some(text), Some("utf8".into()), None),
        Ok(text) => (Some(BASE64.encode(text)), Some("base64".into()), None),
        Err(e) => (
            Some(BASE64.encode(e.into_bytes())),
            Some("base64".into()),
            None,
        ),
    }
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_owned)
}

impl NetworkTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests being followed.
    pub fn len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }

    /// Forgets everything (capture stopped).
    pub fn clear(&mut self) {
        self.in_flight.clear();
        self.early_headers.clear();
    }

    /// Feeds one event. `capturing`: whether new requests should be
    /// followed. Returns a request that just finished.
    pub fn on_event(
        &mut self,
        event: &CdpEvent,
        capturing: bool,
        source: &str,
    ) -> Option<Completed> {
        let session = event.session_id.clone().unwrap_or_default();
        let p = &event.params;
        let request_id = p.get("requestId").and_then(Value::as_str)?;
        let key = format!("{session}:{request_id}");
        match event.method.as_str() {
            "Network.requestWillBeSent" => {
                let kind = p.get("type").and_then(Value::as_str).unwrap_or("");
                if !capturing || !matches!(kind, "XHR" | "Fetch") {
                    self.early_headers.remove(&key);
                    return None;
                }
                if self.in_flight.len() >= MAX_IN_FLIGHT && !self.in_flight.contains_key(&key) {
                    return None;
                }
                let request = p.get("request")?;
                let mut headers = headers_of(request.get("headers"));
                if let Some(full) = self.early_headers.remove(&key) {
                    headers = full;
                }
                let (body, encoding, omitted) = request_body(request, &headers);
                let has_post_data = request
                    .get("hasPostData")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ts_ms = p
                    .get("wallTime")
                    .and_then(Value::as_f64)
                    .map_or(0.0, |s| s * 1000.0);
                let raw = RawCapture {
                    request_id: request_id.to_owned(),
                    ts_ms,
                    method: str_of(request, "method").unwrap_or_else(|| "GET".into()),
                    url: str_of(request, "url")?,
                    tab_url: str_of(p, "documentURL"),
                    resource_type: "xmlhttprequest".into(),
                    request_headers: headers,
                    request_body: body.clone(),
                    body_encoding: encoding,
                    body_omitted: omitted.clone(),
                    status: None,
                    response_headers: Vec::new(),
                    error: None,
                    duration_ms: None,
                    response_body: None,
                    response_body_omitted: None,
                    source: Some(source.to_owned()),
                };
                self.in_flight.insert(
                    key,
                    InFlight {
                        raw,
                        started: p.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                        post_data_pending: has_post_data && body.is_none() && omitted.is_none(),
                        mime_type: None,
                    },
                );
                None
            }
            "Network.requestWillBeSentExtraInfo" => {
                let headers = headers_of(p.get("headers"));
                match self.in_flight.get_mut(&key) {
                    Some(f) => f.raw.request_headers = headers,
                    None if capturing && self.early_headers.len() < MAX_IN_FLIGHT => {
                        self.early_headers.insert(key, headers);
                    }
                    None => {}
                }
                None
            }
            "Network.responseReceived" => {
                let f = self.in_flight.get_mut(&key)?;
                let response = p.get("response")?;
                f.raw.status = response
                    .get("status")
                    .and_then(Value::as_u64)
                    .and_then(|s| u16::try_from(s).ok());
                if f.raw.response_headers.is_empty() {
                    f.raw.response_headers = headers_of(response.get("headers"));
                }
                f.mime_type = str_of(response, "mimeType");
                None
            }
            "Network.responseReceivedExtraInfo" => {
                if let Some(f) = self.in_flight.get_mut(&key) {
                    f.raw.response_headers = headers_of(p.get("headers"));
                }
                None
            }
            "Network.loadingFinished" | "Network.loadingFailed" => {
                let mut f = self.in_flight.remove(&key)?;
                if let Some(end) = p.get("timestamp").and_then(Value::as_f64)
                    && f.started > 0.0
                {
                    f.raw.duration_ms = Some((end - f.started).max(0.0) * 1000.0);
                }
                let failed = event.method == "Network.loadingFailed";
                if failed {
                    f.raw.error =
                        Some(str_of(p, "errorText").unwrap_or_else(|| "the request failed".into()));
                }
                let textual = f.mime_type.as_deref().is_none_or(is_textual);
                if !failed && !textual {
                    f.raw.response_body_omitted = Some(format!(
                        "binary response ({})",
                        f.mime_type.as_deref().unwrap_or("unknown type")
                    ));
                }
                Some(Completed {
                    raw: f.raw,
                    session_id: session,
                    request_id: request_id.to_owned(),
                    fetch_post_data: f.post_data_pending,
                    fetch_response_body: !failed && textual,
                })
            }
            _ => None,
        }
    }
}

/// Whether a response type is worth keeping as text.
pub fn is_textual(mime: &str) -> bool {
    let m = mime.to_ascii_lowercase();
    m.starts_with("text/")
        || m.contains("json")
        || m.contains("xml")
        || m.contains("javascript")
        || m.contains("x-www-form-urlencoded")
}

/// The response body from `Network.getResponseBody`'s result, or why it
/// was left out.
pub fn response_body(result: &Value) -> Result<String, String> {
    let body = result.get("body").and_then(Value::as_str).unwrap_or("");
    let bytes = if result
        .get("base64Encoded")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        BASE64
            .decode(body)
            .map_err(|_| "the browser sent an invalid body".to_owned())?
    } else {
        body.as_bytes().to_vec()
    };
    if bytes.len() > MAX_RESPONSE_BODY_BYTES {
        return Err(format!(
            "larger than the {} KiB capture limit",
            MAX_RESPONSE_BODY_BYTES / 1024
        ));
    }
    String::from_utf8(bytes).map_err(|_| "binary response".to_owned())
}

/// A request body from `Network.getRequestPostData`'s result.
pub fn post_data(result: &Value) -> Option<String> {
    result
        .get("postData")
        .and_then(Value::as_str)
        .filter(|b| b.len() as u64 <= MAX_CAPTURE_BODY_BYTES)
        .map(str::to_owned)
}

/// The `(url, Authorization value)` of a `Network.requestWillBeSent`, if
/// the request carries one.
pub fn authorization_of(event: &CdpEvent) -> Option<(String, String)> {
    if event.method != "Network.requestWillBeSent" {
        return None;
    }
    let request = event.params.get("request")?;
    let url = str_of(request, "url")?;
    let headers = headers_of(request.get("headers"));
    let value = header(&headers, "authorization")?;
    (!value.trim().is_empty()).then(|| (url, value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            session_id: Some("S".into()),
            method: method.into(),
            params,
        }
    }

    fn sent(id: &str, kind: &str) -> CdpEvent {
        ev(
            "Network.requestWillBeSent",
            json!({
                "requestId": id,
                "type": kind,
                "timestamp": 10.0,
                "wallTime": 1_700_000_000.0,
                "documentURL": "https://app.example.com/",
                "request": {
                    "url": "https://api.example.com/v1/items?page=2",
                    "method": "POST",
                    "headers": {"Content-Type": "application/json", "Authorization": "SAPISIDHASH 1_abc"},
                    "postData": "{\"q\":1}",
                    "hasPostData": true
                }
            }),
        )
    }

    #[test]
    fn a_request_is_assembled_from_its_events() {
        let mut t = NetworkTracker::new();
        assert!(t.on_event(&sent("1", "XHR"), true, "cdp:s1").is_none());
        // The full headers the network stack sent, cookies included.
        t.on_event(
            &ev(
                "Network.requestWillBeSentExtraInfo",
                json!({"requestId": "1", "headers": {
                    "Content-Type": "application/json",
                    "Authorization": "SAPISIDHASH 1_abc",
                    "Cookie": "SID=s3cret"
                }}),
            ),
            true,
            "cdp:s1",
        );
        t.on_event(
            &ev(
                "Network.responseReceived",
                json!({"requestId": "1", "type": "XHR", "response": {
                    "status": 200, "mimeType": "application/json",
                    "headers": {"content-type": "application/json"}
                }}),
            ),
            true,
            "cdp:s1",
        );
        let done = t
            .on_event(
                &ev(
                    "Network.loadingFinished",
                    json!({"requestId": "1", "timestamp": 10.25}),
                ),
                true,
                "cdp:s1",
            )
            .unwrap();
        assert!(done.fetch_response_body && !done.fetch_post_data);
        assert_eq!(done.session_id, "S");
        let raw = &done.raw;
        assert_eq!(raw.method, "POST");
        assert_eq!(raw.status, Some(200));
        assert_eq!(raw.duration_ms, Some(250.0));
        assert_eq!(raw.request_body.as_deref(), Some("{\"q\":1}"));
        assert_eq!(raw.source.as_deref(), Some("cdp:s1"));
        assert_eq!(raw.request_headers.len(), 3, "extra-info headers win");
        assert!(t.is_empty());

        // Masked on arrival, like the extension's captures.
        let c = crate::capture::Capture::from_raw("c1".into(), done.raw).unwrap();
        let text = serde_json::to_string(&c).unwrap();
        assert!(
            !text.contains("s3cret") && !text.contains("1_abc"),
            "{text}"
        );
    }

    #[test]
    fn only_xhr_and_fetch_while_capturing() {
        let mut t = NetworkTracker::new();
        t.on_event(&sent("1", "Document"), true, "cdp:s1");
        t.on_event(&sent("2", "XHR"), false, "cdp:s1");
        assert!(t.is_empty());
        t.on_event(&sent("3", "Fetch"), true, "cdp:s1");
        let failed = t
            .on_event(
                &ev(
                    "Network.loadingFailed",
                    json!({"requestId": "3", "errorText": "net::ERR_FAILED"}),
                ),
                true,
                "cdp:s1",
            )
            .unwrap();
        assert_eq!(failed.raw.error.as_deref(), Some("net::ERR_FAILED"));
        assert!(!failed.fetch_response_body);
    }

    #[test]
    fn binary_and_large_bodies_are_left_out() {
        assert_eq!(
            response_body(&json!({"body": "{\"a\":1}", "base64Encoded": false})).unwrap(),
            "{\"a\":1}"
        );
        let big = "x".repeat(MAX_RESPONSE_BODY_BYTES + 1);
        assert!(
            response_body(&json!({"body": big}))
                .unwrap_err()
                .contains("KiB")
        );
        let bin = BASE64.encode([0xff, 0xfe, 0x00]);
        assert_eq!(
            response_body(&json!({"body": bin, "base64Encoded": true})).unwrap_err(),
            "binary response"
        );
        assert!(is_textual("application/json; charset=utf-8"));
        assert!(!is_textual("image/png"));

        let mut t = NetworkTracker::new();
        t.on_event(&sent("1", "XHR"), true, "x");
        t.on_event(
            &ev(
                "Network.responseReceived",
                json!({"requestId": "1", "response": {"status": 200, "mimeType": "image/png", "headers": {}}}),
            ),
            true,
            "x",
        );
        let done = t
            .on_event(
                &ev("Network.loadingFinished", json!({"requestId": "1"})),
                true,
                "x",
            )
            .unwrap();
        assert!(!done.fetch_response_body);
        assert!(
            done.raw
                .response_body_omitted
                .unwrap()
                .contains("image/png")
        );
    }

    #[test]
    fn compressed_request_bodies_stay_base64_for_capture_to_decode() {
        let request = json!({
            "postDataEntries": [{"bytes": BASE64.encode(b"\x1f\x8b\x08")}],
        });
        let headers = vec![NameValue {
            name: "Content-Encoding".into(),
            value: "gzip".into(),
        }];
        let (body, encoding, _) = request_body(&request, &headers);
        assert_eq!(encoding.as_deref(), Some("base64"));
        assert_eq!(BASE64.decode(body.unwrap()).unwrap(), b"\x1f\x8b\x08");
    }

    #[test]
    fn authorization_headers_are_spotted() {
        let (url, value) = authorization_of(&sent("1", "XHR")).unwrap();
        assert_eq!(url, "https://api.example.com/v1/items?page=2");
        assert_eq!(value, "SAPISIDHASH 1_abc");
        let mut e = sent("2", "XHR");
        e.params["request"]["headers"] = json!({});
        assert!(authorization_of(&e).is_none());
    }
}
