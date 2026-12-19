//! Terminal plumbing shared by `dispatch agent` and `dispatch approvals`:
//! stdin lines as an async channel, the inline approval prompt, and short
//! renderings of callers and inputs. The kernel's ([`windlass_cli::console`]),
//! plus Dispatcher's hint.

use dispatcher_core::action::{ActionError, ApprovalDecision};
use dispatcher_protocol::Backend;
use serde_json::Value;

pub use windlass_cli::console::{
    StdinLines, caller_label, dim, parse_answer, print_approval_prompt, short_json, shorten, style,
};

use crate::daemon_spawn::app;

/// `approval.respond` as the CLI.
pub async fn respond(
    backend: &dyn Backend,
    approval_id: &str,
    decision: ApprovalDecision,
    reason: Option<&str>,
) -> Result<Value, ActionError> {
    windlass_cli::console::respond(app(), backend, approval_id, decision, reason).await
}

/// The hint shown when an approval can't be answered on this terminal.
pub fn approval_hint(action: &str, approval_id: &str) -> String {
    format!(
        "waiting for approval of {action}: approve it in the Dispatcher app or with \
         `dispatch approvals allow {approval_id}` (or `dispatch approvals watch`)"
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn answers() {
        assert_eq!(parse_answer("Y"), Some(ApprovalDecision::AllowOnce));
        assert_eq!(parse_answer(" s "), Some(ApprovalDecision::AllowSession));
        assert_eq!(parse_answer("no"), Some(ApprovalDecision::Deny));
        assert_eq!(parse_answer("maybe"), None);
    }

    #[test]
    fn shortens_on_char_boundaries() {
        assert_eq!(shorten("héllo wörld", 6), "héllo…");
        assert_eq!(shorten("a\nb", 10), "a b");
        assert_eq!(short_json(&json!({}), 10), "");
        assert_eq!(short_json(&json!({"a": 1}), 40), r#"{"a":1}"#);
    }
}
