//! `.http` files, the plain-text request format of the JetBrains HTTP Client
//! and the VS Code REST Client: [`from_http`] reads one into requests,
//! [`to_http`] writes requests as one.
//!
//! # What is read
//!
//! - Requests are separated by lines starting with `###`; the text after
//!   `###` names the next request, else `# @name NAME` does.
//! - The request line is `METHOD URL [HTTP/x]`; without a method it is a
//!   `GET`. Lines starting with `?` or `&` right after it continue the URL.
//! - `Name: value` header lines follow until a blank line; a commented-out
//!   header (`# Name: value`) becomes a disabled header. Then the body, to
//!   the end of the request (trailing blank and comment lines dropped).
//! - `{{variables}}` are kept as written: the syntax is Dispatcher's.
//!   Dynamic values Dispatcher doesn't have (`{{$uuid}}`) and references to
//!   other requests' responses are reported.
//! - `# @no-redirect` and `# @timeout N [ms|s|m]` become request settings.
//!
//! # What is reported and skipped
//!
//! Everything else becomes a [`HttpDiagnostic`] with its line number, never
//! an error: `@name = value` file variables (also listed in
//! [`HttpImport::variables`]), other `# @directives`, pre-request scripts
//! (`< {% %}`), response handlers (`> {% %}`, `> file.js`), response
//! references (`<> file`), file bodies (`< ./file`: the body is not
//! imported), output redirects (`>> file`), multipart bodies (kept as text)
//! and `WEBSOCKET`/`GRPC`/`GRAPHQL` requests (skipped).
//!
//! # What is written
//!
//! [`to_http`] writes the same subset, so `from_http(to_http(r))` gives `r`
//! back for requests in the canonical shape `body_from` produces (the
//! `Content-Type` a body implies is not stored as a header). Disabled
//! headers are written commented out; disabled query parameters and form
//! fields, send modes and browser cookies can't be expressed and are
//! warnings.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::credentials::is_credential_param;
use super::to_curl::encode_template;
use super::{DEFAULT_TEXT_TYPE, FORM_TYPE, JSON_TYPE, body_from, default_name, essence, split_url};
use crate::interpolate::{Segment, TemplateError, parse};
use crate::model::{Body, CookieSource, KeyValue, Method, Request, SendMode};

/// Request methods that need no all-caps spelling to be recognized.
const METHODS: &[&str] = &[
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
];

/// Request "methods" of other protocols the clients support.
const UNSUPPORTED_METHODS: &[&str] = &["WEBSOCKET", "GRPC", "GRAPHQL"];

/// What a diagnostic is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HttpDiagnosticKind {
    /// `@name = value`: a file variable (listed in `variables`, not imported).
    FileVariable,
    /// A `# @directive` Dispatcher doesn't use.
    Directive,
    /// `< {% ... %}` or `< script.js` before the request line.
    PreRequestScript,
    /// `> {% ... %}` or `> handler.js` after the request.
    ResponseHandler,
    /// `<> previous-response.json`.
    ResponseReference,
    /// `< ./file` as (part of) the body: the body is not imported.
    FileBody,
    /// `>> file` or `>>! file`.
    OutputRedirect,
    /// A `WEBSOCKET`, `GRPC` or `GRAPHQL` request: skipped.
    UnsupportedRequest,
    /// A multipart body, imported as text.
    Multipart,
    /// A `{{...}}` Dispatcher can't resolve as written.
    Variable,
    /// A line that doesn't fit where it is (ignored).
    InvalidLine,
}

/// Something in the file that was skipped or approximated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HttpDiagnostic {
    /// 1-based line number in the file.
    pub line: usize,
    pub kind: HttpDiagnosticKind,
    pub message: String,
}

/// An `@name = value` line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FileVariable {
    pub name: String,
    /// The value as written; absent when the name looks like a credential
    /// (token, password, key, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// 1-based line number in the file.
    pub line: usize,
}

/// One request read from the file.
#[derive(Clone, Debug, PartialEq)]
pub struct HttpRequest {
    /// 1-based line number of its request line.
    pub line: usize,
    pub request: Request,
}

