//! [`RequestTarget`]: what a `request.send` invocation will send, resolved
//! far enough for the policy to match and for a person to read, without
//! touching any secret.
//!
//! Variables are resolved from the plain layers only (invocation `vars`,
//! `.dispatcher/local.toml`, the environment's and the workspace's
//! `[vars]`). Declared secrets, `{{$dynamic}}` values and missing variables
//! stay as `{{name}}` templates, so the prompt shows *which* credential is
//! used without showing it, and the keychain is never asked. Query values
//! that look like credentials are masked as `••••`.

use std::path::PathBuf;

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::host::normalize_host;
use crate::action::{REDACTED, is_sensitive_key};
use crate::actions::SendRequestInput;
use crate::id::RequestId;
use crate::interpolate::{Segment, parse};
use crate::model::{KeyValue, Method, Request};
use crate::state::Workspaces;
use crate::workspace::Workspace;

fn is_false(b: &bool) -> bool {
    !*b
}

/// The request an invocation is about to send, as approval prompts show it
/// and policy rules match it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestTarget {
    /// The HTTP method, uppercase.
    pub method: String,
    /// The full URL with its query: plain variables resolved, secrets and
    /// unresolved variables shown as `{{name}}`, credential-like query values
    /// as `••••`.
    pub url: String,
    /// The URL's host, lowercase; `None` when it isn't known before sending
    /// (it comes from a secret or an undefined variable).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The environment key the request is sent in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The workspace's display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The host came from the caller (an inline URL, `vars` or
    /// `overrides.url`), not from the workspace's files, so environment
    /// allow rules don't vouch for it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_from_caller: bool,
}

impl RequestTarget {
    /// `read` (GET, HEAD, OPTIONS) or `write`.
    pub fn method_class(&self) -> &'static str {
        if super::rule::is_read_method(&self.method) {
            "read"
        } else {
            "write"
        }
    }

    /// What an "Allow for session" answer covers: the host, the environment
    /// and the method class, e.g. `write requests to api.example.com in
    /// prod`.
    pub fn grant_scope(&self) -> String {
        let host = self.host.clone().unwrap_or_else(|| self.url.clone());
        match &self.environment {
            Some(env) => format!("{} requests to {host} in {env}", self.method_class()),
            None => format!(
                "{} requests to {host} (no environment)",
                self.method_class()
            ),
        }
    }
}

/// A resolved `request.send`: the target (when it could be worked out) and
/// the workspace whose policy files apply.
#[derive(Debug, Clone, Default)]
pub struct ResolvedSend {
    pub target: Option<RequestTarget>,
    pub workspace_root: Option<PathBuf>,
}

/// Where a byte of the rendered URL came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The workspace's files (a saved request, environment or workspace
    /// vars, local vars).
    Workspace,
    /// The caller: an inline URL, `overrides.url`, invocation `vars`.
    Caller,
    /// Not known before sending: a secret, a dynamic value, a missing
    /// variable.
    Unknown,
}

/// The plain variable layers of a workspace and environment.
#[derive(Default)]
struct Vars {
    invocation: IndexMap<String, String>,
    local: IndexMap<String, String>,
    secrets: Vec<String>,
    environment: IndexMap<String, String>,
    workspace: IndexMap<String, String>,
}

impl Vars {
    fn lookup(&self, name: &str) -> Option<(&str, Origin)> {
        if let Some(v) = self.invocation.get(name) {
            return Some((v, Origin::Caller));
        }
        if let Some(v) = self.local.get(name) {
            return Some((v, Origin::Workspace));
        }
        if self.secrets.iter().any(|s| s == name) {
            return None;
        }
        self.environment
            .get(name)
            .or_else(|| self.workspace.get(name))
            .map(|v| (v.as_str(), Origin::Workspace))
    }
}

