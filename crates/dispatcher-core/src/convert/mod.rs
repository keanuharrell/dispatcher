//! Converting requests to and from other formats: cURL commands, HAR files
//! and `.http` files (ARCHITECTURE.md §4, "Import and export actions").
//!
//! Everything here is pure: text in, [`Request`]s out (or the reverse), plus
//! warnings for whatever could not be carried over. The actions in
//! [`crate::actions`] add workspaces, secrets and the caller on top.
//!
//! - [`curl::from_curl`] parses a cURL command line; [`to_curl`] renders one.
//! - [`har::from_har`] turns a HAR log's entries into requests.
//! - [`http_file::from_http`] reads an `.http` file (JetBrains HTTP Client,
//!   VS Code REST Client); [`to_http`] writes one.
//! - [`credentials::CredentialScrubber`] takes credentials (`Authorization`,
//!   `Cookie`, API-key headers and parameters) out of imported requests, so
//!   they don't land in workspace files and git.

pub mod credentials;
pub mod curl;
pub mod har;
pub mod http_file;
pub mod shell;
mod to_curl;

pub use credentials::{
    CredentialMode, CredentialReport, CredentialScrubber, Existing, ExtractedSecret,
    MaskedTemplater, MaskedVariable, has_credentials,
};
pub use curl::{CurlError, CurlImport, from_curl};
pub use har::{HarError, HarFilter, HarImport, ImportedEntry, from_har};
pub use http_file::{
    FileVariable, HttpDiagnostic, HttpDiagnosticKind, HttpImport, HttpRequest, from_http, to_http,
};
pub use to_curl::{prepared_to_curl, to_curl};

use percent_encoding::percent_decode_str;

use crate::model::{Body, KeyValue};

/// The `Content-Type` Dispatcher sends for a text body without one.
pub(crate) const DEFAULT_TEXT_TYPE: &str = "text/plain; charset=utf-8";
pub(crate) const FORM_TYPE: &str = "application/x-www-form-urlencoded";
pub(crate) const JSON_TYPE: &str = "application/json";

/// Splits the query string off `url` into decoded name/value pairs (the
/// fragment is dropped, as cURL and browsers don't send it). Pieces that
/// aren't valid percent-encoded UTF-8 leave the URL as it is.
pub(crate) fn split_url(url: &str) -> (String, Vec<KeyValue>) {
    let url = url.split_once('#').map_or(url, |(before, _)| before);
    let Some((base, query)) = url.split_once('?') else {
        return (url.to_owned(), Vec::new());
    };
    match parse_pairs(query) {
        Some(pairs) => (base.to_owned(), pairs),
        None => (url.to_owned(), Vec::new()),
    }
}

/// Decodes `a=1&b=x%20y` (with `+` as a space). Empty pieces are skipped; a
/// piece without `=` is a name with an empty value. `None` if a piece isn't
/// valid UTF-8 once decoded.
fn parse_pairs(query: &str) -> Option<Vec<KeyValue>> {
    query
        .split('&')
        .filter(|piece| !piece.is_empty())
        .map(|piece| {
            let (name, value) = piece.split_once('=').unwrap_or((piece, ""));
            Some(KeyValue::new(decode(name)?, decode(value)?))
        })
        .collect()
}

fn decode(s: &str) -> Option<String> {
    let s = s.replace('+', " ");
    percent_decode_str(&s)
        .decode_utf8()
        .ok()
        .map(|c| c.into_owned())
}

/// Form fields from a URL-encoded body, if it looks like one: every piece is
/// `name=value` with a non-empty name.
fn parse_form(data: &str) -> Option<Vec<KeyValue>> {
    if data.is_empty()
        || data
            .split('&')
            .any(|p| p.split_once('=').is_none_or(|(n, _)| n.is_empty()))
    {
        return None;
    }
    parse_pairs(data)
}

/// The essence of a media type: `Application/JSON; charset=x` → `application/json`.
fn essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn is_json_type(content_type: &str) -> bool {
    let essence = essence(content_type);
    essence == JSON_TYPE || essence.ends_with("+json")
}

