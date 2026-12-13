//! Consent changes that arrive through the bridge wait for the user's
//! confirmation in Dispatcher (ARCHITECTURE.md §8c, "Confirming consent from
//! the popup").
//!
//! The bridge can't tell the extension's popup from another same-user
//! process speaking the relay protocol, so a popup action that grants
//! something (cookie sync, in-page requests, capture of every site, ...)
//! becomes a non-grantable approval ([`CONSENT_RULE`]) that the app, or
//! `dispatch approvals` in the user's terminal, confirms. Turning things off
//! applies at once and withdraws a pending ask for the same thing.
//!
//! This module is pure: what an action changes, and the prompt. The
//! bridge keeps the pending records ([`crate::bridge::BrowserBridge`]).

use dispatcher_core::action::{ApprovalContext, AskRequest, CONSENT_RULE, GrantScope};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{AgentAccess, BrowserConfig, normalize_domain};

/// How long a denied, expired or failed consent stays listed (so the popup
/// can say what happened) after it ended.
pub const ENDED_CONSENT_TTL_MS: u64 = 10 * 60 * 1000;

/// What a consent change turns on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsentKind {
    /// Cookie sync into the keychain (`browser.cookies.allow`).
    Cookies,
    /// In-page requests (`browser.in_page.allow`).
    InPage,
    /// Impersonated requests (`browser.impersonate.allow`).
    Impersonate,
    /// Agents without approval (`browser.agents.allow`).
    Agents,
    /// Borrowing the page's Authorization (`browser.page_auth.allow`).
    PageAuth,
    /// Capture of every site, or of several (`browser.capture.start`
    /// without exactly one domain).
    Capture,
}

/// Where a consent stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsentState {
    /// Waiting for the user's confirmation in Dispatcher.
    Pending,
    /// The user declined it.
    Denied,
    /// Nobody confirmed it in time.
    Expired,
    /// Confirmed, but applying it failed (`message` says why).
    Failed,
}

/// A consent change that arrived through the bridge, as the extension and
/// `browser.status` see it. Applied ones leave the list (the settings show
/// them); withdrawn ones too.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PeerConsent {
    /// The approval's id: `dispatch approvals allow <id>` confirms it.
    pub id: String,
    pub kind: ConsentKind,
    /// The action that applies it once confirmed.
    pub action: String,
    /// The domain it is for (`None`: capture of every site, or of
    /// `domains`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// For a capture of several sites.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<String>,
    pub state: ConsentState,
    /// Why it was denied or failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Unix milliseconds.
    pub created_ms: u64,
    /// Unix milliseconds: a pending consent expires then.
    pub expires_ms: u64,
}

/// A consent change to confirm.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentRequest {
    pub kind: ConsentKind,
    /// Normalized; `None` for a capture.
    pub domain: Option<String>,
    /// A capture's filter (empty: every site).
    pub domains: Vec<String>,
}

impl ConsentRequest {
    /// Whether `other` asks for the same thing (one pending ask each).
    pub fn same_as(&self, consent: &PeerConsent) -> bool {
        self.kind == consent.kind
            && self.domain == consent.domain
            && self.domains == consent.domains
    }

    /// Whether the configuration already grants it (then the action runs
    /// at once: it changes nothing). `capture`: the running capture's
    /// filter, if one runs.
    pub fn already_granted(&self, config: &BrowserConfig, capture: Option<&[String]>) -> bool {
        let settings = self.domain.as_deref().and_then(|d| config.domains.get(d));
        match self.kind {
            ConsentKind::Cookies => settings.is_some_and(|s| s.cookies),
            ConsentKind::InPage => settings.is_some_and(|s| s.in_page),
            ConsentKind::Impersonate => settings.is_some_and(|s| s.impersonate),
            ConsentKind::Agents => settings.is_some_and(|s| s.agents == AgentAccess::Allow),
            ConsentKind::PageAuth => settings.is_some_and(|s| s.page_auth),
            ConsentKind::Capture => capture.is_some_and(|running| {
                running.is_empty() || (!self.domains.is_empty() && running == self.domains)
            }),
        }
    }

