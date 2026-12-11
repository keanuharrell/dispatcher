//! HTTP transports for Dispatcher.
//!
//! M1 ships [`DirectTransport`] for [`SendMode::Direct`](dispatcher_core::model::SendMode).
//! The host calls [`install`] while building the registry; `request.send`
//! then picks the transport from the [`Transports`] service by mode.

mod direct;

use std::sync::Arc;

use dispatcher_core::transport::Transports;

pub use direct::{
    DEFAULT_MAX_BODY_BYTES, DEFAULT_USER_AGENT, DirectConfig, DirectTransport, MAX_REDIRECTS,
};

/// Installs the default [`DirectTransport`] into `transports`, replacing any
/// transport already installed for `SendMode::Direct`.
pub fn install(transports: &Transports) {
    transports.install(Arc::new(DirectTransport::default()));
}
