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
//! - `ApprovalBroker`: answers the policy's `Ask`, according to the
//!   [`ApprovalMode`] (absent when disabled).
//! - `dispatcher_agent::AgentRuntime` (unless `.agent(false)`): the built-in
//!   agent's state, bound to the registry after it is built.
//!
//! # Approvals and audit (ARCHITECTURE.md §8b)
//!
//! The default policy is `InteractivePolicy` with the user's rules from
//! [`policy_file_path`]. Embedded hosts deny prompts at once
//! ([`ApprovalMode::NoResponder`]); the daemon waits for `approval.respond`
//! ([`ApprovalMode::Interactive`]) and records agent and MCP invocations
//! with [`FileAudit`].
//!
//! # Logging
//!
//! The host logs through `tracing`; binaries install a subscriber.

mod audit;
mod backend;
pub mod example;
mod host;
pub mod keychain;

pub use audit::{DEFAULT_AUDIT_MAX_BYTES, FileAudit, default_audit_path, state_dir};
pub use dispatcher_browser::{NativeHostSetup, install::Os as NativeHostOs};
pub use host::{
    ApprovalMode, Host, HostBuilder, HostError, SecretStoreChoice, TokioSpawner,
    known_workspaces_path, load_policy, policy_file_path,
};
pub use keychain::{KeychainSecretStore, default_secret_store, keychain_unavailable};
