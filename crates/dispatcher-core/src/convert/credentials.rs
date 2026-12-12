//! Taking credentials out of imported requests (ARCHITECTURE.md §9).
//!
//! A pasted cURL command or a HAR file usually carries the user's live
//! session: `Authorization` and `Cookie` headers, API-key headers, tokens in
//! query strings. Workspace files are meant for git, so by default each such
//! value is replaced with a `{{variable}}` and reported; the caller can then
//! store the values as secrets ([`ExtractedSecret`]) or drop them.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::action::is_sensitive_key;
use crate::model::{Body, KeyValue, Request};
use crate::secrets::Secret;

/// What to do with credentials found in an imported request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialMode {
    /// Replace each value with a `{{variable}}` (the default). The values are
    /// not written to workspace files.
    #[default]
    Variable,
    /// Remove the header, query parameter or form field.
    Drop,
    /// Keep the values verbatim in the request.
    Keep,
}

/// One credential found in an import. Never holds the value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CredentialReport {
    /// `header`, `query` or `form`.
    pub location: String,
    /// The header, parameter or field name, as written.
    pub name: String,
    /// The variable now standing for the value (`variable` mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variable: Option<String>,
    /// `variable`, `dropped` or `kept`.
    pub action: String,
    /// How many requests had it (HAR imports repeat headers).
    pub count: usize,
    /// The variable is an existing secret that already holds this value,
    /// so nothing new was stored (repeated imports reuse `token` instead of
    /// creating `token_2`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub existing: bool,
}

/// A credential value taken out of a request, to store as a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedSecret {
    /// The variable name used in the request.
    pub variable: String,
    /// What it was, such as `header Authorization`.
    pub source: String,
    /// The value. Its `Debug` is redacted.
    pub value: Secret,
}

/// Header names that carry credentials beyond [`is_sensitive_key`]'s
/// fragments (`token`, `secret`, `password`, `authorization`, `api_key`,
/// `cookie`).
const EXTRA_HEADER_FRAGMENTS: &[&str] = &["api-key", "apikey", "session", "x-auth"];

/// Whether a header named `name` carries a credential.
pub fn is_credential_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_sensitive_key(&lower) || EXTRA_HEADER_FRAGMENTS.iter().any(|f| lower.contains(f))
}

/// Whether a query parameter or form field named `name` carries a credential.
pub fn is_credential_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    is_sensitive_key(&lower) || matches!(lower.as_str(), "apikey" | "api-key" | "key" | "sig")
}

/// What a reserved name holds, compared with a credential value (see
/// [`CredentialScrubber::reuse_existing`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    /// A secret that already holds this value: reuse it, nothing to store.
    Same,
    /// A declared secret with no value yet: reuse the name and store this
    /// value in it.
    Unset,
    /// Something else (another value, a plain var): pick another name.
    Other,
}

/// Asked for a reserved `name` and a credential `value`.
pub type ExistingSecret = Box<dyn Fn(&str, &str) -> Existing + Send + Sync>;

/// Replaces, drops or keeps credentials across one or more requests. The
/// same value always maps to the same variable, so a HAR file's hundred
/// copies of one `Cookie` header become one variable.
pub struct CredentialScrubber {
    mode: CredentialMode,
    /// Value → variable.
    by_value: HashMap<String, String>,
    /// Names new variables must not take.
    reserved: HashSet<String>,
    /// Asked before skipping a reserved name.
    existing: Option<ExistingSecret>,
    secrets: Vec<ExtractedSecret>,
    reports: Vec<CredentialReport>,
}

impl std::fmt::Debug for CredentialScrubber {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `by_value` holds the credential values: never print it.
        f.debug_struct("CredentialScrubber")
            .field("mode", &self.mode)
            .field("reserved", &self.reserved)
            .field("secrets", &self.secrets)
            .field("reports", &self.reports)
            .finish_non_exhaustive()
    }
}

