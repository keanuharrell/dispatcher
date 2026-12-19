//! The keychain store against `keyring_core::mock::Store`. Nothing here
//! touches the real OS keychain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use keyring_core::{CredentialStore, Entry, Error as KeyringError, mock};
use windlass_core::secrets::{MemorySecretStore, Secret, SecretError, SecretKey, SecretStore};
use windlass_keychain::{KeychainSecretStore, secret_chain};

fn mock_store() -> Arc<CredentialStore> {
    mock::Store::new().unwrap()
}

fn key() -> SecretKey {
    SecretKey::new("ws-1", "connections", "token")
}

#[test]
fn round_trip_and_contains() {
    let store = KeychainSecretStore::with_store("notes", mock_store());
    assert!(store.is_writable());
    assert_eq!(store.kind(), "keychain");
    assert_eq!(store.get(&key()).unwrap(), None);
    assert!(!store.contains(&key()).unwrap());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
    assert!(store.contains(&key()).unwrap());
    store.delete(&key()).unwrap();
    store.delete(&key()).unwrap();
    assert_eq!(store.get(&key()).unwrap(), None);
}

#[test]
fn entries_are_filed_under_the_products_service() {
    let backing = mock_store();
    let store = KeychainSecretStore::with_store("notes", Arc::clone(&backing));
    assert_eq!(store.service(), "notes");
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    let entry = Entry::new_in_store(&backing, "notes:ws-1", "connections/token").unwrap();
    assert_eq!(entry.get_password().unwrap(), "s3cret");
    // Another product's items are not ours.
    let other = KeychainSecretStore::with_store("other", backing);
    assert_eq!(other.get(&key()).unwrap(), None);
}

#[test]
fn backend_errors_never_carry_the_value() {
    let backing = mock_store();
    let store = KeychainSecretStore::with_store("notes", Arc::clone(&backing));
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    let entry = Entry::new_in_store(&backing, "notes:ws-1", "connections/token").unwrap();
    let cred: &mock::Cred = entry.as_any().downcast_ref().unwrap();
    cred.set_error(KeyringError::BadEncoding(b"s3cret".to_vec()));
    match store.get(&key()) {
        Err(SecretError::Backend(message)) => assert!(!message.contains("s3cret"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(!format!("{store:?}").contains("s3cret"));
}

#[test]
fn chain_falls_back_to_the_env_store() {
    let env: Arc<dyn SecretStore> = Arc::new(
        MemorySecretStore::new().with(SecretKey::new("ws-1", "connections", "other"), "e"),
    );
    let keychain = KeychainSecretStore::with_store("notes", mock_store());
    keychain.set(&key(), &Secret::new("k")).unwrap();
    let chain = secret_chain(Ok(keychain), Arc::clone(&env), "NOTES_SECRET_");
    assert_eq!(chain.get(&key()).unwrap().unwrap().expose(), "k");
    assert_eq!(
        chain
            .get(&SecretKey::new("ws-1", "connections", "other"))
            .unwrap()
            .unwrap()
            .expose(),
        "e"
    );
    let unavailable = Err(SecretError::Backend("no Secret Service".into()));
    let env_only = secret_chain(unavailable, env, "NOTES_SECRET_");
    assert_eq!(env_only.0.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn works_inside_a_multi_thread_runtime() {
    let store = KeychainSecretStore::with_store("notes", mock_store());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
}

#[tokio::test]
async fn works_inside_a_current_thread_runtime() {
    let store = KeychainSecretStore::with_store("notes", mock_store());
    store.set(&key(), &Secret::new("s3cret")).unwrap();
    assert_eq!(store.get(&key()).unwrap().unwrap().expose(), "s3cret");
}
