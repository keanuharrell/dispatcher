//! The Expect tab's rows: a request's `[expect]` and `[capture]` as
//! `(check, expected)` text pairs, and back. Pure, so it is tested on its
//! own.
//!
//! | check                | expected                                   |
//! |----------------------|--------------------------------------------|
//! | `status`             | `201`, `200, 201`, `2xx`                   |
//! | `max_ms`             | `500`                                      |
//! | `body_contains`      | `ok`                                       |
//! | `header.<Name>`      | `application/json`, `~json`                |
//! | `$.json.path`        | a JSON value (`1`, `true`, `"1"`, `{"exists": true}`), or text for a string |
//! | `capture.<name>`     | `$.token`, `header.Location`, `cookie.sid` |

use dispatcher_core::expect::{
    Capture, Expect, JsonMatcher, StatusExpect, StatusPattern, TextMatch,
};
use indexmap::IndexMap;
use serde_json::Value;

/// What the check column accepts, for hints.
pub const CHECK_HELP: &str =
    "Check: status, max_ms, body_contains, header.<Name>, $.json.path or capture.<name>";

/// The rows for `expect` and `capture`, in file order: status, max_ms,
/// body_contains, headers, JSON checks, captures.
pub fn rows(expect: &Expect, capture: &IndexMap<String, Capture>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(status) = &expect.status {
        let all: Vec<&str> = status
            .patterns()
            .iter()
            .map(StatusPattern::as_str)
            .collect();
        out.push(("status".to_owned(), all.join(", ")));
    }
    if let Some(ms) = expect.max_ms {
        out.push(("max_ms".to_owned(), ms.to_string()));
    }
    if let Some(text) = &expect.body_contains {
        out.push(("body_contains".to_owned(), text.clone()));
    }
    for (name, value) in &expect.headers {
        out.push((format!("header.{name}"), value.as_str().to_owned()));
    }
    for (path, matcher) in &expect.json {
        let text = match matcher {
            // Plain text unless it would read back as another JSON value.
            JsonMatcher::Equals(Value::String(s)) if serde_json::from_str::<Value>(s).is_err() => {
                s.clone()
            }
            JsonMatcher::Equals(value) => value.to_string(),
            JsonMatcher::Checks(checks) => serde_json::to_string(checks).unwrap_or_default(),
        };
        out.push((path.clone(), text));
    }
    for (name, spec) in capture {
        out.push((format!("capture.{name}"), spec.from.clone()));
    }
    out
}

/// Reads rows back. Rows with an empty check are skipped. A capture keeps
/// the `secret` setting `base` has for the same name and source.
pub fn parse(
    rows: &[(String, String)],
    base: &IndexMap<String, Capture>,
) -> Result<(Expect, IndexMap<String, Capture>), String> {
    let mut expect = Expect::default();
    let mut capture = IndexMap::new();
    for (check, expected) in rows {
        let check = check.trim();
        if check.is_empty() {
            continue;
        }
        let at = |e: String| format!("{check}: {e}");
        if check == "status" {
            let patterns = expected
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|p| !p.is_empty())
                .map(StatusPattern::new)
                .collect::<Result<Vec<_>, _>>()
                .map_err(at)?;
            expect.status =
                Some(StatusExpect::new(patterns).ok_or_else(|| at("give a status".into()))?);
        } else if check == "max_ms" {
            let ms = expected
                .trim()
                .parse()
                .map_err(|_| at("a number of milliseconds".into()))?;
            expect.max_ms = Some(ms);
        } else if check == "body_contains" {
            expect.body_contains = Some(expected.clone());
        } else if let Some(name) = check.strip_prefix("header.").filter(|n| !n.is_empty()) {
            let value = TextMatch::new(expected.clone()).map_err(at)?;
            expect.headers.insert(name.to_owned(), value);
        } else if check.starts_with('$') {
            serde_json_path_check(check).map_err(at)?;
            let value = serde_json::from_str::<Value>(expected.trim())
                .unwrap_or_else(|_| Value::String(expected.clone()));
            let matcher = JsonMatcher::from_value(value).map_err(at)?;
            expect.json.insert(check.to_owned(), matcher);
        } else if let Some(name) = check.strip_prefix("capture.").filter(|n| !n.is_empty()) {
            let mut spec = Capture::new(expected.trim()).map_err(at)?;
            if let Some(old) = base.get(name).filter(|old| old.from == spec.from) {
                spec.secret = old.secret;
            }
            capture.insert(name.to_owned(), spec);
        } else {
            return Err(format!("unknown check {check:?}. {CHECK_HELP}"));
        }
    }
    Ok((expect, capture))
}

/// Validates a JSONPath the way request files do (through a one-entry
/// `[expect.json]` table).
fn serde_json_path_check(path: &str) -> Result<(), String> {
    let mut json = serde_json::Map::new();
    json.insert(path.to_owned(), Value::Bool(true));
    serde_json::from_value::<Expect>(serde_json::json!({ "json": json }))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> dispatcher_core::Request {
        toml::from_str(&format!(
            "name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\n{text}"
        ))
        .unwrap()
    }

    #[test]
    fn rows_round_trip() {
        let r = request(
            r#"
[expect]
status = [200, "2xx"]
max_ms = 500
body_contains = "ok"
headers = { "content-type" = "~json" }
json = { "$.a" = "ada", "$.b" = "42", "$.c" = 42, "$.d" = { exists = true }, "$.e" = { x = 1 }, "$.f" = "" }

[capture]
token = "$.token"
id = { from = "$.id", secret = false }
"#,
        );
        let rows = rows(&r.expect, &r.capture);
        let shown: Vec<(&str, &str)> = rows.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        assert_eq!(
            shown,
            [
                ("status", "200, 2xx"),
                ("max_ms", "500"),
                ("body_contains", "ok"),
                ("header.content-type", "~json"),
                ("$.a", "ada"),
                ("$.b", "\"42\""),
                ("$.c", "42"),
                ("$.d", "{\"exists\":true}"),
                ("$.e", "{\"x\":1}"),
                ("$.f", ""),
                ("capture.token", "$.token"),
                ("capture.id", "$.id"),
            ]
        );
        assert_eq!(parse(&rows, &r.capture).unwrap(), (r.expect, r.capture));
    }

    #[test]
    fn bad_rows_say_why() {
        let row = |a: &str, b: &str| vec![(a.to_owned(), b.to_owned())];
        let none = IndexMap::new();
        assert!(
            parse(&row("status", "600"), &none)
                .unwrap_err()
                .starts_with("status: invalid status")
        );
        assert!(parse(&row("max_ms", "soon"), &none).is_err());
        assert!(
            parse(&row("$.a[", "1"), &none)
                .unwrap_err()
                .contains("JSONPath")
        );
        assert!(
            parse(&row("header.x", "~("), &none)
                .unwrap_err()
                .contains("regex")
        );
        assert!(parse(&row("capture.t", "nope"), &none).is_err());
        assert!(
            parse(&row("colour", "red"), &none)
                .unwrap_err()
                .contains("unknown check")
        );
        assert_eq!(
            parse(&row("", "ignored"), &none).unwrap(),
            Default::default()
        );
    }
}
