//! From captures to saved requests (ARCHITECTURE.md §8c, "From capture to
//! saved requests"): noise filtering, grouping by method and path template,
//! and the conversion of a capture into a credential-safe request.
//!
//! Everything here is pure; `browser.capture.groups`,
//! `browser.capture.import` and `browser.capture.save` add the bridge, the
//! workspace and the environment.

use std::collections::{BTreeMap, BTreeSet};

use dispatcher_core::action::REDACTED;
use dispatcher_core::convert::MaskedTemplater;
use dispatcher_core::{CookieSource, KeyValue, Method, Request};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::capture::{Capture, is_sensitive_header, keep_header};
use crate::config::{CaptureConfig, covers};

// --- path templates -----------------------------------------------------------

/// Whether a path segment looks like an identifier: a number, a UUID, a
/// long hex string (object ids, hashes), a long token mixing letters and
/// digits (ULIDs, slugs with ids), or an email address.
fn is_id_segment(segment: &str) -> bool {
    if segment.is_empty() {
        return false;
    }
    // Emails, and anything percent-encoded or with `~` (encoded values,
    // signed paths): never part of an endpoint's shape.
    if segment.contains(['@', '%', '~']) {
        return true;
    }
    // JWT-like: dotted base64url of some length (`aaa.bbb.ccc`).
    if segment.len() >= 20
        && segment.contains('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && segment.split('.').filter(|p| !p.is_empty()).count() >= 2
        && !segment
            .split('.')
            .next_back()
            .is_some_and(|ext| ext.len() <= 4 && ext.bytes().all(|b| b.is_ascii_lowercase()))
    {
        return true;
    }
    if looks_random(segment) {
        return true;
    }
    if segment.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let is_hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    let parts: Vec<&str> = segment.split('-').collect();
    if parts.len() == 5
        && [8, 4, 4, 4, 12]
            .iter()
            .zip(&parts)
            .all(|(n, p)| p.len() == *n && is_hex(p))
    {
        return true;
    }
    let has_digit = segment.bytes().any(|b| b.is_ascii_digit());
    if segment.len() >= 12 && is_hex(segment) && has_digit {
        return true;
    }
    segment.len() >= 16
        && has_digit
        && segment.bytes().any(|b| b.is_ascii_alphabetic())
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether a long alphanumeric segment looks random rather than like a
/// word: its characters are spread out (Shannon entropy at least 85% of
/// the most its length allows) and it has few vowels, so `organizationmemberships`
/// stays and `qzxkvbnmplkjhgfdsawe` or a base64 token goes.
fn looks_random(segment: &str) -> bool {
    let len = segment.len();
    if len < 16 || !segment.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return false;
    }
    let mut counts = [0usize; 128];
    for b in segment.bytes() {
        counts[usize::from(b)] += 1;
    }
    #[allow(clippy::cast_precision_loss)] // lengths are small
    let n = len as f64;
    let entropy: f64 = counts
        .iter()
        .filter(|c| **c > 0)
        .map(|c| {
            #[allow(clippy::cast_precision_loss)]
            let p = *c as f64 / n;
            -p * p.log2()
        })
        .sum();
    let vowels = segment
        .bytes()
        .filter(|b| b"aeiouAEIOU".contains(b))
        .count();
    #[allow(clippy::cast_precision_loss)]
    let vowel_ratio = vowels as f64 / n;
    entropy / n.log2() >= 0.85 && vowel_ratio < 0.3
}

/// The path with identifier segments replaced by `{id}`:
/// `/api/users/42/orders/9f1c…` → `/api/users/{id}/orders/{id}`.
pub fn path_template(path: &str) -> String {
    let path = if path.is_empty() { "/" } else { path };
    path.split('/')
        .map(|segment| {
            if is_id_segment(segment) {
                "{id}"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

// --- noise ----------------------------------------------------------------

/// Analytics, monitoring, ads and feature-flag event hosts (each covers its
/// subdomains).
const NOISE_HOSTS: &[&str] = &[
    "google-analytics.com",
    "analytics.google.com",
    "googletagmanager.com",
    "doubleclick.net",
    "googlesyndication.com",
    "googleadservices.com",
    "segment.io",
    "segment.com",
    "mixpanel.com",
    "amplitude.com",
    "sentry.io",
    "datadoghq.com",
    "datadoghq.eu",
    "browser-intake-datadoghq.com",
    "nr-data.net",
    "newrelic.com",
    "hotjar.com",
    "hotjar.io",
    "fullstory.com",
    "heapanalytics.com",
    "heap.io",
    "intercom.io",
    "intercomcdn.com",
    "clarity.ms",
    "bat.bing.com",
    "facebook.net",
    "posthog.com",
    "logrocket.io",
    "lr-ingest.io",
    "rudderstack.com",
    "plausible.io",
    "stats.wp.com",
    "ads.linkedin.com",
    "snap.licdn.com",
    "events.launchdarkly.com",
    "pendo.io",
    "cloudflareinsights.com",
    "bugsnag.com",
    "rollbar.com",
    "optimizely.com",
    "fonts.googleapis.com",
    "fonts.gstatic.com",
];

/// File extensions of static assets.
const STATIC_EXTENSIONS: &[&str] = &[
    "js", "mjs", "cjs", "css", "map", "png", "jpg", "jpeg", "gif", "svg", "ico", "webp", "avif",
    "bmp", "woff", "woff2", "ttf", "otf", "eot", "mp4", "webm", "mp3", "wav", "ogg", "m4a",
];

/// Path segments of beacons and dev-server traffic.
const NOISE_SEGMENTS: &[&str] = &[
    "collect",
    "beacon",
    "telemetry",
    "rum",
    "cdn-cgi",
    "__webpack_hmr",
    "webpack-hmr",
    "sockjs-node",
    "__vite_ping",
];

/// `*` matches any characters (including none), `?` one; everything else
/// literally, ASCII case-insensitively.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let t: Vec<char> = text.chars().flat_map(char::to_lowercase).collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Why `capture` is noise (`preflight`, `beacon`, `websocket`, `static`,
/// `dev_server`, `analytics`, `ignored`), or `None` for a request worth
/// saving.
pub fn noise_reason(capture: &Capture, config: &CaptureConfig) -> Option<&'static str> {
    let path = url::Url::parse(&capture.url)
        .map(|u| u.path().to_owned())
        .unwrap_or_default();
    if config.ignore_hosts.iter().any(|h| {
        covers(
            &h.trim().trim_start_matches("*.").to_ascii_lowercase(),
            &capture.host,
        )
    }) || config.ignore_paths.iter().any(|p| glob_match(p, &path))
    {
        return Some("ignored");
    }
    if !config.builtin_noise {
        return None;
    }
    if capture.method == "OPTIONS" {
        return Some("preflight");
    }
    match capture.resource_type.as_str() {
        "ping" | "beacon" | "csp_report" => return Some("beacon"),
        "websocket" | "webtransport" => return Some("websocket"),
        "image" | "stylesheet" | "script" | "font" | "media" | "main_frame" | "sub_frame"
        | "imageset" | "object" => return Some("static"),
        _ => {}
    }
    if capture.status == Some(101) {
        return Some("websocket");
    }
    if NOISE_HOSTS.iter().any(|h| covers(h, &capture.host)) {
        return Some("analytics");
    }
    let last = path
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if last.ends_with(".hot-update.json") {
        return Some("dev_server");
    }
    if let Some((_, ext)) = last.rsplit_once('.')
        && STATIC_EXTENSIONS.contains(&ext)
    {
        return Some("static");
    }
    if path.starts_with("/_next/static/") {
        return Some("static");
    }
    for segment in path.split('/') {
        let segment = segment.to_ascii_lowercase();
        if NOISE_SEGMENTS.contains(&segment.as_str()) {
            return Some(
                if matches!(
                    segment.as_str(),
                    "__webpack_hmr" | "webpack-hmr" | "sockjs-node" | "__vite_ping"
                ) {
                    "dev_server"
                } else {
                    "beacon"
                },
            );
        }
    }
    None
}

// --- groups ---------------------------------------------------------------

/// Captured requests that differ only in ids, query values and bodies:
/// one method, origin and path template. Never holds header values, query
/// values or bodies, so agents may read it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureGroup {
    /// `GET https://app.example.com/api/users/{id}`; pass it in `groups` to
    /// browser.capture.import.
    pub key: String,
    pub method: String,
    /// `https://app.example.com` (scheme, host and port).
    pub origin: String,
    pub host: String,
    /// The path with ids collapsed into `{id}`.
    pub path: String,
    /// How many captures it has.
    pub count: usize,
    /// The capture that would be saved: the newest successful one.
    pub capture_id: String,
    /// The statuses seen, ascending (failed requests have none).
    pub statuses: Vec<u16>,
    /// Query parameter names seen (values are never shown).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub query: Vec<String>,
    /// Credential headers seen, by name (values are never shown).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credentials: Vec<String>,
    /// Whether some capture had a request body.
    pub has_body: bool,
    /// When it was last seen, in Unix milliseconds.
    pub last_ms: u64,
}

/// Groups of captures, and what was left out as noise.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grouped {
    /// In the order first seen.
    pub groups: Vec<CaptureGroup>,
    /// Noise captures left out, by reason.
    pub noise: BTreeMap<String, usize>,
    /// Captures considered (after the site filter).
    pub considered: usize,
}

/// The group key's parts of a capture: origin and path template.
pub fn origin_and_template(capture: &Capture) -> Option<(String, String)> {
    let url = url::Url::parse(&capture.url).ok()?;
    Some((
        url.origin().ascii_serialization(),
        path_template(url.path()),
    ))
}

/// The key of a capture's group.
pub fn group_key(capture: &Capture) -> Option<String> {
    let (origin, template) = origin_and_template(capture)?;
    Some(format!("{} {origin}{template}", capture.method))
}

/// Groups `captures` (oldest first) of `site` (all when `None`), leaving
/// noise out unless `include_noise`.
pub fn group(
    captures: &[Capture],
    site: Option<&str>,
    include_noise: bool,
    config: &CaptureConfig,
) -> Grouped {
    let mut out = Grouped::default();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    let mut best: Vec<(bool, u64)> = Vec::new();
    for capture in captures {
        if site.is_some_and(|s| !covers(s, &capture.host)) {
            continue;
        }
        out.considered += 1;
        if !include_noise && let Some(reason) = noise_reason(capture, config) {
            *out.noise.entry(reason.to_owned()).or_default() += 1;
            continue;
        }
        let Some((origin, template)) = origin_and_template(capture) else {
            continue;
        };
        let key = format!("{} {origin}{template}", capture.method);
        let ok = capture.status.is_some_and(|s| s < 400);
        let i = *index.entry(key.clone()).or_insert_with(|| {
            out.groups.push(CaptureGroup {
                key,
                method: capture.method.clone(),
                origin,
                host: capture.host.clone(),
                path: template,
                count: 0,
                capture_id: capture.id.clone(),
                statuses: Vec::new(),
                query: Vec::new(),
                credentials: Vec::new(),
                has_body: false,
                last_ms: 0,
            });
            best.push((false, 0));
            out.groups.len() - 1
        });
        let group = &mut out.groups[i];
        group.count += 1;
        group.last_ms = group.last_ms.max(capture.ts_ms);
        // The newest successful capture represents the group; failures
        // only while nothing succeeded.
        let (best_ok, _) = best[i];
        if ok || !best_ok {
            group.capture_id = capture.id.clone();
            best[i] = (ok || best_ok, capture.ts_ms);
        }
        if let Some(status) = capture.status
            && !group.statuses.contains(&status)
        {
            group.statuses.push(status);
            group.statuses.sort_unstable();
        }
        if let Ok(url) = url::Url::parse(&capture.url) {
            for (name, _) in url.query_pairs() {
                if !group.query.iter().any(|q| *q == name) {
                    group.query.push(name.into_owned());
                }
            }
        }
        for header in &capture.request_headers {
            if is_sensitive_header(&header.name)
                && !group
                    .credentials
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&header.name))
            {
                group.credentials.push(header.name.clone());
            }
        }
        group.has_body |= capture.request_body.is_some() || capture.body_omitted.is_some();
    }
    out
}