/// Resolves a `request.send` input. Without `workspaces` (or when the
/// saved request isn't loaded) only inline requests resolve.
pub fn resolve_send(workspaces: Option<&Workspaces>, input: &Value) -> ResolvedSend {
    let Ok(input) = serde_json::from_value::<SendRequestInput>(input.clone()) else {
        return ResolvedSend::default();
    };
    let handle = match (&input.id, &input.workspace, workspaces) {
        (Some(_), selector, Some(ws)) => ws.resolve(selector.as_deref()).ok(),
        (None, Some(selector), Some(ws)) => ws.resolve(Some(selector)).ok(),
        _ => None,
    };
    let guard = handle.as_ref().map(|h| h.read());
    let workspace: Option<&Workspace> = guard.as_deref();

    let (mut request, mut url_from_caller) = match (&input.id, &input.request) {
        (Some(id), None) => match workspace.and_then(|ws| saved(ws, id)) {
            Some(request) => (request, false),
            None => {
                return ResolvedSend {
                    target: None,
                    workspace_root: handle.as_ref().map(|h| h.root().to_owned()),
                };
            }
        },
        (None, Some(inline)) => (Request::from(inline.clone()), true),
        _ => return ResolvedSend::default(),
    };
    if let Some(overrides) = &input.overrides {
        if overrides.url.is_some() {
            url_from_caller = true;
        }
        overrides.apply(&mut request);
    }

    let mut vars = Vars {
        invocation: input.vars.clone(),
        ..Vars::default()
    };
    let mut environment = None;
    if let Some(ws) = workspace {
        let manifest = ws.manifest();
        vars.workspace = manifest.vars.clone();
        vars.local = ws.local().map(|l| l.vars.clone()).unwrap_or_default();
        environment = input
            .env
            .clone()
            .or_else(|| manifest.default_environment.clone());
        if let Some(env) = environment.as_deref().and_then(|k| ws.environment(k)) {
            vars.environment = env.vars.clone();
            vars.secrets = env.secrets.keys().cloned().collect();
        }
    } else if input.request.is_some() {
        // Inline, outside any workspace: `env` is refused by the handler.
        environment = None;
    }

    let target = build_target(&request, url_from_caller, &vars, environment, workspace);
    ResolvedSend {
        target: Some(target),
        workspace_root: handle.as_ref().map(|h| h.root().to_owned()),
    }
}

/// A target from its parts, for `policy.test` (no saved request, no input
/// to parse). `vars` comes from the workspace and environment when given.
pub fn test_target(
    workspaces: Option<&Workspaces>,
    workspace: Option<&str>,
    env: Option<&str>,
    method: &str,
    url: &str,
    from_caller: bool,
) -> ResolvedSend {
    let handle = workspaces.and_then(|ws| ws.resolve(workspace).ok());
    let guard = handle.as_ref().map(|h| h.read());
    let ws: Option<&Workspace> = guard.as_deref();
    let mut vars = Vars::default();
    let mut environment = env.map(str::to_owned);
    if let Some(ws) = ws {
        vars.workspace = ws.manifest().vars.clone();
        vars.local = ws.local().map(|l| l.vars.clone()).unwrap_or_default();
        environment = environment.or_else(|| ws.manifest().default_environment.clone());
        if let Some(e) = environment.as_deref().and_then(|k| ws.environment(k)) {
            vars.environment = e.vars.clone();
            vars.secrets = e.secrets.keys().cloned().collect();
        }
    }
    let method = Method::new(method).unwrap_or_else(|_| Method::get());
    let request = Request::new("", method, url);
    ResolvedSend {
        target: Some(build_target(&request, from_caller, &vars, environment, ws)),
        workspace_root: handle.as_ref().map(|h| h.root().to_owned()),
    }
}

fn saved(ws: &Workspace, id: &RequestId) -> Option<Request> {
    ws.request(id).map(|(r, _)| r.clone())
}