    /// The approval: a one-line prompt that says what is being allowed and
    /// what it means, never grantable for the session.
    pub fn ask(&self) -> AskRequest {
        let d = self.domain.as_deref().unwrap_or("?");
        let prompt = match self.kind {
            ConsentKind::Cookies => format!(
                "Chrome extension wants to turn on cookie sync for {d}: the session cookies of \
                 that site will be stored in your keychain and used by Dispatcher"
            ),
            ConsentKind::InPage => format!(
                "Chrome extension wants to allow in-page requests on {d}: Dispatcher will run \
                 requests inside your open {d} tabs, with that site's session"
            ),
            ConsentKind::Impersonate => format!(
                "Chrome extension wants to allow impersonated requests to {d}: Dispatcher will \
                 send them with a browser's TLS fingerprint"
            ),
            ConsentKind::Agents => format!(
                "Chrome extension wants to let agents and MCP clients use your browser session \
                 on {d} without asking you"
            ),
            ConsentKind::PageAuth => format!(
                "Chrome extension wants to let in-page requests on {d} borrow the Authorization \
                 header the page computed"
            ),
            ConsentKind::Capture if self.domains.is_empty() => "Chrome extension wants to \
                capture the requests of every site you visit until capture stops: credentials \
                are masked, but URLs, other headers and bodies are kept in memory"
                .to_owned(),
            ConsentKind::Capture => format!(
                "Chrome extension wants to capture the requests of {} until capture stops",
                self.domains.join(", ")
            ),
        };
        AskRequest {
            prompt,
            scope: GrantScope::Never,
            context: Some(ApprovalContext {
                rule: CONSENT_RULE.to_owned(),
                reason: "a consent change from the browser extension: Dispatcher applies it \
                         only once you confirm it here"
                    .to_owned(),
                request: None,
            }),
        }
    }
}

/// What a popup action does to consent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsentEffect {
    /// It grants something: confirm first.
    Grant(ConsentRequest),
    /// It turns something off: apply at once, and withdraw a pending ask
    /// for the same kind (and domain; `None`: any).
    Withdraw(ConsentKind, Option<String>),
    /// Nothing to do with consent (capture of one site, groups, import).
    None,
}

/// Classifies a popup action. An invalid domain is an error (the action
/// would refuse it too).
pub fn classify(action: &str, input: &Value) -> Result<ConsentEffect, String> {
    let domain = || -> Result<String, String> {
        let raw = input.get("domain").and_then(Value::as_str).unwrap_or("");
        normalize_domain(raw).map_err(|e| e.to_string())
    };
    let grant = |kind| -> Result<ConsentEffect, String> {
        Ok(ConsentEffect::Grant(ConsentRequest {
            kind,
            domain: Some(domain()?),
            domains: Vec::new(),
        }))
    };
    let withdraw = |kind| -> Result<ConsentEffect, String> {
        Ok(ConsentEffect::Withdraw(kind, domain().ok()))
    };
    match action {
        "browser.cookies.allow" => grant(ConsentKind::Cookies),
        "browser.in_page.allow" => grant(ConsentKind::InPage),
        "browser.impersonate.allow" => grant(ConsentKind::Impersonate),
        "browser.agents.allow" => grant(ConsentKind::Agents),
        "browser.page_auth.allow" => grant(ConsentKind::PageAuth),
        "browser.cookies.revoke" => withdraw(ConsentKind::Cookies),
        "browser.in_page.revoke" => withdraw(ConsentKind::InPage),
        "browser.impersonate.revoke" => withdraw(ConsentKind::Impersonate),
        "browser.agents.revoke" => withdraw(ConsentKind::Agents),
        "browser.page_auth.revoke" => withdraw(ConsentKind::PageAuth),
        "browser.capture.stop" => Ok(ConsentEffect::Withdraw(ConsentKind::Capture, None)),
        "browser.capture.start" => {
            let mut domains = Vec::new();
            for d in input
                .get("domains")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let raw = d.as_str().unwrap_or("");
                domains.push(normalize_domain(raw).map_err(|e| e.to_string())?);
            }
            domains.sort();
            domains.dedup();
            // The current site (the popup's "Capture this site") is the
            // user's own click on that page: no consent change.
            if domains.len() == 1 {
                Ok(ConsentEffect::None)
            } else {
                Ok(ConsentEffect::Grant(ConsentRequest {
                    kind: ConsentKind::Capture,
                    domain: None,
                    domains,
                }))
            }
        }
        _ => Ok(ConsentEffect::None),
    }
}