/// Whether `group` is picked by `pattern`: a glob matched against its key
/// (`GET https://host/path`), `METHOD /path` and the path alone.
pub fn group_matches(group: &CaptureGroup, pattern: &str) -> bool {
    let short = format!("{} {}", group.method, group.path);
    [group.key.as_str(), short.as_str(), group.path.as_str()]
        .iter()
        .any(|text| glob_match(pattern, text))
}

// --- conversion -----------------------------------------------------------

/// Whether a saved request sends the browser's cookies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CookieChoice {
    /// `browser` when the capture sent a Cookie header or the site has
    /// cookie sync on, else `none` (default).
    #[default]
    Auto,
    /// Always `cookies = "browser"`: sends use the session synced from the
    /// browser.
    Browser,
    /// Never.
    None,
}

/// A capture turned into a request: credentials are `{{variables}}`, the
/// origin is `{{<origin variable>}}`, cookies are never copied.
#[derive(Debug, Clone)]
pub struct Draft {
    pub request: Request,
    /// The capture sent a Cookie header (masked).
    pub had_cookie: bool,
}

/// Turns `capture` into a request named `name`. The URL starts with
/// `{{origin_var}}` when given (the environment holds the origin), and its
/// query moves into `query`. Masked credentials become variables through
/// `templater` (shared across one save, so the same header is the same
/// variable). Cookie headers are dropped; `cookies` says whether the
/// request sends the synced browser session instead.
pub fn draft(
    capture: &Capture,
    name: String,
    origin_var: Option<&str>,
    cookies: bool,
    templater: &mut MaskedTemplater,
) -> Draft {
    let parsed = url::Url::parse(&capture.url).ok();
    let (url, query) = match &parsed {
        Some(u) => {
            let base = match origin_var {
                Some(var) => format!("{{{{{var}}}}}{}", u.path()),
                None => format!("{}{}", u.origin().ascii_serialization(), u.path()),
            };
            let query = u
                .query_pairs()
                .map(|(k, v)| KeyValue::new(k, v))
                .collect::<Vec<_>>();
            (base, query)
        }
        None => (capture.url.clone(), Vec::new()),
    };
    let had_cookie = capture
        .request_headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("cookie"));
    let headers = capture
        .request_headers
        .iter()
        .filter(|h| {
            !h.name.eq_ignore_ascii_case("cookie")
                && (keep_header(h) || (is_sensitive_header(&h.name) && h.value.contains(REDACTED)))
        })
        .map(|h| KeyValue::new(&h.name, &h.value))
        .collect();
    let mut request = Request::new(name, Method::new(&capture.method).unwrap_or_default(), url);
    request.query = query;
    request.headers = headers;
    request.body = capture.body().unwrap_or_default();
    if cookies {
        request.cookies = CookieSource::Browser;
    }
    templater.apply(&mut request);
    Draft {
        request,
        had_cookie,
    }
}

