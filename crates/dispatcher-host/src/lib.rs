//! Composition root: assembles core and first-party modules into a `Host`.

pub mod keychain;

pub use keychain::{KeychainSecretStore, default_secret_store};
