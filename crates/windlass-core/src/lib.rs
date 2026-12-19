//! Windlass: the kernel shared by agent-ready local apps.
//!
//! What every such app needs, whatever it does: secret values and the
//! stores that hold them, a comment-preserving TOML writer and the
//! open-core [`Entitlements`](entitlements::Entitlements) seam. No UI, no network client, no async runtime (only `tokio::sync`).

pub mod entitlements;
pub mod secrets;
pub mod toml_merge;
