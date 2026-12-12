//! Pure presentation helpers: badge colors, sizes, readable errors, JSON
//! formatting. No GPUI types, so they are testable on their own; the `ui`
//! module maps the tones to theme colors.

use std::{borrow::Cow, collections::HashSet, ops::Range};

use dispatcher_core::Method;
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::actions::WorkspaceSummary;
use dispatcher_core::convert::CredentialReport;
use dispatcher_core::interpolate::{self, Segment};
use dispatcher_core::transport::{Header, Timing};
use serde_json::Value;

/// The palette slot a method badge uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadgeTone {
    Green,
    Yellow,
    Blue,
    Magenta,
    Red,
    Cyan,
    Muted,
}

/// The methods offered in the method select. Requests may use others.
pub const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// The method select's last entry, which asks for a method by name.
pub const CUSTOM_METHOD: &str = "Custom…";

/// The method select's entries: the standard methods, then `current` when
/// it is a custom one (so a loaded `PROPFIND` shows), then "Custom…".
pub fn method_options(current: &str) -> Vec<String> {
    let mut options: Vec<String> = METHODS.iter().map(|m| (*m).to_owned()).collect();
    if !current.is_empty() && !METHODS.contains(&current) {
        options.push(current.to_owned());
    }
    options.push(CUSTOM_METHOD.to_owned());
    options
}

/// Validates a method typed into the "Custom…" field: surrounding spaces
/// are ignored, the rest must be an HTTP token. Returns it uppercased, or
/// the hint to show.
pub fn parse_custom_method(text: &str) -> Result<Method, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Type a method name, such as PROPFIND".to_owned());
    }
    Method::new(text).map_err(|_| {
        format!(
            "{text:?} is not a valid method: use letters, digits and !#$%&'*+-.^_`|~, no spaces"
        )
    })
}

/// The longest label a sidebar badge fits (as wide as `PATCH`).
const BADGE_CHARS: usize = 5;

/// The short label drawn in sidebar badges, which have room for 3-5 chars.
/// Longer custom methods are cut with an ellipsis (`PROPFIND` → `PROP…`).
pub fn badge_label(method: &str) -> Cow<'_, str> {
    match method {
        "DELETE" => "DEL".into(),
        "OPTIONS" => "OPT".into(),
        other if other.chars().count() > BADGE_CHARS => {
            let cut: String = other.chars().take(BADGE_CHARS - 1).collect();
            format!("{cut}…").into()
        }
        other => other.into(),
    }
}

/// Follows the convention most HTTP clients share, so users read it at a glance.
pub fn badge_tone(method: &str) -> BadgeTone {
    match method {
        "GET" => BadgeTone::Green,
        "POST" => BadgeTone::Yellow,
        "PUT" => BadgeTone::Blue,
        "PATCH" => BadgeTone::Magenta,
        "DELETE" => BadgeTone::Red,
        "HEAD" => BadgeTone::Cyan,
        _ => BadgeTone::Muted,
    }
}

/// How a `{{variable}}` in a template is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarStatus {
    /// Defined by the workspace, the local file or the active environment
    /// (a declared secret counts, even without a stored value).
    Defined,
    /// Defined nowhere the app can see: the send will fail unless the
    /// invocation passes it.
    Missing,
    /// `{{$env.NAME}}`: read from the process environment at send time.
    Dynamic,
    /// Another `{{$name}}`: reserved and not supported yet.
    Unsupported,
}

/// One `{{variable}}` of a template.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TemplateVar {
    /// Byte range in the template, braces included.
    pub range: Range<usize>,
    /// The name as written between the braces (`$` included for built-ins).
    pub name: String,
    pub status: VarStatus,
}

/// What the URL input highlights.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateView {
    /// The template parses; its variables in order.
    Vars(Vec<TemplateVar>),
    /// It doesn't (an unterminated `{{`, a bad name): shown as plain text
    /// with this message.
    Invalid(String),
}

