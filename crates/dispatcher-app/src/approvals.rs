//! Approval prompts (ARCHITECTURE.md §7, §8b): a non-modal stack of cards
//! at the bottom right, one per pending approval, from any caller (agent
//! sessions, MCP clients).
//!
//! The stack is the Windlass shell's ([`windlass_ui::approvals`]); this
//! module is Dispatcher's [`ApprovalPresenter`] for it. Cards come from
//! `ApprovalRequested` events and from `approval.list` (startup and re-sync)
//! and leave on `ApprovalResolved`, whoever answered. The buttons call
//! `approval.respond` as this window's `Ui` caller.
//!
//! A consent change from the browser extension's popup
//! ([`PendingApproval::is_consent`], ARCHITECTURE.md §8c) is a confirmation:
//! "Confirm" / "Decline", no session grant, and a reminder to confirm only
//! what the user just asked for in the popup.

use std::{collections::HashMap, rc::Rc};

use dispatcher_core::action::{ActionError, BROWSER_EXTENSION_CLIENT, Caller, PendingApproval};
pub use windlass_ui::approvals::{ApprovalEvent, ApprovalStack};
use windlass_ui::approvals::{ApprovalPresenter, Confirmation};

use crate::{api::Api, present};

/// Dispatcher's words on approval cards.
pub struct DispatcherPresenter;

impl ApprovalPresenter for DispatcherPresenter {
    fn caller_label(&self, caller: &Caller, session_titles: &HashMap<String, String>) -> String {
        caller_label(caller, session_titles)
    }

    fn confirmation(&self, approval: &PendingApproval) -> Option<Confirmation> {
        approval.is_consent().then(|| Confirmation {
            title: "Confirm a browser consent".to_owned(),
            note: "Confirm only if you just asked for this in the extension's popup. \
                   Turning it off later needs no confirmation."
                .to_owned(),
        })
    }

    fn error_summary(&self, error: &ActionError) -> String {
        present::error_summary(error)
    }
}

/// The approval stack of a window using `api`.
pub fn stack(api: Api) -> ApprovalStack {
    ApprovalStack::new(Rc::new(api), Rc::new(DispatcherPresenter))
}

/// Who is asking, for the card's header: the shell's labels, and the
/// browser extension's popup by name.
pub fn caller_label(caller: &Caller, session_titles: &HashMap<String, String>) -> String {
    match caller {
        Caller::Ui { client } if client.starts_with(BROWSER_EXTENSION_CLIENT) => {
            "Chrome extension".to_owned()
        }
        _ => windlass_ui::approvals::caller_label(caller, session_titles),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caller_labels_name_the_session_or_client() {
        let titles = HashMap::from([("abc".to_owned(), "Make a request".to_owned())]);
        let agent = Caller::Agent {
            session: "abc".into(),
        };
        assert_eq!(caller_label(&agent, &titles), "Agent · Make a request");
        let other = Caller::Agent {
            session: "0123456789".into(),
        };
        assert_eq!(caller_label(&other, &titles), "Agent · session 01234567");
        let mcp = Caller::Mcp {
            client: "cursor".into(),
        };
        assert_eq!(caller_label(&mcp, &titles), "MCP client · cursor");
        let popup = Caller::Ui {
            client: "browser-extension:abc".into(),
        };
        assert_eq!(caller_label(&popup, &titles), "Chrome extension");
    }
}