impl CredentialScrubber {
    /// A scrubber in `mode`.
    pub fn new(mode: CredentialMode) -> Self {
        Self {
            mode,
            by_value: HashMap::new(),
            reserved: HashSet::new(),
            existing: None,
            secrets: Vec::new(),
            reports: Vec::new(),
        }
    }

    /// Keeps new variables off `names` (for example an environment's
    /// existing secrets, so storing imported values never replaces them).
    pub fn reserve(&mut self, names: impl IntoIterator<Item = String>) {
        self.reserved.extend(names);
    }

    /// Before skipping a reserved name, asks `existing(name, value)` what it
    /// holds: a secret with the same value is reused and nothing is
    /// extracted, so importing the same credential twice doesn't create
    /// `token_2`; a declared secret with no value is reused and the value
    /// extracted to fill it.
    pub fn reuse_existing(&mut self, existing: ExistingSecret) {
        self.existing = Some(existing);
    }

    /// Scrubs `request`'s headers, query parameters and form fields.
    pub fn scrub(&mut self, request: &mut Request) {
        let headers = std::mem::take(&mut request.headers);
        request.headers = self.scrub_list("header", headers, is_credential_header);
        let query = std::mem::take(&mut request.query);
        request.query = self.scrub_list("query", query, is_credential_param);
        if let Body::Form { fields } = &mut request.body {
            let taken = std::mem::take(fields);
            *fields = self.scrub_list("form", taken, is_credential_param);
        }
    }

    fn scrub_list(
        &mut self,
        location: &str,
        items: Vec<KeyValue>,
        is_credential: fn(&str) -> bool,
    ) -> Vec<KeyValue> {
        let mut out = Vec::with_capacity(items.len());
        for mut item in items {
            if !is_credential(&item.name) {
                out.push(item);
                continue;
            }
            let (prefix, secret) = split_scheme(&item.name, &item.value);
            // Empty, or already a placeholder (`Bearer {{token}}`, a shell
            // variable turned into one): nothing to hide.
            if secret.trim().is_empty() || secret.contains("{{") {
                out.push(item);
                continue;
            }
            match self.mode {
                CredentialMode::Keep => {
                    self.report(location, &item.name, None, "kept");
                    out.push(item);
                }
                CredentialMode::Drop => self.report(location, &item.name, None, "dropped"),
                CredentialMode::Variable => {
                    let (variable, existing) =
                        self.variable_for(location, &item.name, &prefix, secret);
                    self.report(location, &item.name, Some(variable.clone()), "variable");
                    if existing {
                        for report in &mut self.reports {
                            if report.variable.as_deref() == Some(variable.as_str()) {
                                report.existing = true;
                            }
                        }
                    }
                    item.value = format!("{prefix}{{{{{variable}}}}}");
                    out.push(item);
                }
            }
        }
        out
    }

    /// The variable for `value`, and whether it is an existing secret that
    /// already holds it.
    fn variable_for(
        &mut self,
        location: &str,
        name: &str,
        prefix: &str,
        value: &str,
    ) -> (String, bool) {
        if let Some(variable) = self.by_value.get(value) {
            let existing = !self.secrets.iter().any(|s| s.variable == *variable);
            return (variable.clone(), existing);
        }
        let base = base_variable(name, prefix);
        let mut variable = base.clone();
        let mut n = 1;
        loop {
            let used_here = self.by_value.values().any(|v| *v == variable);
            if !used_here && !self.reserved.contains(&variable) {
                break;
            }
            let existing = match (&self.existing, used_here) {
                (Some(f), false) => f(&variable, value),
                _ => Existing::Other,
            };
            match existing {
                Existing::Same => {
                    self.by_value.insert(value.to_owned(), variable.clone());
                    return (variable, true);
                }
                Existing::Unset => break,
                Existing::Other => {}
            }
            n += 1;
            variable = format!("{base}_{n}");
        }
        self.by_value.insert(value.to_owned(), variable.clone());
        self.secrets.push(ExtractedSecret {
            variable: variable.clone(),
            source: format!("{location} {name}"),
            value: Secret::new(value),
        });
        (variable, false)
    }