/// The result of reading an `.http` file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HttpImport {
    /// The requests, in file order.
    pub requests: Vec<HttpRequest>,
    /// File variables, in file order.
    pub variables: Vec<FileVariable>,
    /// What was skipped or approximated, in file order.
    pub diagnostics: Vec<HttpDiagnostic>,
}

impl HttpImport {
    fn diag(&mut self, line: usize, kind: HttpDiagnosticKind, message: impl Into<String>) {
        self.diagnostics.push(HttpDiagnostic {
            line,
            kind,
            message: message.into(),
        });
    }
}

/// Reads an `.http` file. Never fails: whatever isn't understood is a
/// diagnostic, and a file with no request line gives no requests.
pub fn from_http(text: &str) -> HttpImport {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = HttpImport::default();
    let mut title: Option<String> = None;
    let mut block: Vec<(usize, &str)> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.starts_with("###") {
            parse_block(title.take(), &block, &mut out);
            block.clear();
            let text = line.trim_start_matches('#').trim();
            title = (!text.is_empty()).then(|| text.to_owned());
        } else {
            block.push((index + 1, line));
        }
    }
    parse_block(title, &block, &mut out);
    out.diagnostics.sort_by_key(|d| d.line);
    out
}

#[derive(Default)]
struct Directives {
    name: Option<String>,
    no_redirect: bool,
    timeout_ms: Option<u64>,
}

/// The text of a `#` or `//` comment line (trimmed), if it is one.
fn comment(trimmed: &str) -> Option<&str> {
    trimmed
        .strip_prefix('#')
        .or_else(|| trimmed.strip_prefix("//"))
        .map(str::trim)
}

fn is_token(name: &str) -> bool {
    Method::new(name).is_ok()
}

/// `Name: value`, with a valid header name.
fn header(text: &str) -> Option<(&str, &str)> {
    let (name, value) = text.split_once(':')?;
    let name = name.trim();
    is_token(name).then(|| (name, value.trim()))
}

/// `< ./file` or `<@ ./file` (VS Code's "with variables"): a body from a
/// file. `<root>` or `<?xml` is body text.
fn is_file_ref(line: &str) -> bool {
    line.strip_prefix('<')
        .is_some_and(|rest| rest.starts_with([' ', '\t', '@']))
}

/// Skips a `{% ... %}` script that opens on `lines[start]`; returns the
/// index after its last line.
fn skip_script(lines: &[(usize, &str)], start: usize) -> usize {
    let first = lines.get(start).map_or("", |(_, l)| l);
    let after_open = first.find("{%").map_or("", |p| &first[p + 2..]);
    if after_open.contains("%}") {
        return start + 1;
    }
    let mut next = start + 1;
    while let Some((_, line)) = lines.get(next) {
        next += 1;
        if line.contains("%}") {
            break;
        }
    }
    next
}

/// A response handler, response reference or output redirect at
/// `lines[i]`: reports it and returns the index after it.
fn trailer(lines: &[(usize, &str)], i: usize, out: &mut HttpImport) -> Option<usize> {
    let &(n, line) = lines.get(i)?;
    if let Some(target) = line.strip_prefix(">>") {
        let target = target.trim_start_matches('!').trim();
        out.diag(
            n,
            HttpDiagnosticKind::OutputRedirect,
            format!("output redirect to {target:?} skipped: Dispatcher keeps responses itself"),
        );
        return Some(i + 1);
    }
    if let Some(target) = line.strip_prefix("<>") {
        out.diag(
            n,
            HttpDiagnosticKind::ResponseReference,
            format!("response reference {:?} skipped", target.trim()),
        );
        return Some(i + 1);
    }
    let rest = line.strip_prefix('>')?.trim();
    if rest.starts_with("{%") {
        out.diag(
            n,
            HttpDiagnosticKind::ResponseHandler,
            "response handler script (> {% ... %}) skipped",
        );
        Some(skip_script(lines, i))
    } else {
        out.diag(
            n,
            HttpDiagnosticKind::ResponseHandler,
            format!("response handler {rest:?} skipped"),
        );
        Some(i + 1)
    }
}

