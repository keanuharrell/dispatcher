//! Masking credentials in `container.inspect` output (ARCHITECTURE.md §8e,
//! "Secrets in inspect").

use dispatcher_core::action::{REDACTED, is_sensitive_key};
use serde_json::Value;

/// Name fragments that mark an environment variable as a credential, on top
/// of [`is_sensitive_key`]'s (`token`, `secret`, `password`, ...).
const EXTRA_SENSITIVE: &[&str] = &["pass", "key", "credential", "private", "dsn", "auth"];

/// Whether the variable `name` likely holds a credential.
pub fn is_sensitive_env(name: &str) -> bool {
    if is_sensitive_key(name) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    EXTRA_SENSITIVE.iter().any(|s| lower.contains(s))
}

/// `value` with the password of any `scheme://user:password@host` masked.
pub fn mask_url_password(value: &str) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_owned();
    };
    let rest_start = scheme_end + 3;
    let rest = &value[rest_start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return value.to_owned();
    };
    let userinfo = &authority[..at];
    let Some(colon) = userinfo.find(':') else {
        return value.to_owned();
    };
    format!(
        "{}{}:{REDACTED}{}",
        &value[..rest_start],
        &userinfo[..colon],
        &value[rest_start + at..]
    )
}

/// One `KEY=VALUE` entry, masked when needed.
pub fn mask_env_entry(entry: &str) -> String {
    match entry.split_once('=') {
        Some((name, _)) if is_sensitive_env(name) => format!("{name}={REDACTED}"),
        Some((name, value)) => format!("{name}={}", mask_url_password(value)),
        None => entry.to_owned(),
    }
}

/// Masks `Config.Env` of an inspect document in place. Other fields (labels,
/// command lines) are left alone: they are not where credentials usually
/// go, and masking them would hide what users look for.
pub fn mask_inspect(doc: &mut Value) {
    if let Some(env) = doc
        .get_mut("Config")
        .and_then(|c| c.get_mut("Env"))
        .and_then(Value::as_array_mut)
    {
        for item in env {
            if let Value::String(s) = item {
                *s = mask_env_entry(s);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_credentials_only() {
        assert_eq!(
            mask_env_entry("POSTGRES_PASSWORD=hunter2"),
            "POSTGRES_PASSWORD=••••"
        );
        assert_eq!(
            mask_env_entry("AWS_SECRET_ACCESS_KEY=x"),
            "AWS_SECRET_ACCESS_KEY=••••"
        );
        assert_eq!(mask_env_entry("STRIPE_KEY=sk_live"), "STRIPE_KEY=••••");
        assert_eq!(
            mask_env_entry("SENTRY_DSN=https://k@o.ingest"),
            "SENTRY_DSN=••••"
        );
        assert_eq!(mask_env_entry("PATH=/usr/bin"), "PATH=/usr/bin");
        assert_eq!(mask_env_entry("NO_EQUALS"), "NO_EQUALS");
        assert_eq!(
            mask_env_entry("DATABASE_URL=postgres://app:s3cret@db:5432/app?x=1"),
            "DATABASE_URL=postgres://app:••••@db:5432/app?x=1"
        );
        assert_eq!(
            mask_url_password("redis://cache:6379"),
            "redis://cache:6379"
        );
        assert_eq!(
            mask_url_password("https://user@host/p"),
            "https://user@host/p"
        );
    }

    #[test]
    fn masks_inspect_env() {
        let mut doc =
            json!({"Id": "x", "Config": {"Env": ["A=1", "API_TOKEN=t"], "Labels": {"k": "v"}}});
        mask_inspect(&mut doc);
        assert_eq!(doc["Config"]["Env"], json!(["A=1", "API_TOKEN=••••"]));
        let mut empty = json!({"Id": "x"});
        mask_inspect(&mut empty);
        assert_eq!(empty, json!({"Id": "x"}));
    }
}
