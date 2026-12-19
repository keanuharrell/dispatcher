//! The keychain store against `keyring_core::mock::Store`. Nothing here
//! touches the real OS keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use dispatcher_core::secrets::{EnvSecretStore, Secret, SecretError, SecretKey, SecretStore};
use dispatcher_host::KeychainSecretStore;
use dispatcher_host::keychain::secret_chain;
use keyring_core::{CredentialStore, Entry, Error as KeyringError, mock};

fn mock_store() -> Arc<CredentialStore> {
    mock::Store::new().unwrap()
}

fn key() -> SecretKey {
    SecretKey::new("ws-1", "dev", "token")
}

#[test]
fn round_trip() {
    let store = KeychainSecretStore::with_store(mock_store());
    assert!(store.is_writable());
    assert_eq!(store.get(&key()).unwrap(), None, "missing maps to None");

    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");

    store.set(&key(), &Secret::new("rotated")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "rotated");

    store.delete(&key()).unwrap();
    assert_eq!(store.get(&key()).unwrap(), None);
    store.delete(&key()).unwrap();
}

#[test]
fn uses_service_and_account_from_the_key() {
    let backing = mock_store();
    let store = KeychainSecretStore::with_store(Arc::clone(&backing));
    store.set(&key(), &Secret::new("s3cret")).unwrap();

    let entry = Entry::new_in_store(&backing, "dispatcher:ws-1", "dev/token").unwrap();
    assert_eq!(entry.get_password().unwrap(), "s3cret");
    let other = Entry::new_in_store(&backing, "dispatcher:ws-1", "prod/token").unwrap();
    assert!(matches!(other.get_password(), Err(KeyringError::NoEntry)));
}

#[test]
fn backend_errors_map_to_secret_errors() {
    let backing = mock_store();
    let store = KeychainSecretStore::with_store(Arc::clone(&backing));
    store.set(&key(), &Secret::new("s3cret")).unwrap();

    let entry = Entry::new_in_store(&backing, "dispatcher:ws-1", "dev/token").unwrap();
    let cred: &mock::Cred = entry.as_any().downcast_ref().unwrap();
    cred.set_error(KeyringError::BadEncoding(b"s3cret".to_vec()));
    match store.get(&key()) {
        Err(SecretError::Backend(message)) => {
            assert!(!message.contains("s3cret"), "{message}");
            assert!(!message.contains("115"), "no raw bytes: {message}");
        }
        other => panic!("{other:?}"),
    }
    // The mock error is one-shot.
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
}

#[test]
fn debug_does_not_show_values() {
    let store = KeychainSecretStore::with_store(mock_store());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    let debug = format!("{store:?}");
    assert!(debug.contains("Mock store"), "{debug}");
    assert!(!debug.contains("s3cret"), "{debug}");
}

#[test]
fn chain_prefers_the_keychain_then_env() {
    let env = EnvSecretStore::from_vars([
        ("DISPATCHER_SECRET_TOKEN", "from-env"),
        ("DISPATCHER_SECRET_OTHER", "env-only"),
    ]);
    let keychain = KeychainSecretStore::with_store(mock_store());
    keychain.set(&key(), &Secret::new("from-keychain")).unwrap();

    let chain = secret_chain(Ok(keychain), env);
    assert_eq!(
        chain.get(&key()).unwrap().unwrap().expose(),
        "from-keychain"
    );
    let other = SecretKey::new("ws-1", "dev", "other");
    assert_eq!(chain.get(&other).unwrap().unwrap().expose(), "env-only");
    // Writes go to the keychain.
    chain.set(&other, &Secret::new("saved")).unwrap();
    assert_eq!(chain.get(&other).unwrap().unwrap().expose(), "saved");
}

#[test]
fn falls_back_to_env_when_the_keychain_fails_to_open() {
    let env = EnvSecretStore::from_vars([("DISPATCHER_SECRET_TOKEN", "from-env")]);
    let unavailable = Err(SecretError::Backend(
        "cannot open the OS keychain: no Secret Service".into(),
    ));

    let chain = secret_chain(unavailable, env);
    assert_eq!(chain.get(&key()).unwrap().unwrap().expose(), "from-env");
    assert_eq!(
        chain
            .get(&SecretKey::new("ws-1", "dev", "missing"))
            .unwrap(),
        None
    );
    // Env vars are read-only, so saving fails cleanly instead of panicking.
    assert!(!chain.is_writable());
    assert_eq!(
        chain.set(&key(), &Secret::new("x")),
        Err(SecretError::NoWritableStore)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn works_inside_a_multi_thread_runtime() {
    let store = KeychainSecretStore::with_store(mock_store());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
}

#[tokio::test]
async fn works_inside_a_current_thread_runtime() {
    let store = KeychainSecretStore::with_store(mock_store());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
}

#[test]
fn contains_reports_presence() {
    let store = KeychainSecretStore::with_store(mock_store());
    assert!(!store.contains(&key()).unwrap());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert!(store.contains(&key()).unwrap());
    store.delete(&key()).unwrap();
    assert!(!store.contains(&key()).unwrap());
}

/// Pins Dispatcher's keychain item names and secret variable names: items
/// saved by earlier releases must still be found (workspace secrets, MCP
/// secrets, agent credentials, browser cookies).
#[test]
fn item_and_variable_names_are_pinned() {
    let backing = mock_store();
    let store = KeychainSecretStore::with_store(Arc::clone(&backing));
    let cases = [
        (
            SecretKey::new("6f1c2b9e", "dev", "api-key"),
            "dispatcher:6f1c2b9e",
            "dev/api-key",
        ),
        (
            windlass_mcp::client::secret_key("github_token"),
            "dispatcher:mcp",
            "secrets/github_token",
        ),
        (
            SecretKey::new("providers", "api-key", "anthropic"),
            "dispatcher:providers",
            "api-key/anthropic",
        ),
        (
            dispatcher_browser::cookie_key("example.com"),
            "dispatcher:browser",
            "cookies/example.com",
        ),
    ];
    for (key, service, account) in cases {
        store.set(&key, &Secret::new("v")).unwrap();
        let entry = Entry::new_in_store(&backing, service, account).unwrap();
        assert_eq!(entry.get_password().unwrap(), "v", "{service} {account}");
    }

    assert_eq!(
        EnvSecretStore::var_name("api-key.v2"),
        "DISPATCHER_SECRET_API_KEY_V2"
    );
    assert_eq!(EnvSecretStore::PREFIX, "DISPATCHER_SECRET_");
    assert_eq!(
        windlass_mcp::client::config::secret_var_name(&dispatcher_protocol::DISPATCHER, "gh-token"),
        "DISPATCHER_SECRET_GH_TOKEN"
    );
}