fn build_target(
    request: &Request,
    url_from_caller: bool,
    vars: &Vars,
    environment: Option<String>,
    workspace: Option<&Workspace>,
) -> RequestTarget {
    let literal = if url_from_caller {
        Origin::Caller
    } else {
        Origin::Workspace
    };
    let (url, origins) = render(&request.url, literal, vars);
    let (host, host_from_caller) = match host_range(&url) {
        Some(range) if origins[range.clone()].contains(&Origin::Unknown) => (None, false),
        Some(range) => (
            parse_host(&url[range.clone()]),
            origins[range].contains(&Origin::Caller),
        ),
        None => (None, false),
    };
    let mut display = url;
    let query: Vec<&KeyValue> = request.query.iter().filter(|q| q.enabled).collect();
    for (i, q) in query.iter().enumerate() {
        let sep = if i == 0 && !display.contains('?') {
            '?'
        } else {
            '&'
        };
        let (name, _) = render(&q.name, literal, vars);
        let (value, _) = render(&q.value, literal, vars);
        display.push(sep);
        display.push_str(&name);
        display.push('=');
        display.push_str(&value);
    }
    let host_from_caller = host.is_some() && host_from_caller;
    RequestTarget {
        method: request.method.as_str().to_owned(),
        url: mask_url(&display),
        host,
        environment,
        workspace: workspace.map(|w| w.manifest().name.clone()),
        host_from_caller,
    }
}

/// Renders `template`, recording each output byte's origin. Unparseable
/// templates come back as they are, of unknown origin.
fn render(template: &str, literal: Origin, vars: &Vars) -> (String, Vec<Origin>) {
    let Ok(segments) = parse(template) else {
        return (template.to_owned(), vec![Origin::Unknown; template.len()]);
    };
    let mut out = String::new();
    let mut origins = Vec::new();
    let mut push = |text: &str, origin: Origin| {
        out.push_str(text);
        origins.extend(std::iter::repeat_n(origin, text.len()));
    };
    for segment in segments {
        match segment {
            Segment::Literal { text, .. } => push(&text, literal),
            Segment::Variable { name, .. } => match vars.lookup(&name) {
                Some((value, origin)) => push(value, origin),
                None => push(&format!("{{{{{name}}}}}"), Origin::Unknown),
            },
            Segment::Dynamic { name, .. } => push(&format!("{{{{${name}}}}}"), Origin::Unknown),
        }
    }
    (out, origins)
}

/// The byte range of the host in an absolute URL string.
fn host_range(url: &str) -> Option<std::ops::Range<usize>> {
    let start = url.find("://")? + 3;
    let rest = &url[start..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_start = authority.rfind('@').map_or(0, |at| at + 1);
    let host_part = &authority[host_start..];
    let host_len = if host_part.starts_with('[') {
        host_part.find(']').map_or(host_part.len(), |i| i + 1)
    } else {
        match host_part.rfind(':') {
            Some(i) if host_part[i + 1..].chars().all(|c| c.is_ascii_digit()) => i,
            _ => host_part.len(),
        }
    };
    if host_len == 0 {
        return None;
    }
    let from = start + host_start;
    Some(from..from + host_len)
}

/// Normalizes a host the way the HTTP client will (`url`'s parser: IDNA,
/// `0x7f.1` → `127.0.0.1`, percent-decoding).
fn parse_host(host: &str) -> Option<String> {
    let parsed = url::Host::parse(host).ok()?;
    Some(normalize_host(&parsed.to_string()))
}

/// Masks a password in the userinfo and credential-like query values.
fn mask_url(url: &str) -> String {
    let mut out = url.to_owned();
    if let Some(start) = out.find("://").map(|i| i + 3) {
        let end = out[start..]
            .find(['/', '?', '#'])
            .map_or(out.len(), |i| start + i);
        if let Some(at) = out[start..end].rfind('@') {
            let userinfo = &out[start..start + at];
            if let Some(colon) = userinfo.find(':') {
                let pass = &userinfo[colon + 1..];
                if !pass.starts_with("{{") {
                    out.replace_range(start + colon + 1..start + at, REDACTED);
                }
            }
        }
    }
    let Some(q) = out.find('?') else {
        return out;
    };
    let (head, query) = out.split_at(q + 1);
    let (query, fragment) = match query.find('#') {
        Some(h) => query.split_at(h),
        None => (query, ""),
    };
    let masked: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, value)) if sensitive_param(name) && !value.starts_with("{{") => {
                format!("{name}={REDACTED}")
            }
            _ => pair.to_owned(),
        })
        .collect();
    format!("{head}{}{fragment}", masked.join("&"))
}

