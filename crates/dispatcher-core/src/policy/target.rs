//! [`RequestTarget`]: what a `request.send` invocation will send, resolved
//! far enough for the policy to match and for a person to read, without
//! touching any secret.
//!
//! Variables are resolved through the same layers, in the same order, as
//! the send itself ([`VarLayers::candidates`], shared with `Scope`):
//! invocation `vars`, the run's captured values, `.dispatcher/local.toml`,
//! the environment's and the workspace's `[vars]`. Declared secrets, secret
//! captures, `{{$dynamic}}` values and missing variables stay as `{{name}}`
//! templates, so the prompt shows *which* credential is used without
//! showing it, and the keychain is never asked.
//!
//! **The host is the one the HTTP client will contact.** It comes from
//! `url::Url::parse` of the rendered URL, exactly as `prepare` parses it.
//! Each rendered byte also remembers where it came from (the environment's
//! `[vars]`, the workspace's other files, the caller, or unknown; captured
//! run values count as the caller's, since they came from responses); a small
//! scanner following the WHATWG authority rules finds which bytes form the
//! scheme, authority and host, and the result is cross-checked against
//! `url`'s host. When they disagree, the URL has whitespace or control
//! characters, or an unknown byte is in the authority, the host is unknown
//! (only rules without a host condition match, so it asks).

use std::ops::Range;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::host::normalize_host;
use crate::action::{REDACTED, is_sensitive_key};
use crate::actions::SendRequestInput;
use crate::interpolate::{Candidate, Layer, Segment, VarLayers, parse};
use crate::model::{CookieSource, KeyValue, Method, Request, SendMode};
use crate::state::{CaptureStore, RunVar, Workspaces};
use crate::workspace::{ENVIRONMENTS_DIR, LOCAL_FILE, MANIFEST_FILE, Workspace};

fn is_false(b: &bool) -> bool {
    !*b
}

/// The longest URL shown in a prompt, in characters.
const MAX_URL_CHARS: usize = 300;

/// The request an invocation is about to send, as approval prompts show it
/// and policy rules match it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RequestTarget {
    /// The HTTP method, uppercase.
    pub method: String,
    /// The URL for display: scheme, host and port (no user info), path and
    /// query. Plain variables resolved, secrets and unresolved variables as
    /// `{{name}}`, credential-like query values as `••••`, control and
    /// bidirectional characters escaped, at most 300 characters.
    pub url: String,
    /// Path and query of [`url`](Self::url), for prompts that lead with the
    /// host (`to api.example.com: POST /users`).
    pub path: String,
    /// The host the HTTP client will contact, lowercase; `None` when it
    /// isn't known before sending (it comes from a secret or an undefined
    /// variable, or the URL is malformed or ambiguous).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The environment key the request is sent in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The workspace's display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// The workspace's id (session grants are per workspace).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Some part of the scheme or authority came from the caller (an inline
    /// URL, `vars` or `overrides.url`), even when the host is unknown.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_from_caller: bool,
    /// The host is known and every byte of it came from the environment's
    /// own `[vars]` (e.g. its `base_url`), nothing from the caller: the only
    /// case where an environment `allow` rule vouches for it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub host_from_environment: bool,
    /// How the request is sent (`direct` unless given): `impersonated` and
    /// `in_page` use the user's browser session.
    #[serde(default, skip_serializing_if = "SendMode::is_direct")]
    pub mode: SendMode,
    /// `browser` when the user's synced browser cookies are added.
    #[serde(default, skip_serializing_if = "CookieSource::is_none")]
    pub cookies: CookieSource,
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

    /// What an "Allow for session" answer covers: the host, the environment,
    /// the workspace and the method class, e.g. `write requests to
    /// api.example.com in prod (workspace 0b8f…)`.
    pub fn grant_scope(&self) -> String {
        let host = self.host.clone().unwrap_or_else(|| self.url.clone());
        let mut scope = match &self.environment {
            Some(env) => format!("{} requests to {host} in {env}", self.method_class()),
            None => format!(
                "{} requests to {host} (no environment)",
                self.method_class()
            ),
        };
        if let Some(id) = &self.workspace_id {
            scope.push_str(&format!(" (workspace {id})"));
        }
        sanitize(&scope, 500)
    }
}

