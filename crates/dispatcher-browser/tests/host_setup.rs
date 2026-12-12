//! `browser.host.*` through a registry: install, status, repair and
//! uninstall into a temp home; agents are refused.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use dispatcher_browser::install::{Browser, Os};
use dispatcher_browser::{BrowserOptions, BrowserPolicy, NativeHostSetup};
use dispatcher_core::action::{AllowAll, Caller, ErrorCode, Invocation, Registry};
use serde_json::{Value, json};

struct Fixture {
    registry: Arc<Registry>,
    dir: tempfile::TempDir,
}

fn fixture(with_exe: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("bin/dispatch");
    std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
    std::fs::write(&exe, "#!/bin/sh\n").unwrap();
    let mut builder = Registry::builder();
    dispatcher_core::actions::register(&mut builder).unwrap();
    let bridge = dispatcher_browser::register(
        &mut builder,
        BrowserOptions {
            config_path: Some(dir.path().join("browser.toml")),
            audit: None,
            native_host: NativeHostSetup {
                home: Some(dir.path().join("home")),
                os: Some(Os::MacOs),
                wrapper: Some(dir.path().join("data/native-host")),
                dispatch_exe: with_exe.then_some(exe),
                daemon_socket: Some(dir.path().join("daemon.sock")),
            },
            agent_browsing: Some(false),
        },
    )
    .unwrap();
    let registry = builder
        .policy(BrowserPolicy::new(Arc::new(AllowAll), bridge))
        .build();
    Fixture { registry, dir }
}

impl Fixture {
    async fn call(&self, caller: Caller, action: &str, input: Value) -> Result<Value, ErrorCode> {
        self.registry
            .invoke(Invocation::new(action, input, caller))
            .await
            .map_err(|e| e.code)
    }
}

fn ui() -> Caller {
    Caller::Ui {
        client: "app".into(),
    }
}

#[tokio::test]
async fn install_status_uninstall() {
    let fx = fixture(true);
    let home = fx.dir.path().join("home");
    std::fs::create_dir_all(Browser::Chrome.profile_dir(&home, Os::MacOs)).unwrap();

    let status = fx
        .call(ui(), "browser.host.status", json!({}))
        .await
        .unwrap();
    assert_eq!(status["can_install"], true);
    assert_eq!(status["browsers"][0]["browser"], "chrome");
    assert_eq!(status["browsers"][0]["detected"], true);
    assert_eq!(status["browsers"][0]["installed"], false);

    // Default: every detected browser.
    let out = fx
        .call(ui(), "browser.host.install", json!({}))
        .await
        .unwrap();
    assert_eq!(out["browsers"], json!(["chrome"]));
    assert_eq!(out["status"]["browsers"][0]["installed"], true);
    assert_eq!(out["status"]["browsers"][0]["needs_repair"], false);
    assert!(Browser::Chrome.manifest_path(&home, Os::MacOs).is_file());

    let out = fx
        .call(
            ui(),
            "browser.host.install",
            json!({ "browsers": ["edge"] }),
        )
        .await
        .unwrap();
    assert_eq!(out["browsers"], json!(["edge"]));

    let out = fx
        .call(
            ui(),
            "browser.host.uninstall",
            json!({ "browsers": ["chrome"] }),
        )
        .await
        .unwrap();
    assert_eq!(out["removed"].as_array().unwrap().len(), 1);
    assert_eq!(
        out["status"]["wrapper_installed"], true,
        "edge still uses it"
    );

    let out = fx
        .call(ui(), "browser.host.uninstall", json!({}))
        .await
        .unwrap();
    assert_eq!(out["status"]["wrapper_installed"], false);

    assert_eq!(
        fx.call(
            ui(),
            "browser.host.install",
            json!({ "browsers": ["safari"] })
        )
        .await
        .unwrap_err(),
        ErrorCode::InvalidInput
    );
}

#[tokio::test]
async fn agents_cannot_install_and_unknown_exe_is_unsupported() {
    let fx = fixture(true);
    let agent = Caller::Agent {
        session: "s".into(),
    };
    assert_eq!(
        fx.call(agent.clone(), "browser.host.install", json!({}))
            .await
            .unwrap_err(),
        ErrorCode::Denied
    );
    assert_eq!(
        fx.call(agent.clone(), "browser.host.uninstall", json!({}))
            .await
            .unwrap_err(),
        ErrorCode::Denied
    );
    // Reading the status is fine.
    fx.call(agent, "browser.host.status", json!({}))
        .await
        .unwrap();

    let fx = fixture(false);
    assert_eq!(
        fx.call(ui(), "browser.host.install", json!({}))
            .await
            .unwrap_err(),
        ErrorCode::Unsupported
    );
}

/// Agent browsing is parked (ARCHITECTURE.md §14): its actions exist only
/// when browser.toml (or the option) turns it on.
#[test]
fn agent_browsing_actions_need_the_flag() {
    let ids = |options: BrowserOptions| {
        let mut builder = Registry::builder();
        dispatcher_browser::register(&mut builder, options).unwrap();
        let registry = builder.build();
        registry
            .specs()
            .into_iter()
            .map(|s| s.id.to_string())
            .collect::<Vec<_>>()
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("browser.toml");
    let options = |agent_browsing| BrowserOptions {
        config_path: Some(config.clone()),
        audit: None,
        native_host: NativeHostSetup::default(),
        agent_browsing,
    };

    let off = ids(options(Some(false)));
    assert!(off.iter().any(|id| id == "browser.capture.start"));
    assert!(off.iter().any(|id| id == "browser.page_auth.revoke"));
    for id in dispatcher_browser::AGENT_BROWSING_ACTIONS {
        assert!(!off.iter().any(|x| x == id), "{id} registered while off");
    }

    // `None` reads browser.toml.
    std::fs::write(&config, "agent_browsing = true\n").unwrap();
    for on in [ids(options(None)), ids(options(Some(true)))] {
        for id in dispatcher_browser::AGENT_BROWSING_ACTIONS {
            assert!(on.iter().any(|x| x == id), "{id} missing while on");
        }
    }
}
