//! [`SyncedSession`]: core's [`BrowserSession`] over `browser.toml` and the
//! synced cookie jar (ARCHITECTURE.md §6, §8c "Cookies", §9).
//!
//! - `check` answers per-domain enablement from `browser.toml`
//!   (`impersonate`, `cookies`), with the most specific entry winning.
//! - `cookies` reads the jars of every cookie-enabled entry covering the
//!   URL's host and keeps the cookies a browser would send there (domain,
//!   path, `Secure`, expiry). Each use is audited as
//!   [`COOKIES_AUDIT_ACTION`] with the caller, the host and the count; never
//!   names or values.

use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::time::Instant;

use dispatcher_core::Secret;
use dispatcher_core::action::{AuditOutcome, AuditRecord, AuditSink, Caller, ErrorCode};
use dispatcher_core::session::{BrowserSession, DomainUse, SessionCookie, SessionError};
use futures::future::{BoxFuture, FutureExt};
use serde_json::json;

use crate::bridge::{BrowserBridge, now_ms};
use crate::config::covers;
use crate::wire::Cookie;

/// The audit action id of a send that used synced cookies.
pub const COOKIES_AUDIT_ACTION: &str = "browser.cookies.use";

/// The browser module's [`BrowserSession`], installed by
/// [`register`](crate::register).
#[derive(Clone)]
pub struct SyncedSession {
    bridge: Arc<BrowserBridge>,
    audit: Option<Arc<dyn AuditSink>>,
}

impl fmt::Debug for SyncedSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncedSession")
            .field("audit", &self.audit.is_some())
            .finish_non_exhaustive()
    }
}

impl SyncedSession {
    pub fn new(bridge: Arc<BrowserBridge>, audit: Option<Arc<dyn AuditSink>>) -> Self {
        Self { bridge, audit }
    }

    /// The cookie-enabled entries covering `host`, most specific first.
    fn cookie_domains(&self, host: &str) -> Vec<String> {
        let config = self.bridge.config().get();
        let mut domains: Vec<String> = config
            .domains
            .iter()
            .filter(|(domain, s)| s.cookies && covers(domain, host))
            .map(|(domain, _)| domain.clone())
            .collect();
        domains.sort_by_key(|d| std::cmp::Reverse(d.len()));
        domains
    }

    async fn read(&self, url: &url::Url, host: &str) -> Result<Vec<SessionCookie>, SessionError> {
        self.check(host, DomainUse::Cookies)?;
        let now = now_ms() as f64 / 1000.0;
        let mut seen = HashSet::new();
        let mut picked: Vec<Cookie> = Vec::new();
        for domain in self.cookie_domains(host) {
            let stored = self
                .bridge
                .stored_cookies(&domain)
                .await
                .map_err(|e| SessionError::Failed(e.to_string()))?;
            for cookie in stored {
                if applies(&cookie, url, host, now)
                    && seen.insert((
                        cookie.name.clone(),
                        cookie.domain.clone(),
                        cookie.path.clone(),
                    ))
                {
                    picked.push(cookie);
                }
            }
        }
        // Longer paths first, as browsers send them (RFC 6265 §5.4).
        picked.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
        Ok(picked
            .into_iter()
            .map(|c| SessionCookie {
                name: c.name,
                value: Secret::new(c.value),
            })
            .collect())
    }

    fn audit(
        &self,
        caller: Caller,
        host: &str,
        started_ms: u64,
        started: Instant,
        outcome: &Result<Vec<SessionCookie>, SessionError>,
    ) {
        let Some(audit) = &self.audit else {
            return;
        };
        let (outcome, count) = match outcome {
            Ok(cookies) => (AuditOutcome::Completed, cookies.len()),
            Err(e) => (
                AuditOutcome::Failed {
                    code: match e {
                        SessionError::NotEnabled { .. } => ErrorCode::Transport,
                        SessionError::Failed(_) => ErrorCode::Failed,
                    },
                    message: e.to_string(),
                },
                0,
            ),
        };
        audit.record(&AuditRecord {
            ts: started_ms,
            caller,
            action: COOKIES_AUDIT_ACTION.into(),
            input: json!({ "host": host, "count": count }),
            outcome,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            effect: None,
            invocation_id: None,
        });
    }
}