/// What an approval policy found out about the request an invocation
/// sends, handed to the handler (`ActionContext::policy_check`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TargetCheck {
    /// The policy doesn't resolve requests, or the action sends none.
    #[default]
    NotApplicable,
    /// A `request.send` whose request couldn't be worked out (e.g. the
    /// saved request didn't exist yet).
    Unresolved,
    /// The request the policy decided on.
    Resolved(RequestTarget),
}

impl TargetCheck {
    pub fn target(&self) -> Option<&RequestTarget> {
        match self {
            Self::Resolved(t) => Some(t),
            Self::NotApplicable | Self::Unresolved => None,
        }
    }
}

/// A resolved `request.send`: the target (when it could be worked out) and
/// the workspace whose policy file applies.
#[derive(Debug, Clone, Default)]
pub struct ResolvedSend {
    pub target: Option<RequestTarget>,
    pub workspace_root: Option<PathBuf>,
}

/// Where a byte of the rendered URL came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The environment's own `[vars]`.
    Environment,
    /// The workspace's other files: a saved request's literal text,
    /// workspace `[vars]`, `.dispatcher/local.toml`.
    Workspace,
    /// The caller: an inline URL, `overrides.url`, invocation `vars`, and
    /// values captured earlier in the run (they came from responses, which
    /// a caller may control).
    Caller,
    /// Not known before sending: a secret, a dynamic value, a missing
    /// variable, an unparseable template.
    Unknown,
    /// Not known before sending, and the caller's: a secret captured
    /// earlier in the run.
    CallerUnknown,
}

impl Origin {
    fn is_caller(self) -> bool {
        matches!(self, Self::Caller | Self::CallerUnknown)
    }

    fn is_unknown(self) -> bool {
        matches!(self, Self::Unknown | Self::CallerUnknown)
    }
}

/// What `name` renders as before sending, and where it came from: the
/// first of [`VarLayers::candidates`], as `Scope::resolve` takes it, except
/// that secrets (which only the send may read) stay as templates.
fn lookup<'a>(vars: &'a VarLayers, name: &'a str) -> (Option<&'a str>, Origin) {
    match vars.candidates(name).next() {
        Some(Candidate::Plain { value, layer }) => {
            let origin = match layer {
                Layer::Invocation | Layer::Run => Origin::Caller,
                Layer::Environment => Origin::Environment,
                Layer::Local | Layer::Workspace => Origin::Workspace,
                Layer::Secret | Layer::ProcessEnv => Origin::Unknown,
            };
            (Some(value), origin)
        }
        Some(Candidate::RunSecret(_)) => (None, Origin::CallerUnknown),
        // A declared secret with no stored value falls through to the
        // layers below when sending; unknown here either way.
        Some(Candidate::DeclaredSecret) | None => (None, Origin::Unknown),
    }
}

/// The request `request` would send from `ws` (if any) in environment
/// `env` (else the workspace's default) with invocation `vars` and the
/// run's captured values `run`.
/// `url_from_caller`: the URL template itself is the caller's (an inline
/// request or `overrides.url`). The send handler calls this on the files it
/// actually reloaded, to check that what it sends is what was evaluated.
pub fn resolve_request(
    ws: Option<&Workspace>,
    request: &Request,
    url_from_caller: bool,
    env: Option<&str>,
    vars: &IndexMap<String, String>,
    run: &IndexMap<String, RunVar>,
) -> RequestTarget {
    let environment = match ws {
        Some(ws) => env
            .map(str::to_owned)
            .or_else(|| ws.manifest().default_environment.clone()),
        None => None,
    };
    let mut vars = match ws {
        Some(ws) => VarLayers::for_workspace(ws, environment.as_deref(), vars.clone()),
        None => VarLayers {
            invocation: vars.clone(),
            ..VarLayers::default()
        },
    };
    vars.run = run.clone();
    build_target(request, url_from_caller, &vars, environment, ws)
}