/// A variable name for an extra origin: `api.example.com` → `api_base_url`.
pub fn origin_variable(host: &str, taken: &BTreeSet<String>) -> String {
    let label: String = host
        .split('.')
        .next()
        .unwrap_or("site")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let label = if label.starts_with(|c: char| c.is_ascii_alphabetic()) {
        label
    } else {
        format!("site_{label}")
    };
    let base = format!("{label}_base_url");
    let mut name = base.clone();
    let mut n = 1;
    while taken.contains(&name) {
        n += 1;
        name = format!("{base}_{n}");
    }
    name
}

/// An environment key for a site: `app.example.com` → `app-example-com`.
pub fn environment_key(host: &str) -> String {
    let key: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let key = key.trim_matches('-').to_owned();
    if key.is_empty() { "site".into() } else { key }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{NameValue, RawCapture};
    use dispatcher_core::Body;

    fn nv(name: &str, value: &str) -> NameValue {
        NameValue {
            name: name.into(),
            value: value.into(),
        }
    }

    fn capture(id: u64, method: &str, url: &str, status: Option<u16>) -> Capture {
        Capture::from_raw(
            format!("c{id}"),
            RawCapture {
                request_id: id.to_string(),
                ts_ms: 1_700_000_000_000.0 + id as f64,
                method: method.into(),
                url: url.into(),
                tab_url: None,
                resource_type: "xmlhttprequest".into(),
                request_headers: vec![
                    nv("Cookie", "sid=s3cret"),
                    nv("Authorization", "Bearer s3cret"),
                    nv("Accept", "application/json"),
                    nv("Content-Type", "application/json"),
                ],
                request_body: (method == "POST")
                    .then(|| r#"{"name":"Ada","password":"s3cret"}"#.to_owned()),
                body_encoding: (method == "POST").then(|| "utf8".to_owned()),
                body_omitted: None,
                status,
                response_headers: Vec::new(),
                error: None,
                duration_ms: None,
                response_body: None,
                response_body_omitted: None,
                source: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn ids_collapse_into_templates() {
        for (path, want) in [
            ("/api/users/42", "/api/users/{id}"),
            (
                "/orgs/3f2b8c1e-9d4a-4b7e-8f00-1a2b3c4d5e6f/repos",
                "/orgs/{id}/repos",
            ),
            ("/objects/507f1f77bcf86cd799439011", "/objects/{id}"),
            ("/runs/01HV6Y8Q3ZK7M2N4P5R6S7T8V9", "/runs/{id}"),
            ("/users/ada%40box.com/files", "/users/{id}/files"),
            ("/api/v2/settings", "/api/v2/settings"),
            (
                "/share/eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl/view",
                "/share/{id}/view",
            ),
            ("/files/my%20report", "/files/{id}"),
            ("/~ada/home", "/{id}/home"),
            ("/t/qzxkvbnmplkjhgfdsawe", "/t/{id}"),
            ("/t/ZmFrZXRva2VuZm9yZGVtbw", "/t/{id}"),
            (
                "/api/organizationmemberships",
                "/api/organizationmemberships",
            ),
            (
                "/api/getAllActiveSubscriptionsForAccount",
                "/api/getAllActiveSubscriptionsForAccount",
            ),
            ("/static/app.bundle.min.js", "/static/app.bundle.min.js"),
            ("/deadbeef", "/deadbeef"),
            ("/", "/"),
            ("", "/"),
        ] {
            assert_eq!(path_template(path), want, "{path}");
        }
    }

    #[test]
    fn globs() {
        assert!(glob_match("/api/*", "/api/users/{id}"));
        assert!(glob_match("GET /api/*", "get /api/x"));
        assert!(glob_match("*users*", "GET /users/{id}"));
        assert!(glob_match("/a?c", "/abc"));
        assert!(!glob_match("/api/*", "/other"));
        assert!(glob_match("*", ""));
    }

    #[test]
    fn noise_is_left_out_with_a_reason() {
        let config = CaptureConfig::default();
        let reason =
            |method: &str, url: &str| noise_reason(&capture(1, method, url, Some(200)), &config);
        assert_eq!(
            reason("OPTIONS", "https://app.test/api/x"),
            Some("preflight")
        );
        assert_eq!(
            reason("POST", "https://www.google-analytics.com/g/collect"),
            Some("analytics")
        );
        assert_eq!(reason("GET", "https://app.test/main.js"), Some("static"));
        assert_eq!(
            reason("POST", "https://app.test/api/collect"),
            Some("beacon")
        );
        assert_eq!(
            reason("GET", "https://app.test/__webpack_hmr"),
            Some("dev_server")
        );
        assert_eq!(reason("GET", "https://app.test/api/users"), None);

        let custom = CaptureConfig {
            builtin_noise: false,
            ignore_hosts: vec!["status.app.test".into()],
            ignore_paths: vec!["/healthz".into(), "/api/poll/*".into()],
        };
        let reason = |url: &str| noise_reason(&capture(1, "GET", url, Some(200)), &custom);
        assert_eq!(reason("https://x.status.app.test/a"), Some("ignored"));
        assert_eq!(reason("https://app.test/healthz"), Some("ignored"));
        assert_eq!(reason("https://app.test/api/poll/7"), Some("ignored"));
        assert_eq!(reason("https://app.test/main.js"), None, "builtin off");
    }

    #[test]
    fn captures_group_by_method_and_template() {
        let captures = vec![
            capture(
                1,
                "GET",
                "https://app.test/api/users/1?expand=org",
                Some(200),
            ),
            capture(2, "GET", "https://app.test/api/users/2", Some(404)),
            capture(3, "GET", "https://app.test/api/users/3", Some(200)),
            capture(4, "OPTIONS", "https://app.test/api/users/3", Some(204)),
            capture(5, "POST", "https://app.test/api/users", Some(201)),
            capture(6, "GET", "https://cdn.other.io/a.png", Some(200)),
        ];
        let config = CaptureConfig::default();
        let grouped = group(&captures, Some("app.test"), false, &config);
        assert_eq!(grouped.considered, 5);
        assert_eq!(grouped.noise.get("preflight"), Some(&1));
        let keys: Vec<&str> = grouped.groups.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(
            keys,
            [
                "GET https://app.test/api/users/{id}",
                "POST https://app.test/api/users"
            ]
        );
        let users = &grouped.groups[0];
        assert_eq!(users.count, 3);
        assert_eq!(users.capture_id, "c3", "newest successful");
        assert_eq!(users.statuses, [200, 404]);
        assert_eq!(users.query, ["expand"]);
        assert_eq!(users.credentials, ["Cookie", "Authorization"]);
        assert!(grouped.groups[1].has_body);
        let text = serde_json::to_string(&grouped.groups).unwrap();
        assert!(!text.contains("s3cret") && !text.contains("org"), "{text}");
        assert!(group_matches(users, "GET /api/users/*"));
        assert!(!group_matches(users, "POST *"));
        // Everything, noise included.
        assert_eq!(group(&captures, None, true, &config).groups.len(), 4);
    }

    #[test]
    fn drafts_are_credential_safe() {
        let mut templater = MaskedTemplater::new(REDACTED);
        let c = capture(
            5,
            "POST",
            "https://app.test/api/users?api_key=s3cret&page=2",
            Some(201),
        );
        let d = draft(
            &c,
            "POST /api/users".into(),
            Some("base_url"),
            true,
            &mut templater,
        );
        let r = &d.request;
        assert!(d.had_cookie);
        assert_eq!(r.url, "{{base_url}}/api/users");
        assert_eq!(r.cookies, CookieSource::Browser);
        assert_eq!(
            r.query,
            [
                KeyValue::new("api_key", "{{api_key}}"),
                KeyValue::new("page", "2")
            ]
        );
        assert_eq!(
            r.headers,
            [
                KeyValue::new("Authorization", "Bearer {{token}}"),
                KeyValue::new("Accept", "application/json"),
            ]
        );
        let Body::Json { content } = &r.body else {
            panic!("{:?}", r.body)
        };
        assert!(
            content.contains("{{password}}") && content.contains("Ada"),
            "{content}"
        );
        let file = toml::to_string(r).unwrap();
        assert!(!file.contains("s3cret") && !file.contains("•"), "{file}");
        let found: Vec<&str> = templater
            .found()
            .iter()
            .map(|f| f.variable.as_str())
            .collect();
        assert_eq!(found, ["token", "api_key", "password"]);

        let d = draft(&c, "x".into(), None, false, &mut templater);
        assert_eq!(d.request.url, "https://app.test/api/users");
        assert_eq!(d.request.cookies, CookieSource::None);
    }

    #[test]
    fn names_for_sites() {
        assert_eq!(environment_key("App.Example.com"), "app-example-com");
        assert_eq!(environment_key("[::1]"), "1");
        let taken = BTreeSet::from(["api_base_url".to_owned()]);
        assert_eq!(origin_variable("api.example.com", &taken), "api_base_url_2");
        assert_eq!(
            origin_variable("1.2.3.4", &BTreeSet::new()),
            "site_1_base_url"
        );
    }
}
