//! Masking secrets in action inputs before they are shown (approval
//! prompts) or persisted (audit logs).

use serde_json::{Map, Value};

/// What a redacted string becomes.
pub const REDACTED: &str = "••••";

/// Key fragments that mark a field as sensitive, matched case-insensitively
/// anywhere in the key.
const SENSITIVE: &[&str] = &[
    "token",
    "secret",
    "password",
    "authorization",
    "api_key",
    "cookie",
];

/// Whether a field or header named `key` holds a credential: its lowercased
/// name contains `token`, `secret`, `password`, `authorization`, `api_key` or
/// `cookie`.
pub fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SENSITIVE.iter().any(|s| key.contains(s))
}

/// A copy of `value` with credentials masked:
///
/// - every string field whose key [is sensitive](is_sensitive_key) becomes
///   [`REDACTED`];
/// - in a name/value pair (an object with string `name` and `value` fields,
///   like a request header or query parameter), the `value` is masked when
///   the `name` is sensitive, so `{ "name": "Authorization", "value": "Bearer x" }`
///   keeps its name and hides its value.
///
/// Arrays and nested objects are walked; non-string values are kept.
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(redact_object(map)),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

/// Action id prefixes whose whole input is sensitive: [`redact_action_input`]
/// replaces it with [`REDACTED`].
pub const SENSITIVE_ACTION_PREFIXES: &[&str] = &["secret."];

/// [`redact`] for the input of `action`, except that the input of a
/// sensitive action (`secret.*`, whose `value` field the key rules can't
/// recognize) becomes the string [`REDACTED`] as a whole. Approval events
/// and audit records use this.
pub fn redact_action_input(action: &str, input: &Value) -> Value {
    if SENSITIVE_ACTION_PREFIXES
        .iter()
        .any(|prefix| action.starts_with(prefix))
    {
        return Value::String(REDACTED.to_owned());
    }
    let mut out = redact(input);
    if let Value::Object(map) = &mut out {
        redact_free_text(action, map);
    }
    out
}

/// Inputs that carry credentials inside free text the key rules can't see:
/// a cURL `command` is shown with its credentials replaced by
/// `{{variables}}` (or masked whole if it doesn't parse), a HAR or `.http`
/// `content` is masked whole.
fn redact_free_text(action: &str, map: &mut Map<String, Value>) {
    match action {
        "import.curl" | "request.from_curl" => {
            if let Some(Value::String(command)) = map.get_mut("command") {
                *command = redact_curl(command);
            }
        }
        "import.har" | "import.http" => {
            if let Some(Value::String(content)) = map.get_mut("content") {
                *content = REDACTED.to_owned();
            }
        }
        _ => {}
    }
}

fn redact_curl(command: &str) -> String {
    use crate::convert::{CredentialMode, CredentialScrubber, from_curl, to_curl};
    match from_curl(command) {
        Ok(parsed) => {
            let mut request = parsed.request;
            CredentialScrubber::new(CredentialMode::Variable).scrub(&mut request);
            to_curl(&request).0
        }
        Err(_) => REDACTED.to_owned(),
    }
}

fn redact_object(map: &Map<String, Value>) -> Map<String, Value> {
    let pair_is_sensitive = matches!(
        (map.get("name"), map.get("value")),
        (Some(Value::String(name)), Some(Value::String(_))) if is_sensitive_key(name)
    );
    map.iter()
        .map(|(key, value)| {
            let masked = match value {
                Value::String(_) if is_sensitive_key(key) => Value::String(REDACTED.to_owned()),
                Value::String(_) if pair_is_sensitive && key == "value" => {
                    Value::String(REDACTED.to_owned())
                }
                other => redact(other),
            };
            (key.clone(), masked)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn masks_sensitive_string_fields() {
        let input = json!({
            "id": "users/login",
            "access_token": "abc",
            "Password": "hunter2",
            "X-API_KEY": "k",
            "nested": { "clientSecret": "s", "count": 3, "Cookie": "c=1" },
            "list": [{ "authorization": "Bearer x" }, "token-looking string"],
            "token_count": 5,
        });
        assert_eq!(
            redact(&input),
            json!({
                "id": "users/login",
                "access_token": REDACTED,
                "Password": REDACTED,
                "X-API_KEY": REDACTED,
                "nested": { "clientSecret": REDACTED, "count": 3, "Cookie": REDACTED },
                "list": [{ "authorization": REDACTED }, "token-looking string"],
                "token_count": 5,
            })
        );
    }

    #[test]
    fn masks_values_of_sensitive_name_value_pairs() {
        let input = json!({
            "headers": [
                { "name": "Authorization", "value": "Bearer x" },
                { "name": "Accept", "value": "*/*" },
            ],
        });
        assert_eq!(
            redact(&input),
            json!({
                "headers": [
                    { "name": "Authorization", "value": REDACTED },
                    { "name": "Accept", "value": "*/*" },
                ],
            })
        );
    }

    #[test]
    fn secret_actions_are_masked_whole() {
        let input = json!({
            "workspace_id": "providers",
            "environment": "api-key",
            "name": "anthropic",
            "value": "sk-ant-xyz",
        });
        assert_eq!(redact(&input)["value"], "sk-ant-xyz", "key rules miss it");
        assert_eq!(redact_action_input("secret.set", &input), json!(REDACTED));
        assert_eq!(
            redact_action_input("secret.delete", &input),
            json!(REDACTED)
        );
        assert_eq!(
            redact_action_input("request.create", &input),
            redact(&input)
        );
    }

    #[test]
    fn import_inputs_hide_credentials_in_free_text() {
        let input = json!({
            "command": "curl https://x.io -H 'Authorization: Bearer s3cret' -b 'sid=abc'",
            "name": "x",
        });
        for action in ["import.curl", "request.from_curl"] {
            let out = redact_action_input(action, &input);
            let command = out["command"].as_str().unwrap();
            assert!(
                !command.contains("s3cret") && !command.contains("abc"),
                "{command}"
            );
            assert!(command.contains("Bearer {{token}}"), "{command}");
        }
        let broken = json!({ "command": "curl 'https://x.io -H Authorization: Bearer s3cret" });
        assert_eq!(
            redact_action_input("import.curl", &broken)["command"],
            REDACTED
        );
        let har = json!({ "content": "{\"log\":{}}", "folder": "f" });
        for action in ["import.har", "import.http"] {
            assert_eq!(
                redact_action_input(action, &har),
                json!({ "content": REDACTED, "folder": "f" })
            );
        }
    }

    #[test]
    fn sensitive_keys() {
        assert!(is_sensitive_key("GITHUB_TOKEN"));
        assert!(is_sensitive_key("set-cookie"));
        assert!(!is_sensitive_key("url"));
        assert!(!is_sensitive_key("apikey"), "only api_key is listed");
    }
}
