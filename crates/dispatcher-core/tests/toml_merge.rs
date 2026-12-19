//! `toml_merge` against Dispatcher's own model types: which keys each
//! workspace file knows.

use dispatcher_core::model::{Environment, Manifest, Request};
use dispatcher_core::toml_merge::{KnownKeys, unknown_keys};

#[test]
fn known_keys_of_request() {
    let known = KnownKeys::of::<Request>();
    for key in ["name", "method", "url", "mode", "query", "headers", "body"] {
        assert!(known.knows(key), "{key}");
    }
    assert!(!known.knows("tags"));
    let headers = known.child("headers");
    assert!(headers.knows("enabled"));
    assert!(!headers.knows("note"));
    // The body's keys are the union of every variant's.
    let body = known.child("body");
    for key in ["type", "content", "content_type", "fields"] {
        assert!(body.knows(key), "{key}");
    }
    assert!(body.child("fields").knows("value"));
    assert!(known.child("settings").knows("timeout_ms"));
    assert!(!known.child("settings").knows("retries"));
}

#[test]
fn known_keys_of_maps() {
    let manifest = KnownKeys::of::<Manifest>();
    assert!(manifest.child("vars").knows("anything"));
    let env = KnownKeys::of::<Environment>();
    let secret = env.child("secrets").child("token");
    assert!(secret.knows("description"));
    assert!(!secret.knows("rotate_every"));
}

#[test]
fn unknown_keys_are_listed_with_offsets() {
    let src = "name = \"x\"\nmethod = \"GET\"\nurl = \"/\"\ntags = [1]\n\n\
               [[headers]]\nname = \"a\"\nvalue = \"b\"\nnote = \"n\"\n\n\
               [extra]\nk = 1\n";
    let found = unknown_keys(src, &KnownKeys::of::<Request>());
    let paths: Vec<&str> = found.iter().map(|k| k.path.as_str()).collect();
    assert_eq!(paths, ["tags", "headers[0].note", "extra"]);
    assert_eq!(found[0].offset, src.find("tags"));
}