/// The variable names a request can use with environment `env`: the
/// workspace and local `[vars]`, and the environment's `[vars]` and
/// declared secrets.
pub fn defined_names(workspace: &WorkspaceSummary, env: Option<&str>) -> HashSet<String> {
    let mut names: HashSet<String> = workspace.vars.iter().cloned().collect();
    if let Some(env) = env.and_then(|key| workspace.environments.iter().find(|e| e.key == key)) {
        names.extend(env.vars.iter().cloned());
        names.extend(env.secrets.iter().cloned());
    }
    names
}

/// Finds the `{{variables}}` in `template` and whether each resolves.
/// `defined` is `None` when the app can't know (no workspace): nothing is
/// then marked missing.
pub fn template_vars(template: &str, defined: Option<&HashSet<String>>) -> TemplateView {
    let segments = match interpolate::parse(template) {
        Ok(segments) => segments,
        Err(e) => return TemplateView::Invalid(e.to_string()),
    };
    let vars = segments
        .into_iter()
        .filter_map(|segment| match segment {
            Segment::Literal { .. } => None,
            Segment::Variable { name, range } => {
                let status = match defined {
                    Some(names) if !names.contains(&name) => VarStatus::Missing,
                    _ => VarStatus::Defined,
                };
                Some(TemplateVar {
                    range,
                    name,
                    status,
                })
            }
            Segment::Dynamic { name, range } => {
                let status = if name.starts_with("env.") {
                    VarStatus::Dynamic
                } else {
                    VarStatus::Unsupported
                };
                Some(TemplateVar {
                    range,
                    name: format!("${name}"),
                    status,
                })
            }
        })
        .collect();
    TemplateView::Vars(vars)
}