/// Builds the body for `data` sent with `headers`, removing a `Content-Type`
/// header the body type already implies:
///
/// - a JSON `Content-Type` (or none and JSON-shaped data) gives a JSON body;
/// - a form `Content-Type` (or none and `a=1&b=2`-shaped data) gives a form
///   body when the data parses as one;
/// - anything else is a text body that carries its `Content-Type`; with none,
///   it is the form type cURL sends by default.
pub(crate) fn body_from(data: String, headers: &mut Vec<KeyValue>) -> Body {
    let position = headers
        .iter()
        .position(|h| h.enabled && h.name.eq_ignore_ascii_case("content-type"));
    let content_type = position.map(|i| headers[i].value.clone());
    let remove_if = |headers: &mut Vec<KeyValue>, implied: &str| {
        if let Some(i) = position
            && headers[i].value.trim().eq_ignore_ascii_case(implied)
        {
            headers.remove(i);
        }
    };
    match content_type.as_deref() {
        Some(ct) if is_json_type(ct) => {
            remove_if(headers, JSON_TYPE);
            Body::Json { content: data }
        }
        Some(ct) if essence(ct) == FORM_TYPE => match parse_form(&data) {
            Some(fields) => {
                remove_if(headers, FORM_TYPE);
                Body::Form { fields }
            }
            None => Body::Text {
                content: data,
                content_type: None,
            },
        },
        Some(ct) => {
            let ct = ct.to_owned();
            if let Some(i) = position {
                headers.remove(i);
            }
            Body::Text {
                content: data,
                content_type: (ct != DEFAULT_TEXT_TYPE).then_some(ct),
            }
        }
        None => {
            let trimmed = data.trim_start();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && serde_json::from_str::<serde_json::Value>(&data).is_ok()
            {
                Body::Json { content: data }
            } else if let Some(fields) = parse_form(&data) {
                Body::Form { fields }
            } else {
                Body::Text {
                    content: data,
                    content_type: Some(FORM_TYPE.to_owned()),
                }
            }
        }
    }
}

/// A display name for an imported request: `GET /users/42`, or the method
/// and host when the path is `/`. At most 80 characters.
pub(crate) fn default_name(method: &str, url: &str) -> String {
    let rest = match url.split_once("://") {
        Some((_, rest)) => rest,
        // `{{base_url}}/users`
        None => url.split_once("}}").map_or(url, |(_, rest)| rest),
    };
    let (host, path) = match rest.find('/') {
        Some(i) if url.contains("://") => (&rest[..i], &rest[i..]),
        Some(i) => ("", &rest[i..]),
        None => (rest, ""),
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let target = if path.is_empty() || path == "/" {
        if host.is_empty() { "/" } else { host }
    } else {
        path
    };
    let name = format!("{method} {target}");
    if name.chars().count() > 80 {
        let mut short: String = name.chars().take(79).collect();
        short.push('…');
        short
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_and_decodes_queries() {
        let (base, query) = split_url("https://x.io/a?q=hello+world&b=%C3%A9&flag&&c=1#frag");
        assert_eq!(base, "https://x.io/a");
        assert_eq!(
            query,
            [
                KeyValue::new("q", "hello world"),
                KeyValue::new("b", "é"),
                KeyValue::new("flag", ""),
                KeyValue::new("c", "1"),
            ]
        );
        assert_eq!(split_url("{{base}}/a?p={{page}}").1[0].value, "{{page}}");
        assert_eq!(split_url("https://x.io/a").0, "https://x.io/a");
        // Not UTF-8: left alone.
        assert_eq!(split_url("https://x.io/?a=%FF").0, "https://x.io/?a=%FF");
    }

    #[test]
    fn detects_body_types() {
        let mut headers = vec![KeyValue::new("Content-Type", "application/json")];
        assert_eq!(
            body_from("{\"a\":1}".into(), &mut headers),
            Body::Json {
                content: "{\"a\":1}".into()
            }
        );
        assert!(headers.is_empty(), "implied header removed");

        let mut headers = vec![KeyValue::new("content-type", "application/vnd.api+json")];
        assert!(matches!(
            body_from("{}".into(), &mut headers),
            Body::Json { .. }
        ));
        assert_eq!(headers.len(), 1, "a specific JSON type is kept");

        let mut headers = vec![];
        assert!(matches!(
            body_from(" [1, 2]".into(), &mut headers),
            Body::Json { .. }
        ));
        assert_eq!(
            body_from("a=1&b=x%20y".into(), &mut headers),
            Body::Form {
                fields: vec![KeyValue::new("a", "1"), KeyValue::new("b", "x y")]
            }
        );
        assert_eq!(
            body_from("{not json".into(), &mut headers),
            Body::Text {
                content: "{not json".into(),
                content_type: Some(FORM_TYPE.into())
            }
        );

        let mut headers = vec![KeyValue::new(
            "Content-Type",
            "application/x-www-form-urlencoded; charset=UTF-8",
        )];
        assert!(matches!(
            body_from("a=1".into(), &mut headers),
            Body::Form { .. }
        ));
        assert_eq!(headers.len(), 1, "a form type with parameters is kept");

        let mut headers = vec![KeyValue::new("Content-Type", "text/csv")];
        assert_eq!(
            body_from("a,b".into(), &mut headers),
            Body::Text {
                content: "a,b".into(),
                content_type: Some("text/csv".into())
            }
        );
        assert!(headers.is_empty());
    }

    #[test]
    fn names() {
        assert_eq!(
            default_name("GET", "https://x.io/users/42?a=1"),
            "GET /users/42"
        );
        assert_eq!(default_name("POST", "https://x.io"), "POST x.io");
        assert_eq!(default_name("GET", "https://x.io/"), "GET x.io");
        assert_eq!(default_name("GET", "{{base_url}}/users"), "GET /users");
        assert_eq!(default_name("GET", "{{base_url}}"), "GET /");
        assert_eq!(
            default_name("GET", &format!("https://x.io/{}", "a".repeat(100)))
                .chars()
                .count(),
            80
        );
    }
}
