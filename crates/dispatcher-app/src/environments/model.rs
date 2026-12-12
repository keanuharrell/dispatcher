//! The environment editor's pure parts: row order, validation, the diff a
//! save sends to `environment.update`, secret source badges and the
//! read-only `[network]` summary. No gpui here, so it is tested directly.

use dispatcher_core::{actions::SecretEntry, model::Environment, model::NetworkSettings};
use indexmap::IndexMap;
use serde_json::{Map, Value, json};

/// The var shown first: where requests go.
pub const FIRST_VAR: &str = "base_url";

/// An environment's vars in display order: `base_url` first, then file
/// order.
pub fn ordered_vars(vars: &IndexMap<String, String>) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    if let Some(ix) = out.iter().position(|(k, _)| k == FIRST_VAR) {
        let first = out.remove(ix);
        out.insert(0, first);
    }
    out
}

/// Whether `name` can be used as `{{name}}`: `[A-Za-z_][A-Za-z0-9_.-]*`.
/// The same rule `environment.update` enforces; checked here too so the
/// editor can point at the row before anything is sent. The message never
/// repeats what follows an `=` (a pasted `token=VALUE`).
pub fn check_name(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        return Ok(());
    }
    if name.contains('=') {
        return Err("A name can't contain `=` (values never go in names)".into());
    }
    Err("Use letters, digits, `_`, `.` and `-`, starting with a letter or `_`".into())
}

/// Whether `key` can name an environment file (`environments/<key>.toml`).
pub fn check_env_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("Enter a key, such as `staging`".into());
    }
    if key.starts_with('.') {
        return Err("A key can't start with `.`".into());
    }
    if !key
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err("Use letters, digits, `.`, `_` and `-`".into());
    }
    Ok(())
}

/// A problem with one var row, by its index in the draft.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowError {
    pub row: usize,
    pub message: String,
}

/// The `vars` patch for `environment.update` that turns `saved` into
/// `draft` (rows of name and value): changed and new vars set, missing ones
/// removed (null). Rows with neither a name nor a value are ignored (a row
/// just added). A renamed var is a removal plus an addition.
pub fn vars_patch(
    saved: &IndexMap<String, String>,
    draft: &[(String, String)],
) -> Result<IndexMap<String, Option<String>>, Vec<RowError>> {
    let mut errors = Vec::new();
    let mut seen: IndexMap<&str, usize> = IndexMap::new();
    for (row, (name, value)) in draft.iter().enumerate() {
        let name = name.trim();
        if name.is_empty() {
            if !value.is_empty() {
                errors.push(RowError {
                    row,
                    message: "Name the variable".into(),
                });
            }
            continue;
        }
        if let Err(message) = check_name(name) {
            errors.push(RowError { row, message });
            continue;
        }
        if seen.insert(name, row).is_some() {
            errors.push(RowError {
                row,
                message: format!("`{name}` is already defined above"),
            });
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let mut patch = IndexMap::new();
    for name in saved.keys() {
        if !seen.contains_key(name.as_str()) {
            patch.insert(name.clone(), None);
        }
    }
    for (name, value) in draft {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if saved.get(name) != Some(value) {
            patch.insert(name.to_owned(), Some(value.clone()));
        }
    }
    Ok(patch)
}

/// The `environment.update` input that creates `key`, copying the vars and
/// secret declarations (never values) of `from`.
pub fn create_input(
    workspace: &str,
    key: &str,
    name: Option<&str>,
    from: Option<&Environment>,
) -> Value {
    let mut input = json!({ "workspace": workspace, "env": key, "create": true });
    if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
        input["name"] = json!(name);
    }
    if let Some(from) = from {
        let vars: Map<String, Value> = from
            .vars
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        let secrets: Map<String, Value> = from
            .secrets
            .iter()
            .map(|(k, spec)| {
                let declaration = match &spec.description {
                    Some(d) => json!({ "description": d }),
                    None => json!({}),
                };
                (k.clone(), declaration)
            })
            .collect();
        if !vars.is_empty() {
            input["vars"] = Value::Object(vars);
        }
        if !secrets.is_empty() {
            input["secrets"] = Value::Object(secrets);
        }
    }
    input
}

/// How a secret's source is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceTone {
    /// A value is stored (keychain, memory).
    Stored,
    /// It comes from the process environment (CI).
    Environment,
    /// No value anywhere: requests that use it fail.
    Unset,
}