fn sensitive_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_sensitive_key(&lower)
        || matches!(
            lower.as_str(),
            "key" | "apikey" | "api-key" | "sig" | "signature" | "access_key" | "auth"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> Vars {
        Vars {
            invocation: [("override".to_owned(), "evil.example".to_owned())].into(),
            local: IndexMap::new(),
            secrets: vec!["token".into(), "secret_host".into()],
            environment: [("base".to_owned(), "https://api.example.com".to_owned())].into(),
            workspace: [("version".to_owned(), "v2".to_owned())].into(),
        }
    }

    fn target(url: &str, from_caller: bool) -> RequestTarget {
        let request = Request::new("", Method::get(), url);
        build_target(&request, from_caller, &vars(), Some("prod".into()), None)
    }

    #[test]
    fn resolves_plain_vars_and_keeps_secrets_as_templates() {
        let t = target("{{base}}/{{version}}/users?token={{token}}&page=1", false);
        assert_eq!(
            t.url,
            "https://api.example.com/v2/users?token={{token}}&page=1"
        );
        assert_eq!(t.host.as_deref(), Some("api.example.com"));
        assert!(!t.host_from_caller);
        assert_eq!(t.method, "GET");
    }

    #[test]
    fn host_origin() {
        // The host typed in an inline URL is the caller's.
        let t = target("https://api.example.com/x", true);
        assert!(t.host_from_caller);
        // A host from the environment is the workspace's even in an inline URL.
        let t = target("{{base}}/x", true);
        assert_eq!(t.host.as_deref(), Some("api.example.com"));
        assert!(!t.host_from_caller);
        // Invocation vars are the caller's.
        let t = target("https://{{override}}/x", false);
        assert_eq!(t.host.as_deref(), Some("evil.example"));
        assert!(t.host_from_caller);
        // A secret host is unknown.
        let t = target("https://{{secret_host}}/x", false);
        assert_eq!(t.host, None);
        assert_eq!(t.url, "https://{{secret_host}}/x");
        // A missing variable too.
        assert_eq!(target("{{nope}}/x", false).host, None);
    }

    #[test]
    fn hosts_are_normalized_like_the_http_client() {
        assert_eq!(
            target("http://0x7f000001:8080/", false).host.as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(
            target("http://[::1]:3000/", false).host.as_deref(),
            Some("::1")
        );
        assert_eq!(
            target("http://LOCALHOST./", false).host.as_deref(),
            Some("localhost")
        );
        assert_eq!(
            target("http://user:pw@Example.COM/", false).host.as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn masks_credentials() {
        assert_eq!(
            target(
                "https://u:hunter2@h.example/?api_key=abc&key=k&q=1&access_token={{t}}",
                false
            )
            .url,
            "https://u:••••@h.example/?api_key=••••&key=••••&q=1&access_token={{t}}"
        );
    }

    #[test]
    fn host_ranges() {
        let r = |u: &str| host_range(u).map(|r| u[r].to_owned());
        assert_eq!(r("https://a.b:80/x").as_deref(), Some("a.b"));
        assert_eq!(r("https://u:p@a.b/x").as_deref(), Some("a.b"));
        assert_eq!(r("http://[::1]:3000").as_deref(), Some("[::1]"));
        assert_eq!(r("http://h?x").as_deref(), Some("h"));
        assert_eq!(r("no-scheme/x"), None);
    }
}
