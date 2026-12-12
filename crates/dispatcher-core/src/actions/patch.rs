//! [`RequestPatch`]: a field-by-field change to a saved request, used by
//! `request.update` (and, later, `request.send` overrides).
//!
//! ```json
//! {
//!   "url": "{{base_url}}/users?page=2",
//!   "headers": [
//!     { "op": "set", "name": "Authorization", "value": "Bearer {{token}}" },
//!     { "op": "remove", "name": "X-Debug" }
//!   ],
//!   "query": [{ "op": "replace_all", "items": [{ "name": "page", "value": "2" }] }],
//!   "body": { "type": "json", "content": "{\"name\": \"Ada\"}" },
//!   "settings": { "timeout_ms": 5000, "follow_redirects": null }
//! }
//! ```

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

use indexmap::IndexMap;

use crate::expect::{Capture, Expect};
use crate::model::{Body, CookieSource, KeyValue, Method, Request, SendMode};

/// A change to a request. Every field is optional; omitted fields are left as
/// they are. Scalars and `body` are replaced, `settings` is merged field by
/// field, and `headers` / `query` take a list of operations applied in order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestPatch {
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub name: Option<String>,
    /// New HTTP method, such as "GET" or "POST".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<Method>,
    /// New URL. May contain {{variables}}. Query params in `query` are
    /// appended to it when the request is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// New send mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<SendMode>,
    /// New impersonation profile for `mode = "impersonated"` ("chrome",
    /// "firefox", "safari", "edge", or a versioned name such as
    /// "chrome_149"; transport.list lists them); `null` resets it to the
    /// default (chrome).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<Option<String>>,
    /// Where cookies come from: "browser" adds the cookies synced from your
    /// browser for the URL's domain (needs cookie consent for it), "none"
    /// turns that off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cookies: Option<CookieSource>,
    /// Operations on the headers, applied in order. Header names match
    /// case-insensitively.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<KeyValueOp>,
    /// Operations on the query params, applied in order. Names match
    /// case-sensitively.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<KeyValueOp>,
    /// Replaces the whole body. Use {"type": "none"} to remove it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Body>,
    /// Settings to change; unmentioned settings are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SettingsPatch>,
    /// Replaces the whole `[expect]` table ({} removes it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect: Option<Expect>,
    /// Replaces the whole `[capture]` table ({} removes it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<IndexMap<String, Capture>>,
}

/// One operation on a list of headers or query params.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum KeyValueOp {
    /// Sets `name` to `value`: the first entry with that name is replaced in
    /// place and any other entries with that name are removed; if there is
    /// none, the entry is appended.
    Set {
        /// The entry name. May contain `{{variables}}`.
        #[schemars(length(min = 1))]
        name: String,
        /// The entry value. May contain `{{variables}}`.
        value: String,
        /// Whether the entry is sent. Defaults to true.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
    },
    /// Removes every entry with this name. Removing a missing name is not an
    /// error.
    Remove {
        /// The entry name to remove.
        #[schemars(length(min = 1))]
        name: String,
    },
    /// Replaces the whole list with `items` (an empty list clears it).
    ReplaceAll {
        /// The new entries, in order.
        items: Vec<KeyValue>,
    },
}

/// Changes to the request settings. Omit a field to keep it, give `null` to
/// reset it to the default, or give a value to set it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    /// Total timeout in milliseconds; `null` resets to the default.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_ms: Option<Option<u64>>,
    /// Whether to follow redirects (up to 10); `null` resets to the default.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub follow_redirects: Option<Option<bool>>,
    /// Whether to trace the send (time DNS, TCP and TLS on a fresh
    /// connection; direct mode only); `null` resets to the default (off).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub trace: Option<Option<bool>>,
}

/// Distinguishes a field given as `null` (`Some(None)`) from an absent one
/// (`None`, through `#[serde(default)]`).
fn present<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// Whether two names match: case-insensitively for headers.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NameMatch {
    CaseInsensitive,
    Exact,
}

impl NameMatch {
    fn eq(self, a: &str, b: &str) -> bool {
        match self {
            Self::CaseInsensitive => a.eq_ignore_ascii_case(b),
            Self::Exact => a == b,
        }
    }
}

