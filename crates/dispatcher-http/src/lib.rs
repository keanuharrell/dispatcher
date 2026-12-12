//! HTTP transports for Dispatcher.
//!
//! - [`DirectTransport`] for [`SendMode::Direct`](dispatcher_core::model::SendMode), on reqwest;
//! - `ImpersonatedTransport` for `SendMode::Impersonated`, on wreq with
//!   wreq-util's browser profiles, behind the cargo feature `impersonate`.
//!
//! `settings.trace = true` sends a direct request through the trace path
//! instead (a fresh, hand-driven hyper connection per hop) to time DNS, TCP
//! and TLS; see the `trace` module.
//!
//! Both share one engine (redirects, timeouts, body cap, timing, error
//! masking). The host calls [`install`] while building the registry;
//! `request.send` then picks the transport from the [`Transports`] service
//! by mode.

mod diagnose;
mod direct;
mod engine;
#[cfg(feature = "impersonate")]
mod impersonate;
mod network;
mod tls;
mod trace;

use std::sync::Arc;

use dispatcher_core::transport::Transports;

pub use direct::{DEFAULT_USER_AGENT, DirectConfig, DirectTransport};
pub use engine::{DEFAULT_MAX_BODY_BYTES, MAX_REDIRECTS};
#[cfg(feature = "impersonate")]
pub use impersonate::{
    DEFAULT_PROFILE, ImpersonateConfig, ImpersonatedTransport, profile_name, profiles,
    resolve_profile,
};

/// Whether this build has the impersonated transport (the `impersonate`
/// feature).
pub const IMPERSONATE: bool = cfg!(feature = "impersonate");

/// What a `mode = "impersonated"` send fails with in a build without the
/// `impersonate` feature (ARCHITECTURE.md §6).
pub const IMPERSONATE_UNAVAILABLE: &str = "this build of Dispatcher was compiled without \
    impersonation; rebuild with --features impersonate";

/// Installs the default transports into `transports`, replacing any already
/// installed for their modes: [`DirectTransport`], and the impersonated one
/// when the `impersonate` feature is on (without it, impersonated sends fail
/// with [`IMPERSONATE_UNAVAILABLE`]).
pub fn install(transports: &Transports) {
    transports.install(Arc::new(DirectTransport::default()));
    #[cfg(feature = "impersonate")]
    transports.install(Arc::new(ImpersonatedTransport::default()));
    #[cfg(not(feature = "impersonate"))]
    transports.set_unavailable(
        dispatcher_core::model::SendMode::Impersonated,
        IMPERSONATE_UNAVAILABLE,
    );
}
