//! An environment's `[network]` table: parsing, round trips, and how
//! `prepare` renders and validates it into `PreparedRequest::network`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::Path;

use dispatcher_core::network::{ClientIdentity, ProxyConfig};
use dispatcher_core::{
    MemorySecretStore, Method, PrepareError, Request, Scope, SecretKey, SecretStore, Workspace,
    prepare,
};
use indexmap::IndexMap;

const WS_ID: &str = "0b9c3f9e-1d2a-4c55-9f3e-6a7b8c9d0e1f";

fn workspace(network: &str) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("environments")).unwrap();
    fs::write(
        root.join("dispatcher.toml"),
        format!("format = 1\nname = \"N\"\nid = \"{WS_ID}\"\ndefault_environment = \"work\"\n"),
    )
    .unwrap();
    fs::write(
        root.join("environments/work.toml"),
        format!(
            "name = \"Work\"\n\n[vars]\nproxy_host = \"proxy.corp.test\"\n\n\
             [secrets]\nproxy_password = {{}}\np12_password = {{}}\n\n[network]\n{network}"
        ),
    )
    .unwrap();
    let ws = Workspace::open(root).unwrap();
    (dir, ws)
}

fn secrets() -> MemorySecretStore {
    let store = MemorySecretStore::new();
    store
        .set(
            &SecretKey::new(WS_ID, "work", "proxy_password"),
            &"pr0xy-Secret".into(),
        )
        .unwrap();
    store
        .set(
            &SecretKey::new(WS_ID, "work", "p12_password"),
            &"p12-Secret".into(),
        )
        .unwrap();
    store
}

fn prepared(network: &str) -> Result<dispatcher_core::transport::PreparedRequest, PrepareError> {
    let (dir, ws) = workspace(network);
    let store = secrets();
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &store)
        .unwrap()
        .with_root(dir.path());
    let result = prepare(
        &Request::new("t", Method::get(), "https://api.corp.test/"),
        &scope,
    );
    drop(dir);
    result
}

#[test]
fn proxy_with_a_secret_password_and_no_proxy() {
    let p = prepared(
        "proxy = \"http://me:{{proxy_password}}@{{proxy_host}}:8080\"\n\
         no_proxy = [\"localhost\", \".internal.corp.test\"]\n",
    )
    .unwrap();
    let ProxyConfig::Url { url, no_proxy } = &p.network.proxy else {
        panic!("{:?}", p.network);
    };
    assert_eq!(url, "http://me:pr0xy-Secret@proxy.corp.test:8080");
    assert_eq!(no_proxy, &["localhost", ".internal.corp.test"]);
    // The password is masked like any secret, and Debug hides it.
    assert!(p.secret_values.contains(&"pr0xy-Secret".to_owned()));
    assert!(!format!("{p:?}").contains("pr0xy-Secret"));
}

#[test]
fn proxy_keywords_and_bare_host_port() {
    assert_eq!(
        prepared("proxy = \"none\"\n").unwrap().network.proxy,
        ProxyConfig::Off
    );
    assert_eq!(
        prepared("proxy = \"system\"\n").unwrap().network.proxy,
        ProxyConfig::System
    );
    let p = prepared("proxy = \"proxy.corp.test:3128\"\n").unwrap();
    assert_eq!(
        p.network.proxy,
        ProxyConfig::Url {
            url: "http://proxy.corp.test:3128".into(),
            no_proxy: vec![]
        }
    );
}

#[test]
fn a_plain_proxy_password_is_refused() {
    let err = prepared("proxy = \"http://me:hunter2@proxy.corp.test:8080\"\n").unwrap_err();
    let message = err.to_string();
    assert!(
        matches!(err, PrepareError::Network { ref field, .. } if field == "proxy"),
        "{err}"
    );
    assert!(message.contains("{{proxy_password}}"), "{message}");
    assert!(!message.contains("hunter2"), "{message}");
}

#[test]
fn invalid_combinations_are_explained() {
    for (network, field, words) in [
        ("proxy = \"socks5://p:1080\"\n", "proxy", "SOCKS"),
        ("no_proxy = [\"x\"]\n", "no_proxy", "NO_PROXY"),
        ("client_cert = \"c.pem\"\n", "client_key", "client_key"),
        ("client_key = \"k.pem\"\n", "client_cert", "client_cert"),
        (
            "client_cert = \"c.pem\"\nclient_key = \"k.pem\"\nclient_pkcs12 = \"c.p12\"\n",
            "client_pkcs12",
            "not both",
        ),
        (
            "client_pkcs12 = \"c.p12\"\nclient_pkcs12_password = \"plain\"\n",
            "client_pkcs12_password",
            "{{p12_password}}",
        ),
    ] {
        let err = prepared(network).unwrap_err();
        match &err {
            PrepareError::Network { field: f, reason } => {
                assert_eq!(f, field, "{network}: {err}");
                assert!(reason.contains(words), "{network}: {reason}");
            }
            other => panic!("{network}: {other}"),
        }
    }
}

#[test]
fn paths_are_relative_to_the_workspace() {
    let network = "ca_file = \"certs/root.pem\"\nclient_pkcs12 = \"/abs/me.p12\"\n\
                   client_pkcs12_password = \"{{p12_password}}\"\n";
    let (dir, ws) = workspace(network);
    let store = secrets();
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &store)
        .unwrap()
        .with_root(dir.path());
    let p = prepare(&Request::new("t", Method::get(), "https://x.test/"), &scope).unwrap();
    assert_eq!(
        p.network.ca_file.as_deref(),
        Some(dir.path().join("certs/root.pem").as_path())
    );
    let Some(ClientIdentity::Pkcs12 { file, password }) = &p.network.client_identity else {
        panic!("{:?}", p.network);
    };
    assert_eq!(file, Path::new("/abs/me.p12"));
    assert_eq!(password.as_ref().unwrap().expose(), "p12-Secret");
    assert!(p.secret_values.contains(&"p12-Secret".to_owned()));
    // Without a root, a relative path can't be resolved.
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &store).unwrap();
    let err = prepare(&Request::new("t", Method::get(), "https://x.test/"), &scope).unwrap_err();
    assert!(err.to_string().contains("relative"), "{err}");
}

#[test]
fn missing_variables_in_network_are_reported_with_the_rest() {
    let (dir, ws) = workspace("ca_file = \"{{certs}}/root.pem\"\n");
    let store = secrets();
    let scope = Scope::for_workspace(&ws, None, IndexMap::new(), &store)
        .unwrap()
        .with_root(dir.path());
    let err = prepare(&Request::new("t", Method::get(), "{{base}}/x"), &scope).unwrap_err();
    assert_eq!(
        err,
        PrepareError::MissingVariables(vec!["base".into(), "certs".into()])
    );
}

#[test]
fn the_network_table_round_trips() {
    let (dir, mut ws) = workspace("proxy = \"none\"\nca_file = \"root.pem\" # the corp CA\n");
    let env = ws.environment("work").unwrap().clone();
    assert_eq!(env.network.proxy.as_deref(), Some("none"));
    assert!(ws.diagnostics().is_empty(), "{:?}", ws.diagnostics());
    let before = fs::read_to_string(dir.path().join("environments/work.toml")).unwrap();
    ws.save_environment("work", &env).unwrap();
    let after = fs::read_to_string(dir.path().join("environments/work.toml")).unwrap();
    assert_eq!(before, after);
}

#[test]
fn no_environment_means_default_network() {
    let scope = Scope::from_vars(IndexMap::new());
    let p = prepare(&Request::new("t", Method::get(), "https://x.test/"), &scope).unwrap();
    assert!(p.network.is_default());
}