fn parse_block(title: Option<String>, lines: &[(usize, &str)], out: &mut HttpImport) {
    let mut directives = Directives::default();
    let mut i = 0;

    // Comments, directives, file variables and scripts before the request line.
    let (line_no, request_line) = loop {
        let Some(&(n, line)) = lines.get(i) else {
            return;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            i += 1;
        } else if let Some(text) = comment(trimmed) {
            if let Some(directive) = text.strip_prefix('@') {
                parse_directive(n, directive, &mut directives, out);
            }
            i += 1;
        } else if let Some(rest) = trimmed.strip_prefix('@') {
            file_variable(n, rest, out);
            i += 1;
        } else if let Some(rest) = trimmed.strip_prefix('<') {
            if rest.trim_start().starts_with("{%") {
                out.diag(
                    n,
                    HttpDiagnosticKind::PreRequestScript,
                    "pre-request script (< {% ... %}) skipped",
                );
                i = skip_script(lines, i);
            } else {
                out.diag(
                    n,
                    HttpDiagnosticKind::PreRequestScript,
                    format!("pre-request script {:?} skipped", rest.trim()),
                );
                i += 1;
            }
        } else {
            i += 1;
            break (n, trimmed);
        }
    };

    let (method, mut url) = split_request_line(request_line);
    if UNSUPPORTED_METHODS.contains(&method.as_str()) {
        out.diag(
            line_no,
            HttpDiagnosticKind::UnsupportedRequest,
            format!("{method} request skipped: Dispatcher sends HTTP requests only"),
        );
        return;
    }
    while let Some(&(_, line)) = lines.get(i) {
        let trimmed = line.trim();
        if trimmed.starts_with('?') || trimmed.starts_with('&') {
            url.push_str(trimmed);
            i += 1;
        } else {
            break;
        }
    }

    // Headers, then the body.
    let mut headers: Vec<KeyValue> = Vec::new();
    let mut body_lines: Vec<&str> = Vec::new();
    let mut in_body = false;
    let mut finished = false;
    let mut file_body = false;
    while let Some(&(n, line)) = lines.get(i) {
        if let Some(next) = trailer(lines, i, out) {
            finished = true;
            i = next;
            continue;
        }
        i += 1;
        let trimmed = line.trim();
        if finished {
            if !trimmed.is_empty() && comment(trimmed).is_none() {
                out.diag(
                    n,
                    HttpDiagnosticKind::InvalidLine,
                    "text after a response handler ignored",
                );
            }
        } else if is_file_ref(line) {
            in_body = true;
            file_body = true;
            out.diag(
                n,
                HttpDiagnosticKind::FileBody,
                format!(
                    "body from file {:?} not imported: the request has no body; \
                     paste the content in Dispatcher",
                    line[1..].trim_start_matches('@').trim()
                ),
            );
        } else if in_body {
            body_lines.push(line);
        } else if trimmed.is_empty() {
            in_body = true;
        } else if let Some(text) = comment(trimmed) {
            if let Some((name, value)) = header(text) {
                headers.push(KeyValue {
                    name: name.to_owned(),
                    value: value.to_owned(),
                    enabled: false,
                });
            }
        } else if let Some((name, value)) = header(trimmed) {
            headers.push(KeyValue::new(name, value));
        } else {
            out.diag(
                n,
                HttpDiagnosticKind::InvalidLine,
                "not a header (Name: value) and ignored; the body starts after a blank line",
            );
        }
    }

    while body_lines
        .last()
        .is_some_and(|l| l.trim().is_empty() || comment(l.trim()).is_some())
    {
        body_lines.pop();
    }
    let start = body_lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(body_lines.len());
    let content = body_lines[start..].join("\n");
    let body = if file_body || content.is_empty() {
        Body::None
    } else {
        make_body(content, &mut headers, line_no, out)
    };

    let (base, query) = split_url(&url);
    let name = title
        .or(directives.name)
        .unwrap_or_else(|| default_name(method.as_str(), &base));
    let mut request = Request::new(name, method, base);
    request.query = query;
    request.headers = headers;
    request.body = body;
    if directives.no_redirect {
        request.settings.follow_redirects = Some(false);
    }
    request.settings.timeout_ms = directives.timeout_ms;
    check_templates(&request, line_no, out);
    out.requests.push(HttpRequest {
        line: line_no,
        request,
    });
}