    fn report(&mut self, location: &str, name: &str, variable: Option<String>, action: &str) {
        if let Some(existing) = self.reports.iter_mut().find(|r| {
            r.location == location
                && r.name.eq_ignore_ascii_case(name)
                && r.variable == variable
                && r.action == action
        }) {
            existing.count += 1;
            return;
        }
        self.reports.push(CredentialReport {
            location: location.to_owned(),
            name: name.to_owned(),
            variable,
            action: action.to_owned(),
            count: 1,
            existing: false,
        });
    }

    /// What was found, one entry per (location, name, variable).
    pub fn reports(&self) -> &[CredentialReport] {
        &self.reports
    }

    /// The values replaced by variables (`variable` mode only).
    pub fn secrets(&self) -> &[ExtractedSecret] {
        &self.secrets
    }

    /// Reports and extracted values.
    pub fn finish(self) -> (Vec<CredentialReport>, Vec<ExtractedSecret>) {
        (self.reports, self.secrets)
    }
}

/// Splits an auth scheme off `Authorization`-style values: `Bearer abc` →
/// (`"Bearer "`, `"abc"`). Other values have no prefix.
fn split_scheme<'a>(name: &str, value: &'a str) -> (String, &'a str) {
    let lower = name.to_ascii_lowercase();
    if (lower == "authorization" || lower == "proxy-authorization")
        && let Some((scheme, rest)) = value.split_once(' ')
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return (format!("{scheme} "), rest.trim_start());
    }
    (String::new(), value)
}

