//! The status bar's browser indicator (ARCHITECTURE.md §8c, §8d): whether
//! the extension is connected, whether it captures, and how many
//! Dispatcher browser sessions (CDP) run. Fed by `browser.status`
//! at startup (and after lagged events) and by `BrowserChanged` events.
//! Pure view-model; the status bar renders it.

use dispatcher_core::events::Event;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserIndicator {
    pub connected: bool,
    pub peers: usize,
    pub capturing: bool,
    pub captured: usize,
    /// Running Dispatcher browser sessions.
    pub sessions: usize,
}

impl BrowserIndicator {
    /// From a `browser.status` output.
    pub fn from_status(status: &Value) -> Self {
        let peers = status["peers"].as_array().map_or(0, Vec::len);
        Self {
            connected: status["connected"].as_bool().unwrap_or(peers > 0),
            peers,
            capturing: status["capture"]["active"].as_bool().unwrap_or(false),
            captured: status["capture"]["count"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            sessions: status["sessions"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
        }
    }

    /// From a `BrowserChanged` event; `None` for other events.
    pub fn from_event(event: &Event) -> Option<Self> {
        match *event {
            Event::BrowserChanged {
                connected,
                peers,
                capturing,
                captured,
                sessions,
            } => Some(Self {
                connected,
                peers,
                capturing,
                captured,
                sessions,
            }),
            _ => None,
        }
    }

    /// The status bar text.
    pub fn label(&self) -> String {
        let mut label = "browser".to_owned();
        match self.sessions {
            0 => {}
            1 => label.push_str(" · 1 session"),
            n => label.push_str(&format!(" · {n} sessions")),
        }
        if self.capturing {
            label.push_str(&format!(" · rec {}", self.captured));
        }
        label
    }

    /// Whether anything is live (the dot is green).
    pub fn active(&self) -> bool {
        self.connected || self.sessions > 0
    }

    /// The tooltip.
    pub fn tooltip(&self) -> String {
        let state = match (self.connected, self.peers) {
            (false, _) => "Browser extension not connected. Load extension/dist in Chrome, run \
                           `dispatch browser install`, and keep the daemon running."
                .to_owned(),
            (true, 1) => "Browser extension connected.".to_owned(),
            (true, n) => format!("Browser extension connected in {n} profiles."),
        };
        let state = match self.sessions {
            0 => state,
            1 => format!(
                "{state} 1 Dispatcher browser session running (Browser: Browser Sessions in the palette)."
            ),
            n => format!(
                "{state} {n} Dispatcher browser sessions running (Browser: Browser Sessions in the palette)."
            ),
        };
        if self.capturing {
            format!(
                "{state} Capturing: {} requests so far (Browser: Captured Requests in the palette).",
                self.captured
            )
        } else {
            state
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_status_and_events() {
        let status = json!({
            "connected": true,
            "peers": [{"extension_id": "x"}],
            "capture": {"active": true, "domains": [], "count": 4},
            "sessions": 1,
        });
        let s = BrowserIndicator::from_status(&status);
        assert_eq!(
            s,
            BrowserIndicator {
                connected: true,
                peers: 1,
                capturing: true,
                captured: 4,
                sessions: 1,
            }
        );
        assert_eq!(s.label(), "browser · 1 session · rec 4");
        assert!(s.tooltip().contains("1 Dispatcher browser session"));
        assert!(s.tooltip().contains("Capturing: 4"));

        let off = BrowserIndicator::from_event(&Event::BrowserChanged {
            connected: false,
            peers: 0,
            capturing: false,
            captured: 0,
            sessions: 0,
        })
        .unwrap();
        assert_eq!(off.label(), "browser");
        assert!(off.tooltip().contains("not connected"));
        assert!(
            BrowserIndicator::from_event(&Event::ActionsChanged {
                added: vec![],
                removed: vec![]
            })
            .is_none()
        );
    }
}