/// The warning line under the URL, if any: missing and unsupported
/// variables by name, or why the template doesn't parse.
pub fn template_hint(view: &TemplateView, env: Option<&str>) -> Option<String> {
    let vars = match view {
        TemplateView::Invalid(message) => return Some(format!("Invalid template: {message}")),
        TemplateView::Vars(vars) => vars,
    };
    let mut missing: Vec<&str> = Vec::new();
    let mut unsupported: Vec<&str> = Vec::new();
    for var in vars {
        let list = match var.status {
            VarStatus::Missing => &mut missing,
            VarStatus::Unsupported => &mut unsupported,
            VarStatus::Defined | VarStatus::Dynamic => continue,
        };
        if !list.contains(&var.name.as_str()) {
            list.push(&var.name);
        }
    }
    let braces = |names: &[&str]| {
        names
            .iter()
            .map(|n| format!("{{{{{n}}}}}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    if !missing.is_empty() {
        let verb = if missing.len() == 1 { "is" } else { "are" };
        let place = match env {
            Some(env) => format!("in the workspace or the {env} environment"),
            None => "in the workspace".to_owned(),
        };
        parts.push(format!("{} {verb} not defined {place}", braces(&missing)));
    }
    if !unsupported.is_empty() {
        parts.push(format!("{} not supported yet", braces(&unsupported)));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusClass {
    Success,
    Redirect,
    ClientError,
    ServerError,
}

impl StatusClass {
    pub fn of(status: u16) -> Self {
        match status {
            0..=299 => StatusClass::Success,
            300..=399 => StatusClass::Redirect,
            400..=499 => StatusClass::ClientError,
            _ => StatusClass::ServerError,
        }
    }
}

/// Formats a byte count the way the status line shows it: `512 B`, `1.2 KB`.
pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    // Precision loss is irrelevant for a human-readable size.
    #[allow(clippy::cast_precision_loss)]
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

/// Formats a duration in milliseconds: `87 ms`, `1.24 s`.
pub fn format_duration(ms: f64) -> String {
    if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

/// A traced send's connection phases, `DNS 3 ms · TCP 12 ms · TLS 25 ms ·
/// TTFB 40 ms`; `None` when they weren't measured (`settings.trace`).
pub fn format_phases(timing: &Timing) -> Option<String> {
    if !timing.has_phases() {
        return None;
    }
    let phases = [
        ("Redirect", timing.redirect_ms),
        ("DNS", timing.dns_ms),
        ("TCP", timing.connect_ms),
        ("TLS", timing.tls_ms),
        ("TTFB", timing.ttfb_ms),
    ];
    Some(
        phases
            .iter()
            .filter_map(|(name, ms)| ms.map(|ms| format!("{name} {}", format_duration(ms))))
            .collect::<Vec<_>>()
            .join(" · "),
    )
}

/// An action error, split into a headline and detail lines for display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorView {
    pub title: String,
    pub lines: Vec<String>,
}

/// Turns an action error into something a person can read: missing
/// variables are listed by name, transport errors name their kind, and
/// validation errors list their paths.
pub fn describe_error(error: &ActionError) -> ErrorView {
    let details = error.details.as_ref();
    let strings = |key: &str| -> Vec<String> {
        details
            .and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    match error.code {
        ErrorCode::InvalidInput if !strings("missing").is_empty() => {
            let missing = strings("missing");
            let title = if missing.len() == 1 {
                "Missing variable".to_owned()
            } else {
                format!("{} missing variables", missing.len())
            };
            let mut lines: Vec<String> = missing.iter().map(|m| format!("{{{{{m}}}}}")).collect();
            lines.push("Define them in the environment, or pick another one.".to_owned());
            ErrorView { title, lines }
        }
        ErrorCode::InvalidInput if details.and_then(|d| d.get("environment")).is_some() => {
            let available = strings("available");
            ErrorView {
                title: "Unknown environment".to_owned(),
                lines: vec![
                    error.message.clone(),
                    if available.is_empty() {
                        "This workspace has no environments.".to_owned()
                    } else {
                        format!("Available: {}", available.join(", "))
                    },
                ],
            }
        }
        ErrorCode::Transport => {
            let kind = details
                .and_then(|d| d.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("other");
            ErrorView {
                title: format!("Request failed ({})", transport_kind_label(kind)),
                lines: vec![error.message.clone()],
            }
        }
        ErrorCode::Cancelled => ErrorView {
            title: "Cancelled".to_owned(),
            lines: Vec::new(),
        },
        _ => {
            let mut lines = vec![error.message.clone()];
            if let Some(Value::Array(items)) = details {
                lines.extend(items.iter().filter_map(|item| {
                    let path = item.get("path")?.as_str()?;
                    let message = item.get("message")?.as_str()?;
                    Some(format!("{path}: {message}"))
                }));
            }
            ErrorView {
                title: format!("Error: {}", error.code.as_str()),
                lines,
            }
        }
    }
}

fn transport_kind_label(kind: &str) -> &str {
    match kind {
        "dns" => "DNS lookup",
        "connect" => "connection",
        "tls" => "TLS",
        "timeout" => "timeout",
        "too_many_redirects" => "too many redirects",
        "invalid_request" => "invalid request",
        other => other,
    }
}

/// A one-line summary of an error, for notifications.
pub fn error_summary(error: &ActionError) -> String {
    let view = describe_error(error);
    match view.lines.first() {
        Some(line) if !line.is_empty() => format!("{}: {line}", view.title),
        _ => view.title,
    }
}

/// The notification after importing a cURL command: the new id, the
/// variables credentials became, and the first warning (ignored options).
pub fn import_summary(id: &str, warnings: &[String], credentials: &[CredentialReport]) -> String {
    let mut message = format!("Imported {id}");
    let variables: Vec<String> = credentials
        .iter()
        .filter_map(|c| c.variable.as_ref().map(|v| format!("{{{{{v}}}}}")))
        .collect();
    if !variables.is_empty() {
        message.push_str(&format!("; credentials became {}", variables.join(", ")));
    }
    // The last warning is the credentials hint when there are variables.
    let ignored = warnings.len() - usize::from(!variables.is_empty() && !warnings.is_empty());
    if ignored > 0 {
        let s = if ignored == 1 { "" } else { "s" };
        message.push_str(&format!("; {ignored} warning{s}: {}", warnings[0]));
    }
    message
}

/// The notification after `browser.capture.import` (the palette's "Browser:
/// Save Captured Requests"): how many requests were saved, in which
/// environment, and the first thing to do next.
pub fn capture_import_summary(output: &Value) -> String {
    let saved = output["saved"].as_array().map_or(0, Vec::len);
    let skipped = output["skipped"].as_array().map_or(0, Vec::len);
    let mut message = match saved {
        0 if skipped > 0 => format!("Nothing new: {skipped} captured endpoints are already saved"),
        0 => "Nothing saved".to_owned(),
        1 => "Saved 1 captured request".to_owned(),
        n => format!("Saved {n} captured requests"),
    };
    if saved > 0 {
        if let Some(env) = output["environment"]["name"].as_str() {
            message.push_str(&format!(" (environment {env})"));
        }
        if skipped > 0 {
            message.push_str(&format!("; {skipped} already saved"));
        }
    }
    if let Some(hint) = output["hints"].get(0).and_then(Value::as_str) {
        message.push_str(&format!(". {hint}"));
    }
    message
}

/// Whether the response's `Content-Type` says JSON (`application/json`,
/// `application/problem+json`, ...).
pub fn is_json_content_type(headers: &[Header]) -> bool {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-type"))
        .is_some_and(|h| {
            let mime = h
                .value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            mime == "application/json" || mime.ends_with("+json") || mime == "text/json"
        })
}

/// The response search bar's count: `3 of 12`, `No matches`, or nothing
/// before a query is typed.
pub fn match_label(query: &str, current: Option<usize>, total: usize) -> String {
    match current {
        _ if query.is_empty() => String::new(),
        Some(ix) if total > 0 => format!("{} of {total}", ix + 1),
        _ => "No matches".to_owned(),
    }
}

/// Pretty-prints `text` if it is JSON. Slow for big bodies: run it on the
/// background executor.
pub fn pretty_json(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    serde_json::to_string_pretty(&value).ok()
}

#[cfg(test)]
mod import_tests {
    use super::*;

    fn variable(name: &str) -> CredentialReport {
        CredentialReport {
            location: "header".into(),
            name: "Authorization".into(),
            variable: Some(name.into()),
            action: "variable".into(),
            count: 1,
            existing: false,
        }
    }

    #[test]
    fn import_summaries() {
        assert_eq!(import_summary("users/x", &[], &[]), "Imported users/x");
        assert_eq!(
            import_summary("x", &["hint".into()], &[variable("token")]),
            "Imported x; credentials became {{token}}"
        );
        assert_eq!(
            import_summary(
                "x",
                &["-k ignored".into(), "hint".into()],
                &[variable("token")]
            ),
            "Imported x; credentials became {{token}}; 1 warning: -k ignored"
        );
        assert_eq!(
            import_summary("x", &["a".into(), "b".into()], &[]),
            "Imported x; 2 warnings: a"
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn phases_only_for_traced_sends() {
        let mut timing = Timing {
            total_ms: 80.0,
            ..Timing::default()
        };
        assert_eq!(format_phases(&timing), None);
        timing.dns_ms = Some(3.2);
        timing.connect_ms = Some(12.0);
        timing.ttfb_ms = Some(40.0);
        assert_eq!(
            format_phases(&timing).as_deref(),
            Some("DNS 3 ms · TCP 12 ms · TTFB 40 ms")
        );
    }

    #[test]
    fn capture_import_notifications() {
        let out = json!({
            "saved": [{"id": "a"}, {"id": "b"}],
            "skipped": [{"key": "k"}],
            "environment": {"name": "app-test"},
            "hints": ["cookie sync is off for app.test"]
        });
        assert_eq!(
            capture_import_summary(&out),
            "Saved 2 captured requests (environment app-test); 1 already saved. \
             cookie sync is off for app.test"
        );
        assert_eq!(
            capture_import_summary(&json!({"saved": [], "skipped": [{}]})),
            "Nothing new: 1 captured endpoints are already saved"
        );
    }

    #[test]
    fn badges() {
        assert_eq!(badge_label("DELETE"), "DEL");
        assert_eq!(badge_label("PURGE"), "PURGE");
        assert_eq!(badge_label("PROPFIND"), "PROP…");
        assert_eq!(badge_tone("PROPFIND"), BadgeTone::Muted);
        assert_eq!(badge_tone("GET"), BadgeTone::Green);
        assert_eq!(badge_tone("PURGE"), BadgeTone::Muted);
        let tones: Vec<_> = METHODS.iter().map(|m| badge_tone(m)).collect();
        for (i, a) in tones.iter().enumerate() {
            assert!(!tones[i + 1..].contains(a), "{a:?} used twice");
        }
    }

    #[test]
    fn match_labels() {
        assert_eq!(match_label("", None, 0), "");
        assert_eq!(match_label("id", None, 0), "No matches");
        assert_eq!(match_label("id", Some(0), 12), "1 of 12");
        assert_eq!(match_label("id", Some(11), 12), "12 of 12");
    }

    #[test]
    fn method_options_show_a_custom_method() {
        let standard = method_options("GET");
        assert_eq!(standard.len(), METHODS.len() + 1);
        assert_eq!(standard.last().map(String::as_str), Some(CUSTOM_METHOD));
        let custom = method_options("PROPFIND");
        assert_eq!(custom[METHODS.len()], "PROPFIND");
        assert_eq!(custom.last().map(String::as_str), Some(CUSTOM_METHOD));
    }

    #[test]
    fn custom_methods_are_validated() {
        assert_eq!(
            parse_custom_method(" propfind ").map(|m| m.as_str().to_owned()),
            Ok("PROPFIND".to_owned())
        );
        assert!(parse_custom_method("").is_err());
        assert!(parse_custom_method("   ").is_err());
        let err = parse_custom_method("MY METHOD").unwrap_err();
        assert!(err.contains("not a valid method"), "{err}");
        assert!(parse_custom_method("GET/1").is_err());
    }

    #[test]
    fn formats_sizes_and_durations() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0 MB");
        assert_eq!(format_duration(87.4), "87 ms");
        assert_eq!(format_duration(1240.0), "1.24 s");
        assert_eq!(StatusClass::of(204), StatusClass::Success);
        assert_eq!(StatusClass::of(404), StatusClass::ClientError);
    }

    #[test]
    fn missing_variables_are_listed() {
        let error = ActionError::invalid_input("missing variables")
            .with_details(json!({ "missing": ["base_url", "token"] }));
        let view = describe_error(&error);
        assert_eq!(view.title, "2 missing variables");
        assert_eq!(view.lines[..2], ["{{base_url}}", "{{token}}"]);
    }

    #[test]
    fn transport_errors_name_their_kind() {
        let error =
            ActionError::transport("connection refused").with_details(json!({ "kind": "connect" }));
        let view = describe_error(&error);
        assert_eq!(view.title, "Request failed (connection)");
        assert_eq!(view.lines, ["connection refused"]);
        assert_eq!(
            error_summary(&error),
            "Request failed (connection): connection refused"
        );
    }

    #[test]
    fn detects_json_and_pretty_prints() {
        let header = |v: &str| Header {
            name: "Content-Type".into(),
            value: v.into(),
        };
        assert!(is_json_content_type(&[header(
            "application/json; charset=utf-8"
        )]));
        assert!(is_json_content_type(&[header("application/problem+json")]));
        assert!(!is_json_content_type(&[header("text/html")]));
        assert!(!is_json_content_type(&[]));
        assert_eq!(
            pretty_json(r#"{"a":1}"#).as_deref(),
            Some("{\n  \"a\": 1\n}")
        );
        assert_eq!(pretty_json("nope"), None);
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    fn names(list: &[&str]) -> HashSet<String> {
        list.iter().map(|n| (*n).to_owned()).collect()
    }

    fn statuses(view: &TemplateView) -> Vec<(&str, VarStatus)> {
        match view {
            TemplateView::Vars(vars) => vars.iter().map(|v| (v.name.as_str(), v.status)).collect(),
            TemplateView::Invalid(_) => Vec::new(),
        }
    }

    #[test]
    fn variables_resolve_against_the_defined_names() {
        let defined = names(&["base_url", "token"]);
        let url = "{{base_url}}/users/{{ user_id }}?t={{token}}";
        let view = template_vars(url, Some(&defined));
        assert_eq!(
            statuses(&view),
            [
                ("base_url", VarStatus::Defined),
                ("user_id", VarStatus::Missing),
                ("token", VarStatus::Defined),
            ]
        );
        let TemplateView::Vars(vars) = &view else {
            unreachable!()
        };
        assert_eq!(&url[vars[1].range.clone()], "{{ user_id }}");
        assert_eq!(
            template_hint(&view, Some("dev")).as_deref(),
            Some("{{user_id}} is not defined in the workspace or the dev environment")
        );
    }

    #[test]
    fn escapes_and_builtins() {
        let view = template_vars(r"\{{literal}}/{{$env.HOME}}/{{$uuid}}", Some(&names(&[])));
        assert_eq!(
            statuses(&view),
            [
                ("$env.HOME", VarStatus::Dynamic),
                ("$uuid", VarStatus::Unsupported)
            ]
        );
        assert_eq!(
            template_hint(&view, None).as_deref(),
            Some("{{$uuid}} not supported yet")
        );
    }

    #[test]
    fn unknown_names_are_not_flagged_without_a_workspace() {
        let view = template_vars("{{anything}}", None);
        assert_eq!(statuses(&view), [("anything", VarStatus::Defined)]);
        assert_eq!(template_hint(&view, None), None);
    }

    #[test]
    fn invalid_templates_are_plain_text_with_a_hint() {
        for url in ["{{base_url", "{{not valid}}/x", "{{}}"] {
            let view = template_vars(url, Some(&names(&["base_url"])));
            assert!(matches!(view, TemplateView::Invalid(_)), "{url}");
            let hint = template_hint(&view, None).unwrap_or_default();
            assert!(hint.starts_with("Invalid template: "), "{hint}");
        }
    }

    #[test]
    fn repeated_missing_names_are_listed_once() {
        let view = template_vars("{{a}}{{b}}{{a}}", Some(&names(&[])));
        assert_eq!(
            template_hint(&view, None).as_deref(),
            Some("{{a}}, {{b}} are not defined in the workspace")
        );
    }

    #[test]
    fn defined_names_merge_workspace_and_environment() {
        use dispatcher_core::actions::EnvironmentSummary;
        let env = |key: &str, vars: &[&str], secrets: &[&str]| EnvironmentSummary {
            key: key.into(),
            name: key.into(),
            vars: vars.iter().map(|v| (*v).to_owned()).collect(),
            secrets: secrets.iter().map(|v| (*v).to_owned()).collect(),
        };
        let workspace = WorkspaceSummary {
            id: "id".into(),
            name: "API".into(),
            root: "/tmp/api".into(),
            default_environment: Some("dev".into()),
            environments: vec![
                env("dev", &["base_url"], &["token"]),
                env("prod", &["host"], &[]),
            ],
            vars: vec!["user_agent".into()],
            diagnostics: Vec::new(),
        };
        assert_eq!(
            defined_names(&workspace, Some("dev")),
            names(&["user_agent", "base_url", "token"])
        );
        assert_eq!(defined_names(&workspace, None), names(&["user_agent"]));
        assert_eq!(
            defined_names(&workspace, Some("gone")),
            names(&["user_agent"])
        );
    }
}