/// Re-reads what a send will read (the manifest, the environment, the local
/// file and the saved request) so the policy sees the files as they are on
/// disk now, not as they were loaded. Errors are left for the handler.
fn reload(ws: &mut Workspace, id: Option<&crate::id::RequestId>, env: Option<&str>) {
    let _ = ws.reload_file(Path::new(MANIFEST_FILE));
    let key = env
        .map(str::to_owned)
        .or_else(|| ws.manifest().default_environment.clone());
    if let Some(key) = key {
        let _ = ws.reload_file(&Path::new(ENVIRONMENTS_DIR).join(format!("{key}.toml")));
    }
    let _ = ws.reload_file(Path::new(LOCAL_FILE));
    if let Some(id) = id {
        let _ = ws.reload_request(id);
    }
}

/// Resolves a `request.send` input, re-reading the workspace files it uses
/// first. Without `workspaces` (or when the saved request doesn't exist)
/// only inline requests resolve. `captures` holds the values of the input's
/// `run`.
pub fn resolve_send(
    workspaces: Option<&Workspaces>,
    captures: Option<&CaptureStore>,
    input: &Value,
) -> ResolvedSend {
    let Ok(input) = serde_json::from_value::<SendRequestInput>(input.clone()) else {
        return ResolvedSend::default();
    };
    let handle = match (&input.id, &input.workspace, workspaces) {
        (Some(_), selector, Some(ws)) => ws.resolve(selector.as_deref()).ok(),
        (None, Some(selector), Some(ws)) => ws.resolve(Some(selector)).ok(),
        _ => None,
    };
    let workspace_root = handle.as_ref().map(|h| h.root().to_owned());
    let mut guard = handle.as_ref().map(|h| h.write());
    if let Some(ws) = guard.as_deref_mut() {
        reload(ws, input.id.as_ref(), input.env.as_deref());
    }
    let workspace: Option<&Workspace> = guard.as_deref();

    let (mut request, mut url_from_caller) = match (&input.id, &input.request) {
        (Some(id), None) => match workspace.and_then(|ws| ws.request(id)) {
            Some((request, _)) => (request.clone(), false),
            None => {
                return ResolvedSend {
                    target: None,
                    workspace_root,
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
    let run = match (&input.run, captures) {
        (Some(run), Some(store)) => store.vars(run),
        _ => IndexMap::new(),
    };
    let target = resolve_request(
        workspace,
        &request,
        url_from_caller,
        input.env.as_deref(),
        &input.vars,
        &run,
    );
    ResolvedSend {
        target: Some(target),
        workspace_root,
    }
}

/// A target from its parts, for `policy.test`. The workspace's (and
/// environment's) variables apply when a workspace is given or open.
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
    let method = Method::new(method).unwrap_or_else(|_| Method::get());
    let request = Request::new("", method, url);
    ResolvedSend {
        target: Some(resolve_request(
            ws,
            &request,
            from_caller,
            env,
            &IndexMap::new(),
            &IndexMap::new(),
        )),
        workspace_root: handle.as_ref().map(|h| h.root().to_owned()),
    }
}

fn build_target(
    request: &Request,
    url_from_caller: bool,
    vars: &VarLayers,
    environment: Option<String>,
    workspace: Option<&Workspace>,
) -> RequestTarget {
    let literal = if url_from_caller {
        Origin::Caller
    } else {
        Origin::Workspace
    };
    let (rendered, origins) = render(&request.url, literal, vars);
    let parts = analyze(&rendered, &origins);

    let mut query = String::new();
    for (i, q) in request.query.iter().filter(|q| q.enabled).enumerate() {
        let KeyValue { name, value, .. } = q;
        let first = i == 0 && !rendered.contains('?');
        query.push(if first { '?' } else { '&' });
        query.push_str(&render(name, literal, vars).0);
        query.push('=');
        query.push_str(&render(value, literal, vars).0);
    }

    let (url, path) = match &parts.layout {
        Some(layout) => {
            let path = mask_query(&format!("{}{query}", &rendered[layout.authority_end..]));
            let shown_authority = &rendered[layout.host_start..layout.authority_end];
            (
                sanitize(
                    &format!("{}://{shown_authority}{path}", layout.scheme),
                    MAX_URL_CHARS,
                ),
                sanitize(&path, MAX_URL_CHARS),
            )
        }
        None => {
            let whole = sanitize(&mask_query(&format!("{rendered}{query}")), MAX_URL_CHARS);
            (whole.clone(), whole)
        }
    };
    RequestTarget {
        method: request.method.as_str().to_owned(),
        url,
        path,
        host: parts.host,
        environment,
        workspace: workspace.map(|w| sanitize(&w.manifest().name, 80)),
        workspace_id: workspace.map(|w| w.manifest().id.clone()),
        host_from_caller: parts.from_caller,
        host_from_environment: parts.from_environment,
        mode: request.mode,
        cookies: request.cookies,
    }
}

/// Renders `template`, recording each output byte's origin. Unparseable
/// templates come back as they are, of unknown origin.
fn render(template: &str, literal: Origin, vars: &VarLayers) -> (String, Vec<Origin>) {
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
            Segment::Variable { name, .. } => match lookup(vars, &name) {
                (Some(value), origin) => push(value, origin),
                (None, origin) => push(&format!("{{{{{name}}}}}"), origin),
            },
            Segment::Dynamic { name, .. } => push(&format!("{{{{${name}}}}}"), Origin::Unknown),
        }
    }
    (out, origins)
}

/// Where the scheme, authority and host are in a rendered URL.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Layout {
    scheme: String,
    /// The host and port, after any user info.
    host_start: usize,
    host: Range<usize>,
    authority_end: usize,
}

