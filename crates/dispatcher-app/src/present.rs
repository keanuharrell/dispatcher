//! Pure presentation helpers: badge colors, sizes, readable errors, JSON
//! formatting. No GPUI types, so they are testable on their own; the `ui`
//! module maps the tones to theme colors.

use std::borrow::Cow;

use dispatcher_core::Method;
use dispatcher_core::action::{ActionError, ErrorCode};
use dispatcher_core::convert::CredentialReport;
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
