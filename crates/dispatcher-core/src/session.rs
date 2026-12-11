//! [`BrowserSession`]: what `request.send` may take from the user's browser
//! setup (ARCHITECTURE.md §6, §8c, §9).
//!
//! - **Per-domain enablement.** Impersonated sends need the user's explicit
//!   consent for the URL's domain (`impersonate = true` in `browser.toml`).
//! - **Synced cookies.** A request with `cookies = "browser"` gets the
//!   cookies the extension synced for the URL's domain, only where the user
//!   allowed cookie sync.
//!
//! Core only defines the trait. `dispatcher-browser` implements it over
//! `browser.toml` and the keychain-backed jar, and the host installs it as
//! the registry service `Arc<dyn BrowserSession>`. Without it, impersonated
//! sends and browser cookies are refused.

use std::fmt;

use futures::future::BoxFuture;

use crate::action::Caller;
use crate::secrets::Secret;

/// Something a domain must be enabled for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DomainUse {
    /// `mode = "impersonated"`.
    Impersonate,
    /// `cookies = "browser"`.
    Cookies,
}

/// One cookie for a request. The value is a [`Secret`]: it never shows in
/// `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct SessionCookie {
    pub name: String,
    pub value: Secret,
}

impl fmt::Debug for SessionCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionCookie")
            .field("name", &self.name)
            .field("value", &self.value)
            .finish()
    }
}

/// Why a [`BrowserSession`] refused or failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    /// The user didn't enable this use for the domain. The message says how
    /// to.
    #[error("{message}")]
    NotEnabled {
        /// The URL's host.
        host: String,
        message: String,
    },
    /// The jar could not be read (keychain error, corrupt entry). Never
    /// contains cookie values.
    #[error("{0}")]
    Failed(String),
}

/// The user's browser-related consent and synced cookies, as `request.send`
/// needs them.
pub trait BrowserSession: Send + Sync + 'static {
    /// `Ok` when the user enabled `what` for `host` (or a parent domain).
    fn check(&self, host: &str, what: DomainUse) -> Result<(), SessionError>;

    /// The cookies to send to `url`, from the synced jar of every domain
    /// with cookie consent covering its host, filtered by domain, path,
    /// `Secure` and expiry. `NotEnabled` when no such domain exists. An
    /// implementation records the use for `caller` in its audit trail.
    fn cookies(
        &self,
        url: &str,
        caller: &Caller,
    ) -> BoxFuture<'static, Result<Vec<SessionCookie>, SessionError>>;
}

/// The `Cookie` header value for `cookies`: `a=1; b=2`.
pub fn cookie_header(cookies: &[SessionCookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value.expose()))
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_values_and_header_joins() {
        let cookies = vec![
            SessionCookie {
                name: "sid".into(),
                value: Secret::new("s3cret".to_owned()),
            },
            SessionCookie {
                name: "theme".into(),
                value: Secret::new("dark".to_owned()),
            },
        ];
        assert!(!format!("{cookies:?}").contains("s3cret"));
        assert_eq!(cookie_header(&cookies), "sid=s3cret; theme=dark");
    }
}
