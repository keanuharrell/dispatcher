//! [`ImpersonatedTransport`]: requests whose TLS handshake, HTTP/2 settings
//! and default headers look like a real browser's, on `wreq` with
//! `wreq-util`'s emulation profiles (ARCHITECTURE.md §6).
//!
//! Redirects, timeouts, the body cap and timing are the shared
//! [`engine`](crate::engine)'s, exactly as for the direct transport. The
//! differences are the client and the default headers: the profile brings
//! its own `User-Agent`, `Accept`, `sec-ch-ua`, ... and the request's headers
//! replace any of them by name.
//!
//! # Profiles
//!
//! Every `wreq-util` profile is accepted by its name (`chrome_149`,
//! `firefox_151`, `safari_26.4`, `okhttp_5`, ...), plus one alias per family
//! (`chrome`, `edge`, `firefox`, `opera`, `safari`, `okhttp`) for its newest
//! desktop version. A request without a profile uses [`DEFAULT_PROFILE`].

use std::collections::HashMap;
use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;
use dispatcher_core::action::CancellationToken;
use dispatcher_core::model::SendMode;
use dispatcher_core::transport::{
    PreparedRequest, Transport, TransportError, TransportErrorKind, TransportProfile,
    TransportResponse,
};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{FutureExt, StreamExt};
use http::header::HeaderMap;
use http::{StatusCode, Version};
use wreq_util::Profile;

use crate::engine::{self, DEFAULT_MAX_BODY_BYTES, Engine, Hop, HopResponse, error_chain};

/// The profile of a request that names none: the newest Chrome.
pub const DEFAULT_PROFILE: &str = "chrome";

/// Profile families with an alias for their newest desktop version.
const FAMILIES: &[&str] = &["chrome", "edge", "firefox", "opera", "safari", "okhttp"];

/// Settings for [`ImpersonatedTransport`].
#[derive(Debug, Clone)]
pub struct ImpersonateConfig {
    /// Largest decoded response body accepted, in bytes.
    pub max_body_bytes: u64,
}

impl Default for ImpersonateConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

/// Sends [`SendMode::Impersonated`] requests. One pooled `wreq` client per
/// profile, built on first use.
///
/// Cloning is cheap and shares the clients.
#[derive(Clone)]
pub struct ImpersonatedTransport {
    /// `Err` holds the message of a client build failure.
    clients: Arc<Mutex<HashMap<Profile, Result<wreq::Client, String>>>>,
    max_body_bytes: u64,
}

impl fmt::Debug for ImpersonatedTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let profiles: Vec<String> = self
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .map(|p| profile_name(*p))
            .collect();
        f.debug_struct("ImpersonatedTransport")
            .field("clients", &profiles)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

impl Default for ImpersonatedTransport {
    fn default() -> Self {
        Self::new(ImpersonateConfig::default())
    }
}

impl ImpersonatedTransport {
    pub fn new(config: ImpersonateConfig) -> Self {
        Self {
            clients: Arc::new(Mutex::new(HashMap::new())),
            max_body_bytes: config.max_body_bytes,
        }
    }

    /// The client for `profile`, built on first use.
    fn client(&self, profile: Profile) -> Result<wreq::Client, TransportError> {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        clients
            .entry(profile)
            .or_insert_with(|| {
                wreq::Client::builder()
                    .emulation(profile)
                    // Redirects are followed by the engine so hops are
                    // recorded per request. No cookie store: cookies are
                    // sent only when the request carries them.
                    .redirect(wreq::redirect::Policy::none())
                    .build()
                    .map_err(|e| format!("cannot build the impersonating HTTP client: {e}"))
            })
            .clone()
            .map_err(|m| TransportError::new(TransportErrorKind::Other, m))
    }
}

/// The `wreq-util` name of a profile, e.g. `chrome_149`.
pub fn profile_name(profile: Profile) -> String {
    serde_json::to_value(profile)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{profile:?}"))
}