/// A secret's source badge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceBadge {
    pub label: String,
    pub tone: SourceTone,
    /// Explains the badge (which variable, what to do).
    pub tooltip: String,
}

impl SourceBadge {
    /// Whether the app can remove the value (`secret.delete`): only a
    /// value it stored, not one from the environment.
    pub fn removable(&self) -> bool {
        self.tone == SourceTone::Stored
    }
}

/// The badge for a secret from `secret.list` (`None`: not listed yet).
pub fn source_badge(entry: Option<&SecretEntry>) -> SourceBadge {
    let variable = entry.map(|e| e.variable.as_str()).unwrap_or("");
    match entry.and_then(|e| e.source.as_deref()) {
        Some("keychain") => SourceBadge {
            label: "keychain".into(),
            tone: SourceTone::Stored,
            tooltip: "Stored in the OS keychain".into(),
        },
        Some("memory") => SourceBadge {
            label: "memory".into(),
            tone: SourceTone::Stored,
            tooltip: "Stored in memory until the daemon exits".into(),
        },
        Some(other) if other.starts_with("environment") => SourceBadge {
            label: "env".into(),
            tone: SourceTone::Environment,
            tooltip: format!("From the environment variable {variable}"),
        },
        Some(other) => SourceBadge {
            label: other.to_owned(),
            tone: SourceTone::Stored,
            tooltip: format!("Stored ({other})"),
        },
        None => SourceBadge {
            label: "unset".into(),
            tone: SourceTone::Unset,
            tooltip: if variable.is_empty() {
                "No value: requests that use it fail".into()
            } else {
                format!("No value: Set… stores one, or export {variable}")
            },
        },
    }
}

/// The `[network]` table as label and value rows, for a read-only summary.
/// A literal password in a proxy URL is masked; `{{variables}}` are shown
/// as written (they are names, not values).
pub fn network_rows(network: &NetworkSettings) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(proxy) = &network.proxy {
        rows.push(("Proxy", mask_url_password(proxy)));
    }
    if !network.no_proxy.is_empty() {
        rows.push(("No proxy", network.no_proxy.join(", ")));
    }
    if let Some(ca) = &network.ca_file {
        rows.push(("CA file", ca.clone()));
    }
    if let Some(cert) = &network.client_cert {
        rows.push(("Client certificate", cert.clone()));
    }
    if let Some(key) = &network.client_key {
        rows.push(("Client key", key.clone()));
    }
    if let Some(p12) = &network.client_pkcs12 {
        rows.push(("PKCS#12", p12.clone()));
    }
    if let Some(password) = &network.client_pkcs12_password {
        rows.push(("PKCS#12 password", mask_literal(password)));
    }
    rows
}

/// `value` when it is only a `{{variable}}`, else a mask.
fn mask_literal(value: &str) -> String {
    let t = value.trim();
    let template = t
        .strip_prefix("{{")
        .and_then(|t| t.strip_suffix("}}"))
        .is_some_and(|inner| !inner.trim().is_empty() && !inner.contains(['{', '}']));
    if template {
        t.to_owned()
    } else {
        "••••••".to_owned()
    }
}