impl RequestPatch {
    /// Whether the patch changes nothing.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Applies the patch to `request`.
    pub fn apply(&self, request: &mut Request) {
        if let Some(name) = &self.name {
            request.name.clone_from(name);
        }
        if let Some(method) = &self.method {
            request.method = method.clone();
        }
        if let Some(url) = &self.url {
            request.url.clone_from(url);
        }
        if let Some(mode) = self.mode {
            request.mode = mode;
        }
        if let Some(profile) = &self.profile {
            request.profile.clone_from(profile);
        }
        if let Some(cookies) = self.cookies {
            request.cookies = cookies;
        }
        for op in &self.headers {
            op.apply(&mut request.headers, NameMatch::CaseInsensitive);
        }
        for op in &self.query {
            op.apply(&mut request.query, NameMatch::Exact);
        }
        if let Some(body) = &self.body {
            request.body = body.clone();
        }
        if let Some(settings) = &self.settings {
            if let Some(timeout_ms) = settings.timeout_ms {
                request.settings.timeout_ms = timeout_ms;
            }
            if let Some(follow_redirects) = settings.follow_redirects {
                request.settings.follow_redirects = follow_redirects;
            }
            if let Some(trace) = settings.trace {
                request.settings.trace = trace;
            }
        }
        if let Some(expect) = &self.expect {
            request.expect = expect.clone();
        }
        if let Some(capture) = &self.capture {
            request.capture = capture.clone();
        }
    }
}

impl KeyValueOp {
    pub(crate) fn apply(&self, items: &mut Vec<KeyValue>, matching: NameMatch) {
        match self {
            Self::Set {
                name,
                value,
                enabled,
            } => {
                let entry = KeyValue {
                    name: name.clone(),
                    value: value.clone(),
                    enabled: enabled.unwrap_or(true),
                };
                match items.iter().position(|kv| matching.eq(&kv.name, name)) {
                    Some(first) => {
                        let mut index = 0;
                        items.retain(|kv| {
                            let keep = index <= first || !matching.eq(&kv.name, name);
                            index += 1;
                            keep
                        });
                        if let Some(slot) = items.get_mut(first) {
                            *slot = entry;
                        }
                    }
                    None => items.push(entry),
                }
            }
            Self::Remove { name } => items.retain(|kv| !matching.eq(&kv.name, name)),
            Self::ReplaceAll { items: new } => new.clone_into(items),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kv(name: &str, value: &str) -> KeyValue {
        KeyValue::new(name, value)
    }

    #[test]
    fn set_replaces_first_and_drops_duplicates() {
        let mut items = vec![kv("A", "1"), kv("b", "2"), kv("a", "3"), kv("c", "4")];
        KeyValueOp::Set {
            name: "a".into(),
            value: "9".into(),
            enabled: Some(false),
        }
        .apply(&mut items, NameMatch::CaseInsensitive);
        let mut expected = kv("a", "9");
        expected.enabled = false;
        assert_eq!(items, vec![expected, kv("b", "2"), kv("c", "4")]);

        let mut items = vec![kv("A", "1")];
        KeyValueOp::Set {
            name: "a".into(),
            value: "2".into(),
            enabled: None,
        }
        .apply(&mut items, NameMatch::Exact);
        assert_eq!(items, vec![kv("A", "1"), kv("a", "2")], "query is exact");
    }

    #[test]
    fn settings_null_resets_absent_keeps() {
        let patch: RequestPatch =
            serde_json::from_value(json!({"settings": {"timeout_ms": null}})).unwrap();
        let mut req = Request::new("x", Method::get(), "/");
        req.settings.timeout_ms = Some(5);
        req.settings.follow_redirects = Some(false);
        patch.apply(&mut req);
        assert_eq!(req.settings.timeout_ms, None);
        assert_eq!(req.settings.follow_redirects, Some(false));

        let patch: RequestPatch =
            serde_json::from_value(json!({"settings": {"trace": true}})).unwrap();
        patch.apply(&mut req);
        assert_eq!(req.settings.trace, Some(true));
        assert_eq!(req.settings.follow_redirects, Some(false), "absent keeps");
        let patch: RequestPatch =
            serde_json::from_value(json!({"settings": {"trace": null}})).unwrap();
        patch.apply(&mut req);
        assert_eq!(req.settings.trace, None);
    }

    #[test]
    fn profile_null_resets_and_cookies_set() {
        let mut req = Request::new("x", Method::get(), "/");
        let patch: RequestPatch = serde_json::from_value(
            json!({"mode": "impersonated", "profile": "firefox", "cookies": "browser"}),
        )
        .unwrap();
        patch.apply(&mut req);
        assert_eq!(req.mode, SendMode::Impersonated);
        assert_eq!(req.profile.as_deref(), Some("firefox"));
        assert_eq!(req.cookies, CookieSource::Browser);
        let patch: RequestPatch = serde_json::from_value(json!({"profile": null})).unwrap();
        patch.apply(&mut req);
        assert_eq!(req.profile, None);
        assert_eq!(req.cookies, CookieSource::Browser, "absent keeps");
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(serde_json::from_value::<RequestPatch>(json!({"nmae": "x"})).is_err());
        assert!(
            serde_json::from_value::<KeyValueOp>(json!({"op": "remove", "name": "a", "x": 1}))
                .is_err()
        );
        assert!(RequestPatch::default().is_empty());
    }
}