impl BrowserSession for SyncedSession {
    fn check(&self, host: &str, what: DomainUse) -> Result<(), SessionError> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        let settings = self.bridge.config().get().settings_for_host(&host);
        let (enabled, message) = match what {
            DomainUse::Impersonate => (
                settings.impersonate,
                format!(
                    "impersonated requests are not enabled for {host}: enable them with \
                     `dispatch browser impersonate allow {host}`"
                ),
            ),
            DomainUse::Cookies => (
                settings.cookies,
                format!(
                    "browser cookies are not allowed for {host}: allow cookie sync with \
                     `dispatch browser cookies allow {host}` (or a parent domain)"
                ),
            ),
        };
        if enabled {
            Ok(())
        } else {
            Err(SessionError::NotEnabled { host, message })
        }
    }

    fn cookies(
        &self,
        url: &str,
        caller: &Caller,
    ) -> BoxFuture<'static, Result<Vec<SessionCookie>, SessionError>> {
        let this = self.clone();
        let caller = caller.clone();
        let url = url::Url::parse(url);
        async move {
            let url = url.map_err(|e| SessionError::Failed(format!("invalid URL: {e}")))?;
            let host = url
                .host_str()
                .unwrap_or_default()
                .trim_end_matches('.')
                .to_ascii_lowercase();
            let started_ms = now_ms();
            let started = Instant::now();
            let outcome = this.read(&url, &host).await;
            this.audit(caller, &host, started_ms, started, &outcome);
            outcome
        }
        .boxed()
    }
}

/// Whether a browser would send `cookie` to `url` (RFC 6265 §5.4): the
/// domain matches (a leading `.` marks a domain cookie, otherwise it is
/// host-only), the path matches, a `Secure` cookie only over https (or to
/// localhost, which Chrome treats as secure), and it hasn't expired.
fn applies(cookie: &Cookie, url: &url::Url, host: &str, now_secs: f64) -> bool {
    let domain = cookie.domain.to_ascii_lowercase();
    let domain_ok = match domain.strip_prefix('.') {
        Some(parent) => covers(parent, host),
        None => host == domain,
    };
    let secure_ok = !cookie.secure
        || url.scheme() == "https"
        || matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    let fresh = cookie.expires.is_none_or(|t| t > now_secs);
    domain_ok && secure_ok && fresh && path_matches(&cookie.path, url.path())
}

/// RFC 6265 §5.1.4 path-match.
fn path_matches(cookie_path: &str, request_path: &str) -> bool {
    let cookie_path = if cookie_path.is_empty() {
        "/"
    } else {
        cookie_path
    };
    request_path == cookie_path
        || (request_path.starts_with(cookie_path)
            && (cookie_path.ends_with('/') || request_path[cookie_path.len()..].starts_with('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, domain: &str, path: &str) -> Cookie {
        Cookie {
            name: name.into(),
            value: format!("{name}-value"),
            domain: domain.into(),
            path: path.into(),
            secure: false,
            http_only: false,
            same_site: None,
            expires: None,
        }
    }

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    #[test]
    fn domain_path_secure_and_expiry_rules() {
        let u = url("https://api.example.com/v1/users");
        let host = "api.example.com";
        assert!(applies(&cookie("a", ".example.com", "/"), &u, host, 0.0));
        assert!(applies(
            &cookie("a", "api.example.com", "/v1"),
            &u,
            host,
            0.0
        ));
        assert!(
            !applies(&cookie("a", "example.com", "/"), &u, host, 0.0),
            "host-only"
        );
        assert!(!applies(&cookie("a", ".other.com", "/"), &u, host, 0.0));
        assert!(!applies(&cookie("a", ".example.com", "/v2"), &u, host, 0.0));
        assert!(
            !applies(&cookie("a", ".example.com", "/v"), &u, host, 0.0),
            "not a segment"
        );

        let mut secure = cookie("s", ".example.com", "/");
        secure.secure = true;
        assert!(applies(&secure, &u, host, 0.0));
        assert!(!applies(
            &secure,
            &url("http://api.example.com/"),
            host,
            0.0
        ));

        let mut old = cookie("o", ".example.com", "/");
        old.expires = Some(100.0);
        assert!(applies(&old, &u, host, 99.0));
        assert!(!applies(&old, &u, host, 101.0));
    }
}