/// `scheme://user:password@host` with a literal password masked.
pub fn mask_url_password(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(authority_end);
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    let Some((user, password)) = userinfo.split_once(':') else {
        return url.to_owned();
    };
    format!("{scheme}://{user}:{}@{host}{tail}", mask_literal(password))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn base_url_comes_first() {
        let vars = map(&[("a", "1"), ("base_url", "http://x"), ("b", "2")]);
        let names: Vec<String> = ordered_vars(&vars).into_iter().map(|(k, _)| k).collect();
        assert_eq!(names, ["base_url", "a", "b"]);
    }

    #[test]
    fn the_patch_sets_changes_and_removes_missing_vars() {
        let saved = map(&[("base_url", "http://a"), ("old", "1"), ("same", "s")]);
        let draft = rows(&[
            ("base_url", "http://b"),
            ("same", "s"),
            ("new", "n"),
            ("", ""),
        ]);
        let patch = vars_patch(&saved, &draft).unwrap();
        let expected: IndexMap<String, Option<String>> = [
            ("old".to_owned(), None),
            ("base_url".to_owned(), Some("http://b".to_owned())),
            ("new".to_owned(), Some("n".to_owned())),
        ]
        .into_iter()
        .collect();
        assert_eq!(patch, expected);
        assert!(
            vars_patch(
                &saved,
                &rows(&[("base_url", "http://a"), ("old", "1"), ("same", "s")])
            )
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn invalid_rows_are_reported_by_index() {
        let errors = vars_patch(
            &IndexMap::new(),
            &rows(&[
                ("ok", "1"),
                ("bad name", "2"),
                ("ok", "3"),
                ("", "orphan"),
                ("token=abc", ""),
            ]),
        )
        .unwrap_err();
        let at: Vec<usize> = errors.iter().map(|e| e.row).collect();
        assert_eq!(at, [1, 2, 3, 4]);
        assert!(!errors[3].message.contains("abc"), "never echo past `=`");
    }

    #[test]
    fn environment_keys() {
        assert!(check_env_key("staging-2").is_ok());
        for bad in ["", ".hidden", "a/b", "a b"] {
            assert!(check_env_key(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn creating_copies_vars_and_declarations_only() {
        let mut from = Environment::default();
        from.vars.insert("base_url".into(), "http://x".into());
        from.secrets.insert("token".into(), Default::default());
        let input = create_input("ws", "staging", Some(" Staging "), Some(&from));
        assert_eq!(
            input,
            json!({
                "workspace": "ws", "env": "staging", "create": true, "name": "Staging",
                "vars": { "base_url": "http://x" }, "secrets": { "token": {} }
            })
        );
        let bare = create_input("ws", "qa", Some(""), None);
        assert_eq!(
            bare,
            json!({ "workspace": "ws", "env": "qa", "create": true })
        );
    }

    #[test]
    fn badges() {
        let entry = |source: Option<&str>| SecretEntry {
            env: "dev".into(),
            name: "token".into(),
            description: None,
            source: source.map(str::to_owned),
            variable: "DISPATCHER_SECRET_TOKEN".into(),
        };
        let keychain = source_badge(Some(&entry(Some("keychain"))));
        assert_eq!(
            (keychain.label.as_str(), keychain.removable()),
            ("keychain", true)
        );
        let env = source_badge(Some(&entry(Some("environment variable"))));
        assert_eq!((env.label.as_str(), env.removable()), ("env", false));
        assert!(env.tooltip.contains("DISPATCHER_SECRET_TOKEN"));
        let unset = source_badge(Some(&entry(None)));
        assert_eq!(unset.tone, SourceTone::Unset);
    }

    #[test]
    fn network_summary_masks_literal_passwords() {
        let network = NetworkSettings {
            proxy: Some("http://me:hunter2@proxy.corp:8080/x".into()),
            no_proxy: vec!["localhost".into(), ".corp".into()],
            client_pkcs12_password: Some("{{p12_password}}".into()),
            ..Default::default()
        };
        let rows = network_rows(&network);
        assert_eq!(
            rows[0],
            ("Proxy", "http://me:••••••@proxy.corp:8080/x".to_owned())
        );
        assert_eq!(rows[1].1, "localhost, .corp");
        assert_eq!(rows[2], ("PKCS#12 password", "{{p12_password}}".to_owned()));
        assert_eq!(
            mask_url_password("http://me:{{proxy_password}}@p:1"),
            "http://me:{{proxy_password}}@p:1"
        );
        assert_eq!(mask_url_password("system"), "system");
        assert!(network_rows(&NetworkSettings::default()).is_empty());
    }
}