#[derive(Debug, Default)]
struct Parts {
    layout: Option<Layout>,
    host: Option<String>,
    from_caller: bool,
    from_environment: bool,
}

/// Finds the authority the way the WHATWG URL parser does for the special
/// schemes `http` and `https`: after `scheme:`, any run of `/` and `\`, then
/// up to the first `/`, `\`, `?` or `#`; the host follows the last `@` and
/// ends at a `:` outside brackets. `None` for other schemes.
fn layout(url: &str) -> Option<Layout> {
    let colon = url.find(':')?;
    let scheme = url[..colon].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let bytes = url.as_bytes();
    let mut start = colon + 1;
    while start < bytes.len() && matches!(bytes[start], b'/' | b'\\') {
        start += 1;
    }
    let authority_end = url[start..]
        .find(['/', '\\', '?', '#'])
        .map_or(url.len(), |i| start + i);
    let authority = &url[start..authority_end];
    let host_start = start + authority.rfind('@').map_or(0, |at| at + 1);
    let host_part = &url[host_start..authority_end];
    let host_len = if host_part.starts_with('[') {
        host_part.find(']').map(|i| i + 1)?
    } else {
        host_part.find(':').unwrap_or(host_part.len())
    };
    Some(Layout {
        scheme,
        host_start,
        host: host_start..host_start + host_len,
        authority_end,
    })
}

fn analyze(rendered: &str, origins: &[Origin]) -> Parts {
    let any = |range: Range<usize>, f: fn(Origin) -> bool| origins[range].iter().any(|o| f(*o));
    // Whitespace and control characters are stripped or ignored by URL
    // parsers in ways a scanner shouldn't try to follow.
    let clean = !rendered
        .chars()
        .any(|c| c.is_whitespace() || c.is_control());
    let Some(layout) = layout(rendered).filter(|_| clean) else {
        return Parts {
            from_caller: any(0..rendered.len(), Origin::is_caller),
            ..Parts::default()
        };
    };
    let head = 0..layout.authority_end;
    let from_caller = any(head.clone(), Origin::is_caller);
    let unknown = any(head, Origin::is_unknown);
    let scanned = url::Host::parse(&rendered[layout.host.clone()])
        .ok()
        .map(|h| normalize_host(&h.to_string()));
    // What the HTTP client will contact (`prepare` parses the URL the same way).
    let parsed = url::Url::parse(rendered)
        .ok()
        .and_then(|u| u.host_str().map(normalize_host));
    let host = match (unknown, scanned, parsed) {
        (false, Some(a), Some(b)) if a == b => Some(a),
        _ => None,
    };
    let from_environment = host.is_some()
        && !from_caller
        && !layout.host.is_empty()
        && origins[layout.host.clone()]
            .iter()
            .all(|o| *o == Origin::Environment);
    Parts {
        layout: Some(layout),
        host,
        from_caller,
        from_environment,
    }
}