/// The newest desktop profile of `family`: the last one named
/// `<family>_<digit>...` (which leaves out `safari_ios_*`,
/// `firefox_private_*`, ...). Profiles are listed oldest first.
fn newest(family: &str) -> Option<Profile> {
    Profile::VARIANTS.iter().copied().rev().find(|p| {
        profile_name(*p)
            .strip_prefix(family)
            .and_then(|rest| rest.strip_prefix('_'))
            .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Every accepted profile name: the family aliases first, then each
/// `wreq-util` profile.
pub fn profiles() -> Vec<TransportProfile> {
    let aliases = FAMILIES.iter().filter_map(|family| {
        newest(family).map(|p| TransportProfile {
            name: (*family).to_owned(),
            alias_of: Some(profile_name(p)),
        })
    });
    let all = Profile::VARIANTS.iter().map(|p| TransportProfile {
        name: profile_name(*p),
        alias_of: None,
    });
    aliases.chain(all).collect()
}

/// Resolves a profile name (case-insensitive; `-` may stand for `_`) or a
/// family alias.
pub fn resolve_profile(name: &str) -> Result<Profile, TransportError> {
    let wanted = name.trim().to_ascii_lowercase().replace('-', "_");
    if FAMILIES.contains(&wanted.as_str())
        && let Some(p) = newest(&wanted)
    {
        return Ok(p);
    }
    Profile::VARIANTS
        .iter()
        .copied()
        .find(|p| profile_name(*p) == wanted)
        .ok_or_else(|| {
            TransportError::new(
                TransportErrorKind::InvalidRequest,
                format!(
                    "unknown impersonation profile {name:?}: use one of {} or a versioned name \
                     such as chrome_149 (`dispatch actions call transport.list` lists them all)",
                    FAMILIES.join(", ")
                ),
            )
        })
}

impl Transport for ImpersonatedTransport {
    fn mode(&self) -> SendMode {
        SendMode::Impersonated
    }

    fn default_profile(&self) -> Option<String> {
        Some(DEFAULT_PROFILE.to_owned())
    }

    fn profiles(&self) -> Vec<TransportProfile> {
        profiles()
    }

    fn send(
        &self,
        request: PreparedRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'static, Result<TransportResponse, TransportError>> {
        let this = self.clone();
        let work = {
            let request = request.clone();
            async move {
                let profile =
                    resolve_profile(request.profile.as_deref().unwrap_or(DEFAULT_PROFILE))?;
                let client = this.client(profile)?;
                // No User-Agent of ours: the profile brings the browser's.
                engine::execute(&WreqEngine(client), request, None, this.max_body_bytes).await
            }
            .boxed()
        };
        engine::guarded(&request, cancel, work)
    }
}

/// One hop with wreq.
struct WreqEngine(wreq::Client);

impl Engine for WreqEngine {
    type Response = wreq::Response;

    async fn send_hop(&self, hop: Hop<'_>) -> Result<wreq::Response, TransportError> {
        let mut builder = self
            .0
            .request(hop.method.clone(), hop.url.as_str())
            .headers(hop.headers.clone());
        if let Some(body) = hop.body {
            builder = builder.body(body.clone());
        }
        if let Some(timeout) = hop.timeout {
            builder = builder.timeout(timeout);
        }
        builder.send().await.map_err(|e| map_error(&e))
    }
}

impl HopResponse for wreq::Response {
    fn status(&self) -> StatusCode {
        self.status()
    }

    fn version(&self) -> Version {
        self.version()
    }

    fn headers(&self) -> &HeaderMap {
        self.headers()
    }

    fn url(&self) -> String {
        self.uri().to_string()
    }

    fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote_addr()
    }

    fn content_length(&self) -> Option<u64> {
        self.content_length()
    }

    fn into_chunks(self) -> BoxStream<'static, Result<Bytes, TransportError>> {
        self.bytes_stream()
            .map(|chunk| chunk.map_err(|e| map_error(&e)))
            .boxed()
    }
}

/// Maps a wreq error to a transport error kind, in the same order as the
/// direct transport: a TLS or DNS failure is also a connect error, and a
/// timeout can wrap anything.
fn map_error(e: &wreq::Error) -> TransportError {
    let kind = if e.is_timeout() {
        TransportErrorKind::Timeout
    } else if e.is_builder() {
        TransportErrorKind::InvalidRequest
    } else if e.is_dns() {
        TransportErrorKind::Dns
    } else if e.is_tls() || is_tls(e) {
        TransportErrorKind::Tls
    } else if e.is_connect() {
        TransportErrorKind::Connect
    } else if e.is_redirect() {
        TransportErrorKind::TooManyRedirects
    } else {
        TransportErrorKind::Other
    };
    TransportError::new(kind, error_chain(e))
}

/// Whether a BoringSSL error is in the source chain (handshake failures
/// come as connect errors wrapping one). As a fallback, the innermost
/// message is matched like the direct transport's.
fn is_tls(e: &wreq::Error) -> bool {
    let mut innermost = None;
    for err in engine::causes(e).skip(1) {
        if err.is::<btls::ssl::Error>()
            || err.is::<btls::error::ErrorStack>()
            || err.is::<btls::x509::X509VerifyError>()
        {
            return true;
        }
        innermost = Some(err);
    }
    innermost.is_some_and(|err| engine::mentions_tls(&err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_resolve_to_the_newest_desktop_profile() {
        let all = profiles();
        let alias = |name: &str| {
            all.iter()
                .find(|p| p.name == name)
                .and_then(|p| p.alias_of.clone())
                .unwrap_or_default()
        };
        assert!(
            alias("chrome").starts_with("chrome_"),
            "{}",
            alias("chrome")
        );
        assert!(
            alias("safari").starts_with("safari_2"),
            "{}",
            alias("safari")
        );
        assert!(alias("firefox").starts_with("firefox_1"));
        for family in FAMILIES {
            assert!(!alias(family).is_empty(), "{family}");
        }
        // Versioned names are listed too, and every name resolves.
        assert!(all.iter().any(|p| p.name == "chrome_149"));
        for p in &all {
            assert!(resolve_profile(&p.name).is_ok(), "{}", p.name);
        }
    }

    #[test]
    fn names_are_forgiving_but_unknown_ones_fail() {
        assert_eq!(resolve_profile("Chrome-149").ok(), Some(Profile::Chrome149));
        assert_eq!(
            resolve_profile("safari_26.4").ok(),
            Some(Profile::Safari26_4)
        );
        let err = resolve_profile("netscape").unwrap_err();
        assert_eq!(err.kind, TransportErrorKind::InvalidRequest);
        assert!(err.message.contains("chrome"), "{err}");
    }
}