/// `METHOD URL HTTP/1.1`, `METHOD URL` or `URL`.
fn split_request_line(line: &str) -> (Method, String) {
    let mut rest = line;
    if let Some((before, last)) = line.rsplit_once(char::is_whitespace)
        && last.starts_with("HTTP/")
    {
        rest = before.trim_end();
    }
    if let Some((first, url)) = rest.split_once(char::is_whitespace) {
        let url = url.trim();
        let looks_like_method = METHODS.iter().any(|m| m.eq_ignore_ascii_case(first))
            || first.bytes().all(|b| b.is_ascii_uppercase());
        if !url.is_empty()
            && looks_like_method
            && let Ok(method) = Method::new(first)
        {
            return (method, url.to_owned());
        }
    }
    (Method::get(), rest.to_owned())
}

fn parse_directive(n: usize, directive: &str, directives: &mut Directives, out: &mut HttpImport) {
    let key_end = directive
        .find(|c: char| c.is_whitespace() || c == '=')
        .unwrap_or(directive.len());
    let (key, value) = directive.split_at(key_end);
    let value = value.trim().trim_start_matches('=').trim();
    match key {
        "name" if !value.is_empty() => directives.name = Some(value.to_owned()),
        "no-redirect" => directives.no_redirect = true,
        "timeout" => match parse_duration(value) {
            Some(ms) => directives.timeout_ms = Some(ms),
            None => out.diag(
                n,
                HttpDiagnosticKind::Directive,
                format!("@timeout {value:?} is not a duration (N, N ms, N s or N m); ignored"),
            ),
        },
        "prompt" => out.diag(
            n,
            HttpDiagnosticKind::Directive,
            format!(
                "@prompt {value} ignored: pass the value as a variable instead (--var {}=...)",
                value.split_whitespace().next().unwrap_or("NAME")
            ),
        ),
        _ => out.diag(
            n,
            HttpDiagnosticKind::Directive,
            format!("@{key} is not supported; ignored"),
        ),
    }
}

/// Milliseconds from `600`, `600 s`, `500 ms` or `2 m`.
fn parse_duration(value: &str) -> Option<u64> {
    let value = value.trim();
    let digits = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let n: u64 = value[..digits].parse().ok()?;
    let factor = match value[digits..].trim() {
        "" | "s" => 1000,
        "ms" => 1,
        "m" => 60_000,
        _ => return None,
    };
    n.checked_mul(factor)
}

fn file_variable(n: usize, rest: &str, out: &mut HttpImport) {
    let parsed = rest.split_once('=').and_then(|(name, value)| {
        let name = name.trim();
        (!name.is_empty() && !name.contains(char::is_whitespace)).then(|| (name, value.trim()))
    });
    let Some((name, value)) = parsed else {
        out.diag(
            n,
            HttpDiagnosticKind::InvalidLine,
            "not a file variable (@name = value) and ignored",
        );
        return;
    };
    out.variables.push(FileVariable {
        name: name.to_owned(),
        value: (!is_credential_param(name)).then(|| value.to_owned()),
        line: n,
    });
    out.diag(
        n,
        HttpDiagnosticKind::FileVariable,
        format!(
            "file variable @{name} not imported: define it in an environment, or pass it \
             when sending (--var {name}=...)"
        ),
    );
}