/// `token` for Bearer, `basic_auth` for Basic, `cookie`, else the name as a
/// variable (`X-Api-Key` → `x_api_key`).
fn base_variable(name: &str, prefix: &str) -> String {
    let lower = name.to_ascii_lowercase();
    match (lower.as_str(), prefix.trim().to_ascii_lowercase().as_str()) {
        ("authorization", "bearer") => return "token".into(),
        ("authorization", "basic") => return "basic_auth".into(),
        ("cookie", _) => return "cookie".into(),
        _ => {}
    }
    let mut out: String = lower
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    out = out.trim_matches('_').to_owned();
    if !out.starts_with(|c: char| c.is_ascii_alphabetic()) {
        out.insert_str(0, "v_");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Method;

    fn request() -> Request {
        let mut r = Request::new("x", Method::post(), "https://x.io");
        r.headers = vec![
            KeyValue::new("Authorization", "Bearer abc"),
            KeyValue::new("Cookie", "sid=1"),
            KeyValue::new("X-Api-Key", "k1"),
            KeyValue::new("Accept", "*/*"),
            KeyValue::new("X-Token", "{{already}}"),
        ];
        r.query = vec![KeyValue::new("api_key", "q1"), KeyValue::new("page", "1")];
        r.body = Body::Form {
            fields: vec![
                KeyValue::new("user", "ada"),
                KeyValue::new("password", "hunter2"),
            ],
        };
        r
    }

    #[test]
    fn variable_mode_replaces_values() {
        let mut s = CredentialScrubber::new(CredentialMode::Variable);
        let mut r = request();
        s.scrub(&mut r);
        let values: Vec<_> = r.headers.iter().map(|h| h.value.as_str()).collect();
        assert_eq!(
            values,
            [
                "Bearer {{token}}",
                "{{cookie}}",
                "{{x_api_key}}",
                "*/*",
                "{{already}}"
            ]
        );
        assert_eq!(r.query[0].value, "{{api_key}}");
        let Body::Form { fields } = &r.body else {
            panic!("form body")
        };
        assert_eq!(fields[1].value, "{{password}}");
        let (reports, secrets) = s.finish();
        assert_eq!(reports.len(), 5);
        assert_eq!(secrets[0].variable, "token");
        assert_eq!(secrets[0].value.expose(), "abc");
        assert_eq!(secrets[0].source, "header Authorization");
        assert!(!format!("{secrets:?}").contains("hunter2"));
    }

    #[test]
    fn same_value_same_variable_and_distinct_values_get_suffixes() {
        let mut s = CredentialScrubber::new(CredentialMode::Variable);
        for token in ["a", "b", "a"] {
            let mut r = Request::new("x", Method::get(), "https://x.io");
            r.headers = vec![KeyValue::new("Authorization", format!("Bearer {token}"))];
            s.scrub(&mut r);
        }
        let variables: Vec<_> = s.secrets().iter().map(|s| s.variable.as_str()).collect();
        assert_eq!(variables, ["token", "token_2"]);
        let counts: Vec<_> = s.reports().iter().map(|r| r.count).collect();
        assert_eq!(counts, [2, 1]);

        let mut s = CredentialScrubber::new(CredentialMode::Variable);
        s.reserve(["token".to_owned()]);
        let mut r = Request::new("x", Method::get(), "https://x.io");
        r.headers = vec![KeyValue::new("Authorization", "Bearer a")];
        s.scrub(&mut r);
        assert_eq!(r.headers[0].value, "Bearer {{token_2}}");
    }

    #[test]
    fn existing_secrets_with_the_same_value_are_reused() {
        let mut s = CredentialScrubber::new(CredentialMode::Variable);
        s.reserve(["token".to_owned(), "token_2".to_owned()]);
        // `token` holds another value, `token_2` holds this one.
        s.reuse_existing(Box::new(|name, value| {
            if name == "token_2" && value == "same" {
                Existing::Same
            } else {
                Existing::Other
            }
        }));
        for token in ["same", "same", "new"] {
            let mut r = Request::new("x", Method::get(), "https://x.io");
            r.headers = vec![KeyValue::new("Authorization", format!("Bearer {token}"))];
            s.scrub(&mut r);
        }
        let reports = s.reports().to_vec();
        assert_eq!(reports[0].variable.as_deref(), Some("token_2"));
        assert!(reports[0].existing);
        assert_eq!(reports[0].count, 2);
        assert_eq!(reports[1].variable.as_deref(), Some("token_3"));
        assert!(!reports[1].existing);
        // Only the new value is extracted to store.
        let variables: Vec<_> = s.secrets().iter().map(|s| s.variable.as_str()).collect();
        assert_eq!(variables, ["token_3"]);
        assert!(!format!("{s:?}").contains("same"));

        // A declared secret without a value takes the first new value.
        let mut s = CredentialScrubber::new(CredentialMode::Variable);
        s.reserve(["token".to_owned()]);
        s.reuse_existing(Box::new(|_, _| Existing::Unset));
        let mut r = Request::new("x", Method::get(), "https://x.io");
        r.headers = vec![KeyValue::new("Authorization", "Bearer v")];
        s.scrub(&mut r);
        assert_eq!(r.headers[0].value, "Bearer {{token}}");
        assert_eq!(s.secrets()[0].variable, "token");
        assert!(!s.reports()[0].existing);
    }

    #[test]
    fn drop_and_keep() {
        let mut s = CredentialScrubber::new(CredentialMode::Drop);
        let mut r = request();
        s.scrub(&mut r);
        let names: Vec<_> = r.headers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["Accept", "X-Token"]);
        assert_eq!(r.query.len(), 1);
        assert!(s.secrets().is_empty());

        let mut s = CredentialScrubber::new(CredentialMode::Keep);
        let mut r = request();
        s.scrub(&mut r);
        assert_eq!(r, request());
        assert!(s.reports().iter().all(|r| r.action == "kept"));
    }

    #[test]
    fn variable_names() {
        assert_eq!(base_variable("Authorization", "Basic "), "basic_auth");
        assert_eq!(base_variable("Authorization", "Token "), "authorization");
        assert_eq!(
            base_variable("Proxy-Authorization", ""),
            "proxy_authorization"
        );
        assert_eq!(base_variable("X-Session-Id", ""), "x_session_id");
        assert_eq!(base_variable("1token", ""), "v_1token");
        assert!(is_credential_header("x-csrf-token"));
        assert!(is_credential_header("X-Auth-User"));
        assert!(!is_credential_header("Accept"));
    }
}
