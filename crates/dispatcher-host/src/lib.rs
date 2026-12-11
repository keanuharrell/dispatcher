//! Composition root: assembles core and first-party modules into a [`Host`].
//!
//! A [`Host`] is the registry with every first-party module, the secret
//! store and a tokio runtime (ARCHITECTURE.md §2, §2b, §3). The daemon wraps
//! one, and so do the CLI and the app in embedded mode:
//!
//! ```no_run
//! use dispatcher_core::action::{Caller, Invocation};
//! use dispatcher_host::Host;
//! use serde_json::json;
//!
//! let host = Host::builder().memory_secrets().build()?;
//! let caller = Caller::Cli { client: "example".into() };
//! let open = Invocation::new("workspace.open", json!({ "path": "." }), caller);
//! // Any executor can await this; here, a plain thread.
//! let summary = futures::executor::block_on(host.invoke(open))?;
//! # Ok::<_, Box<dyn std::error::Error>>(())
//! ```
//!
//! # Services
//!
//! Besides the core services, the host inserts:
//! - `Arc<dyn SecretStore>`: the secret store, fetched by handlers with
//!   `cx.service::<Arc<dyn SecretStore>>()`.
//! - `Arc<dyn Entitlements>`: the entitlement source (open source:
//!   `AllFeatures`).
//!
//! # Logging
//!
//! The host logs through `tracing`; binaries install a subscriber.

mod backend;
mod host;
pub mod keychain;

pub use host::{Host, HostBuilder, HostError, SecretStoreChoice, TokioSpawner};
pub use keychain::{KeychainSecretStore, default_secret_store};