/// Whether `withdraw` (a revoke's kind and domain) withdraws `consent`.
pub fn withdraws(kind: ConsentKind, domain: Option<&str>, consent: &PeerConsent) -> bool {
    consent.kind == kind && (domain.is_none() || consent.domain.as_deref() == domain)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::config::DomainSettings;

    #[test]
    fn allows_ask_and_revokes_withdraw() {
        let ConsentEffect::Grant(req) =
            classify("browser.cookies.allow", &json!({"domain": "Bank.Example"})).unwrap()
        else {
            panic!("a grant");
        };
        assert_eq!(req.kind, ConsentKind::Cookies);
        assert_eq!(req.domain.as_deref(), Some("bank.example"));
        assert!(req.ask().prompt.contains("cookie sync for bank.example"));
        assert_eq!(req.ask().scope, GrantScope::Never);
        assert_eq!(
            classify("browser.in_page.revoke", &json!({"domain": "a.io"})).unwrap(),
            ConsentEffect::Withdraw(ConsentKind::InPage, Some("a.io".into()))
        );
        assert_eq!(
            classify("browser.capture.stop", &json!({})).unwrap(),
            ConsentEffect::Withdraw(ConsentKind::Capture, None)
        );
        assert!(classify("browser.cookies.allow", &json!({"domain": ""})).is_err());
        assert_eq!(
            classify("browser.capture.import", &json!({})).unwrap(),
            ConsentEffect::None
        );
    }

    #[test]
    fn capture_of_one_site_is_immediate_every_site_asks() {
        assert_eq!(
            classify(
                "browser.capture.start",
                &json!({"domains": ["app.example"]})
            )
            .unwrap(),
            ConsentEffect::None
        );
        let ConsentEffect::Grant(all) = classify("browser.capture.start", &json!({})).unwrap()
        else {
            panic!("a grant");
        };
        assert!(all.domains.is_empty());
        assert!(all.ask().prompt.contains("every site"));
        let ConsentEffect::Grant(two) = classify(
            "browser.capture.start",
            &json!({"domains": ["b.io", "a.io"]}),
        )
        .unwrap() else {
            panic!("a grant");
        };
        assert_eq!(two.domains, ["a.io", "b.io"]);
    }

    #[test]
    fn already_granted_follows_the_config() {
        let mut config = BrowserConfig::default();
        config.domains.insert(
            "a.io".into(),
            DomainSettings {
                cookies: true,
                ..DomainSettings::default()
            },
        );
        let req = |kind, domain: &str| ConsentRequest {
            kind,
            domain: Some(domain.into()),
            domains: Vec::new(),
        };
        assert!(req(ConsentKind::Cookies, "a.io").already_granted(&config, None));
        assert!(!req(ConsentKind::InPage, "a.io").already_granted(&config, None));
        assert!(!req(ConsentKind::Cookies, "b.io").already_granted(&config, None));
        let all = ConsentRequest {
            kind: ConsentKind::Capture,
            domain: None,
            domains: Vec::new(),
        };
        assert!(!all.already_granted(&config, None));
        assert!(!all.already_granted(&config, Some(&["a.io".to_owned()])));
        assert!(all.already_granted(&config, Some(&[])));
    }
}