/// Escapes control and bidirectional-formatting characters (so a prompt
/// can't be rewritten by what it shows) and cuts `text` to `max`
/// characters.
pub fn sanitize(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for c in text.chars() {
        let piece = if c.is_control() || is_bidi(c) || is_invisible(c) {
            format!("\\u{{{:x}}}", c as u32)
        } else {
            c.to_string()
        };
        count += piece.chars().count();
        if count > max {
            out.push('…');
            return out;
        }
        out.push_str(&piece);
    }
    out
}

/// Characters that render as nothing (or as a line break) and could hide
/// or split text: line and paragraph separators, zero-width characters,
/// word joiner, BOM, soft hyphen.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00ad}' | '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}'
    )
}

fn is_bidi(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Masks credential-like query values.
fn mask_query(path: &str) -> String {
    let Some(q) = path.find('?') else {
        return path.to_owned();
    };
    let (head, query) = path.split_at(q + 1);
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

    fn vars() -> VarLayers {
        VarLayers {
            invocation: [("override".to_owned(), "evil.example".to_owned())].into(),
            run: [
                (
                    "captured_base".to_owned(),
                    RunVar {
                        value: crate::secrets::Secret::new("http://127.0.0.1:9"),
                        secret: false,
                    },
                ),
                (
                    "captured_token".to_owned(),
                    RunVar {
                        value: crate::secrets::Secret::new("tok"),
                        secret: true,
                    },
                ),
                (
                    "user_id".to_owned(),
                    RunVar {
                        value: crate::secrets::Secret::new("42"),
                        secret: false,
                    },
                ),
            ]
            .into(),
            local: [("local_host".to_owned(), "https://me.example.com".to_owned())].into(),
            secrets: vec!["token".into(), "secret_host".into(), "api_token".into()],
            environment: [
                ("base".to_owned(), "https://api.example.com".to_owned()),
                ("host".to_owned(), "api.example.com".to_owned()),
            ]
            .into(),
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
        assert_eq!(t.path, "/v2/users?token={{token}}&page=1");
        assert_eq!(t.host.as_deref(), Some("api.example.com"));
        assert!(!t.host_from_caller);
        assert!(t.host_from_environment);
        assert_eq!(t.method, "GET");
    }

    #[test]
    fn host_origin() {
        // The host typed in an inline URL is the caller's.
        let t = target("https://api.example.com/x", true);
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);
        // A host from the environment's vars, even in an inline URL whose
        // scheme is the caller's, is still the caller's authority.
        let t = target("https://{{host}}/x", true);
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);
        // A whole base URL from the environment is the environment's.
        let t = target("{{base}}/x", true);
        assert_eq!(t.host.as_deref(), Some("api.example.com"));
        assert!(!t.host_from_caller);
        assert!(t.host_from_environment);
        // A literal in a saved request, or local vars, are not the environment's.
        assert!(!target("https://api.example.com/x", false).host_from_environment);
        assert!(!target("{{local_host}}/x", false).host_from_environment);
        assert!(target("https://{{host}}/x", false).host_from_environment);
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
    fn run_vars_resolve_like_the_send_and_are_the_callers() {
        // Regression: the policy ignored the run, so a captured `base`
        // shadowing the environment's still looked like the environment's
        // host (and got its allow), while the send went to the capture.
        let mut shadowed = vars();
        shadowed.run.insert(
            "base".to_owned(),
            RunVar {
                value: crate::secrets::Secret::new("http://127.0.0.1:9"),
                secret: false,
            },
        );
        let request = Request::new("", Method::get(), "{{base}}/health");
        let t = build_target(&request, false, &shadowed, Some("dev".into()), None);
        assert_eq!(t.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(t.url, "http://127.0.0.1:9/health");
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);

        let t = target("{{captured_base}}/x", false);
        assert_eq!(t.host.as_deref(), Some("127.0.0.1"));
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);
        // A secret capture in the host: unknown, and the caller's.
        let t = target("https://{{captured_token}}.example.com/", false);
        assert_eq!(t.host, None);
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);
        // In the path or query only, the host is still the environment's.
        let t = target("{{base}}/users/{{user_id}}?t={{captured_token}}", false);
        assert_eq!(t.host.as_deref(), Some("api.example.com"));
        assert_eq!(
            t.url,
            "https://api.example.com/users/42?t={{captured_token}}"
        );
        assert!(!t.host_from_caller);
        assert!(t.host_from_environment);
        // Invocation vars still win over run vars.
        let mut both = vars();
        both.invocation.insert("user_id".to_owned(), "7".to_owned());
        let request = Request::new("", Method::get(), "{{base}}/users/{{user_id}}");
        let t = build_target(&request, false, &both, None, None);
        assert_eq!(t.path, "/users/7");
    }

    #[test]
    fn an_unknown_host_from_the_caller_is_still_the_callers() {
        // Regression: a secret inside a caller-typed host was "unknown, not
        // the caller's", so an environment allow let it through (and leaked
        // the token in the DNS name).
        let t = target("https://{{api_token}}.evil.com/", true);
        assert_eq!(t.host, None);
        assert!(t.host_from_caller);
        assert!(!t.host_from_environment);
    }

    #[test]
    fn the_host_is_the_one_the_http_client_contacts() {
        // Regression: a hand parser read these as localhost; WHATWG URL
        // parsing (and the HTTP client) contacts evil.com.
        for url in [
            "http://evil.com\\@localhost/",
            "http://evil.com:80\\@localhost/",
            "http://evil.com:\\@localhost/",
            "HTTP://evil.com\\@localhost/",
        ] {
            let t = target(url, false);
            assert_ne!(t.host.as_deref(), Some("localhost"), "{url}");
            let real = url::Url::parse(url).unwrap();
            assert_eq!(t.host.as_deref(), real.host_str(), "{url}");
        }
        // Leading whitespace or control characters: unknown, never localhost.
        for url in [
            " http://evil.com\\@localhost/",
            "http://loc\talhost/",
            "\u{0}http://localhost/",
        ] {
            assert_eq!(target(url, false).host, None, "{url:?}");
        }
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
        assert_eq!(target("ftp://localhost/", false).host, None);
    }

    #[test]
    fn display_drops_user_info_masks_and_escapes() {
        let t = target(
            "https://localhost:hunter2@h.example/?api_key=abc&key=k&q=1&access_token={{t}}",
            false,
        );
        assert_eq!(t.host.as_deref(), Some("h.example"));
        assert_eq!(
            t.url,
            "https://h.example/?api_key=••••&key=••••&q=1&access_token={{t}}"
        );
        let t = target(
            "https://a.example/a\u{200b}b\u{2028}c\u{00ad}d\u{2060}e",
            false,
        );
        // (U+2028 is whitespace, so the host is unknown and the whole URL shows.)
        assert_eq!(t.host, None);
        assert_eq!(
            t.url,
            "https://a.example/a\\u{200b}b\\u{2028}c\\u{ad}d\\u{2060}e"
        );
        let t = target("https://a.example/\u{202e}txt.exe", false);
        assert_eq!(t.host.as_deref(), Some("a.example"));
        assert_eq!(t.path, "/\\u{202e}txt.exe");
        // A control character: escaped, and the host is unknown.
        let t = target("https://a.example/x\u{1b}[2J\nAllow?", false);
        assert_eq!(t.host, None);
        assert_eq!(t.url, "https://a.example/x\\u{1b}[2J\\u{a}Allow?");
        let long = format!("https://a.example/{}", "x".repeat(1000));
        assert!(target(&long, false).url.chars().count() <= MAX_URL_CHARS + 1);
    }

    #[test]
    fn layouts() {
        let l = |u: &str| layout(u).map(|l| u[l.host].to_owned());
        assert_eq!(l("https://a.b:80/x").as_deref(), Some("a.b"));
        assert_eq!(l("https://u:p@a.b/x").as_deref(), Some("a.b"));
        assert_eq!(l("http://[::1]:3000").as_deref(), Some("[::1]"));
        assert_eq!(l("http://h?x").as_deref(), Some("h"));
        assert_eq!(l("http:\\\\h/x").as_deref(), Some("h"));
        assert_eq!(l("no-scheme/x"), None);
    }
}
