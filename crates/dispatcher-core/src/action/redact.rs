//! Masking credentials in action inputs: the kernel's rules
//! ([`windlass_core::action::redact`]) plus Dispatcher's free-text inputs
//! (cURL commands, HAR and `.http` files).

use serde_json::{Map, Value};

use super::REDACTED;

/// The kernel's [`redact_action_input`](windlass_core::action::redact_action_input)
/// (`secret.*` inputs masked whole, credential-like keys masked), plus
/// credentials inside free text the key rules can't see. Approval events
/// and audit records use this.
pub fn redact_action_input(action: &str, input: &Value) -> Value {
    let mut out = windlass_core::action::redact_action_input(action, input);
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