/// Builds the body: by `Content-Type` like a cURL import (the implied
/// header is removed); without one, JSON-shaped text is JSON and anything
/// else plain text.
fn make_body(content: String, headers: &mut Vec<KeyValue>, n: usize, out: &mut HttpImport) -> Body {
    let content_type = headers
        .iter()
        .find(|h| h.enabled && h.name.eq_ignore_ascii_case("content-type"))
        .map(|h| h.value.clone());
    match content_type {
        Some(ct) => {
            if essence(&ct).starts_with("multipart/") {
                out.diag(
                    n,
                    HttpDiagnosticKind::Multipart,
                    "multipart body imported as text: Dispatcher has no multipart bodies yet",
                );
            }
            body_from(content, headers)
        }
        None => {
            let trimmed = content.trim_start();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && serde_json::from_str::<serde_json::Value>(&content).is_ok()
            {
                Body::Json { content }
            } else {
                Body::Text {
                    content,
                    content_type: None,
                }
            }
        }
    }
}

/// Reports `{{...}}` that Dispatcher can't resolve as written.
fn check_templates(request: &Request, n: usize, out: &mut HttpImport) {
    let mut texts: Vec<&str> = vec![&request.url];
    for kv in request.query.iter().chain(&request.headers) {
        texts.push(&kv.name);
        texts.push(&kv.value);
    }
    match &request.body {
        Body::None => {}
        Body::Json { content } | Body::Text { content, .. } => texts.push(content),
        Body::Form { fields } => {
            for kv in fields {
                texts.push(&kv.name);
                texts.push(&kv.value);
            }
        }
    }
    let mut messages: Vec<String> = Vec::new();
    for text in texts {
        match parse(text) {
            // Dispatcher names have no spaces or `$`: `{{$processEnv USER}}`
            // and `{{login.response.body.$.token}}` don't parse.
            Err(TemplateError::InvalidName { name, .. }) => {
                messages.push(variable_problem(&name).unwrap_or_else(|| {
                    format!(
                        "{{{{{name}}}}} is not a Dispatcher variable name; edit it before sending"
                    )
                }));
            }
            Err(e) => messages.push(format!("{e}; edit it before sending")),
            Ok(segments) => {
                for segment in segments {
                    let name = match segment {
                        Segment::Dynamic { name, .. } => format!("${name}"),
                        Segment::Variable { name, .. } => name,
                        Segment::Literal { .. } => continue,
                    };
                    messages.extend(variable_problem(&name));
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for message in messages {
        if seen.insert(message.clone()) {
            out.diag(n, HttpDiagnosticKind::Variable, message);
        }
    }
}

/// What's wrong with `{{name}}` (the text between the braces), if Dispatcher
/// can't resolve it: a dynamic value it doesn't have, or a reference to
/// another request's response.
fn variable_problem(name: &str) -> Option<String> {
    if let Some(dynamic) = name.strip_prefix('$') {
        if dynamic.starts_with("env.") {
            return None;
        }
        let mut words = dynamic.split_whitespace();
        let hint = match (words.next(), words.next()) {
            (Some("processEnv"), Some(var)) => format!("; use {{{{$env.{var}}}}}"),
            _ => String::new(),
        };
        return Some(format!(
            "{{{{{name}}}}} is not a Dispatcher dynamic value{hint}"
        ));
    }
    (name.contains(".response.") || name.contains(".request.")).then(|| {
        format!(
            "{{{{{name}}}}} refers to another request's response; Dispatcher has no request \
             variables, so define it yourself"
        )
    })
}

// ---- writing ----------------------------------------------------------------

/// Writes `requests` as one `.http` file, each under a `### Name` line.
/// Returns the text and warnings for what the format can't express.
pub fn to_http(requests: &[&Request]) -> (String, Vec<String>) {
    let mut text = String::new();
    let mut warnings = Vec::new();
    for (index, request) in requests.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        render(request, &mut text, &mut warnings);
    }
    (text, warnings)
}

fn line(text: &mut String, line: &str) {
    text.push_str(line);
    text.push('\n');
}

fn render(request: &Request, text: &mut String, warnings: &mut Vec<String>) {
    let name = request.name.replace(['\r', '\n'], " ");
    let mut warn = |message: String| warnings.push(format!("{name}: {message}"));
    line(text, &format!("### {name}"));
    if request.settings.follow_redirects == Some(false) {
        line(text, "# @no-redirect");
    }
    if let Some(ms) = request.settings.timeout_ms {
        if ms % 1000 == 0 {
            line(text, &format!("# @timeout {}", ms / 1000));
        } else {
            line(text, &format!("# @timeout {ms} ms"));
        }
    }

    let mut url = request.url.clone();
    let mut query = Vec::new();
    for kv in &request.query {
        if kv.enabled {
            query.push(format!(
                "{}={}",
                encode_template(&kv.name),
                encode_template(&kv.value)
            ));
        } else {
            warn(format!("disabled query parameter {:?} left out", kv.name));
        }
    }
    if !query.is_empty() {
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(&query.join("&"));
    }
    line(text, &format!("{} {url}", request.method));

    for kv in &request.headers {
        let header = format!("{}: {}", kv.name, kv.value.replace(['\r', '\n'], " "));
        if kv.enabled {
            line(text, &header);
        } else {
            line(text, &format!("# {header}"));
        }
    }
    let has_content_type = request
        .headers
        .iter()
        .any(|h| h.enabled && h.name.eq_ignore_ascii_case("content-type"));
    let content = match &request.body {
        Body::None => None,
        Body::Json { content } => Some((JSON_TYPE, content.clone())),
        Body::Text {
            content,
            content_type,
        } => Some((
            content_type.as_deref().unwrap_or(DEFAULT_TEXT_TYPE),
            content.clone(),
        )),
        Body::Form { fields } => {
            let mut pairs = Vec::new();
            for kv in fields {
                if kv.enabled {
                    pairs.push(format!(
                        "{}={}",
                        encode_template(&kv.name),
                        encode_template(&kv.value)
                    ));
                } else {
                    warn(format!("disabled form field {:?} left out", kv.name));
                }
            }
            Some((FORM_TYPE, pairs.join("&")))
        }
    };
    if let Some((content_type, content)) = content {
        if !has_content_type {
            line(text, &format!("Content-Type: {content_type}"));
        }
        text.push('\n');
        for (index, body_line) in content.lines().enumerate() {
            if body_line.starts_with("###")
                || body_line.starts_with('>')
                || body_line.starts_with("<>")
                || is_file_ref(body_line)
            {
                warn(format!(
                    "body line {} starts like .http syntax ({:?}); editors will read it as such",
                    index + 1,
                    body_line.chars().take(3).collect::<String>()
                ));
            }
        }
        line(text, content.trim_end_matches(['\r', '\n']));
    }

    if request.mode != SendMode::Direct {
        warn(format!(
            "the send mode ({}) has no .http equivalent; exported as a direct request",
            serde_json::to_value(request.mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default()
        ));
    }
    if request.cookies == CookieSource::Browser {
        warn("browser cookies have no .http equivalent; left out".to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_lines() {
        let cases = [
            ("GET https://x.io/a", "GET", "https://x.io/a"),
            ("https://x.io/a", "GET", "https://x.io/a"),
            ("https://x.io/a HTTP/1.1", "GET", "https://x.io/a"),
            ("post {{host}}/a HTTP/2", "POST", "{{host}}/a"),
            ("PURGE /cache", "PURGE", "/cache"),
            ("Purge /cache", "GET", "Purge /cache"),
        ];
        for (line, method, url) in cases {
            let (m, u) = split_request_line(line);
            assert_eq!((m.as_str(), u.as_str()), (method, url), "{line}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("600"), Some(600_000));
        assert_eq!(parse_duration("500 ms"), Some(500));
        assert_eq!(parse_duration("2m"), Some(120_000));
        assert_eq!(parse_duration("5 s"), Some(5000));
        assert_eq!(parse_duration("soon"), None);
        assert_eq!(parse_duration("1 h"), None);
    }

    #[test]
    fn file_refs_and_xml() {
        assert!(is_file_ref("< ./body.json"));
        assert!(is_file_ref("<@ ./body.json"));
        assert!(is_file_ref("<@latin1 ./body.json"));
        assert!(!is_file_ref("<root/>"));
        assert!(!is_file_ref("<?xml version=\"1.0\"?>"));
    }
}
