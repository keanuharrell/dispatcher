//! Settings window tests against an embedded host (memory secrets, no HTTP,
//! browser config and native-host paths in a temp dir) and a fake
//! `dispatch` script for the daemon and MCP snippets.

use std::{path::Path, sync::Arc, time::Duration};

use dispatcher_agent::{AgentOptions, EnvLookup};
use dispatcher_core::action::{Caller, InteractivePolicy, Invocation, RegistryError};
use dispatcher_host::{ApprovalMode, Host, NativeHostOs, NativeHostSetup};
use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::json;

use super::*;

/// A `dispatch` stand-in: `daemon status --json|start|stop|restart` over a
/// state file, and `mcp config` printing a snippet with a token. While a
/// `hold-<client>` file exists in `dir`, that client's snippet waits.
fn fake_dispatch(dir: &Path, running: bool) -> PathBuf {
    let state = dir.join("daemon-running");
    if running {
        std::fs::write(&state, "0").unwrap();
    }
    let script = format!(
        r#"#!/bin/sh
state='{state}'
if [ "$1" = "--socket" ]; then shift 2; fi
case "$1 $2" in
  "daemon status")
    if [ -f "$state" ]; then
      echo '{{"running":true,"server":{{"name":"dispatcher","version":"0.1.0","pid":4242,"build_id":"old","exe":"/opt/dispatch"}},"uptime_ms":65000,"clients":1,"open_workspaces":0,"jobs_running":'"$(cat "$state")"',"socket":"/tmp/d.sock","log":"/tmp/d.log","cli":{{"version":"0.1.0","build_id":"new","freshness":"outdated"}}}}'
      exit 0
    fi
    echo '{{"running":false,"socket":"/tmp/d.sock","log":"/tmp/d.log","cli":{{"version":"0.1.0","build_id":"new"}}}}'
    exit 3;;
  "daemon start") echo 0 > "$state"; echo "started daemon (pid 4242) on /tmp/d.sock";;
  "daemon stop") [ -f "$state" ] || {{ echo "not running"; exit 3; }}; rm -f "$state"; echo "stopped daemon (pid 4242)";;
  "daemon restart") echo 0 > "$state"; echo "stopped daemon (pid 4242)"; echo "started daemon (pid 4243) on /tmp/d.sock";;
  "mcp config")
    if [ "$5" = "--http" ]; then
      echo '# Add to your config (it contains the token):' >&2
      echo '{{"mcpServers":{{"dispatcher":{{"type":"http","headers":{{"Authorization":"Bearer sekrit-token"}}}}}}}}'
    else
      while [ -f '{dir}/hold-'"$4" ]; do sleep 0.05; done
      echo '{{"mcpServers":{{"dispatcher":{{"command":"/opt/dispatch","args":["mcp"],"client":"'"$4"'"}}}}}}'
    fi;;
  *) echo "unexpected: $*" >&2; exit 2;;
esac
"#,
        state = state.display(),
        dir = dir.display()
    );
    let path = dir.join("dispatch");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

/// Runs the executor until `done` holds. Work happens on other threads
/// (host runtime, `dispatch` processes), so this waits in real time, with
/// room for a slow, loaded CI runner.
fn wait_until(cx: &mut VisualTestContext, mut done: impl FnMut(&mut VisualTestContext) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for the backend");
}

struct Harness<'a> {
    host: Host,
    settings: Entity<Settings>,
    cx: &'a mut VisualTestContext,
    dir: tempfile::TempDir,
}

fn open(cx: &mut TestAppContext, daemon_running: bool) -> Harness<'_> {
    cx.executor().allow_parking();
    cx.update(crate::app::init);
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join("Library/Application Support/Google/Chrome")).unwrap();
    std::fs::create_dir_all(home.join(".config/google-chrome")).unwrap();
    let exe = fake_dispatch(dir.path(), daemon_running);
    let agent = AgentOptions {
        sessions_dir: dir.path().join("sessions"),
        config_path: dir.path().join("agent.toml"),
        env: EnvLookup::fixed([("PATH", "")]),
    };
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .policy(InteractivePolicy::new())
        .approvals(ApprovalMode::Interactive)
        .browser_config(dir.path().join("browser.toml"))
        .native_host_setup(NativeHostSetup {
            home: Some(home),
            os: NativeHostOs::current(),
            wrapper: Some(dir.path().join("data/native-host")),
            dispatch_exe: Some(exe.clone()),
            daemon_socket: Some(dir.path().join("daemon.sock")),
        })
        .agent(false)
        .module(move |b| -> Result<(), RegistryError> { dispatcher_agent::register_with(b, agent) })
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host.clone()), "test");
    let socket = dir.path().join("daemon.sock");
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let view_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let settings = cx.new(|cx| {
            let mut s = Settings::new(api, Some(exe), Some(socket), window, cx);
            s.follow_daemon = false;
            s
        });
        *view_slot.borrow_mut() = Some(settings.clone());
        ui::Root::new(settings, window, cx)
    });
    let settings: Entity<Settings> = slot.borrow_mut().take().unwrap();
    Harness {
        host,
        settings,
        cx,
        dir,
    }
}

impl Harness<'_> {
    fn read<R>(&mut self, f: impl FnOnce(&Settings) -> R) -> R {
        self.settings.read_with(self.cx, |s, _| f(s))
    }

    fn update(&mut self, f: impl FnOnce(&mut Settings, &mut Window, &mut Context<Settings>)) {
        self.settings.update_in(self.cx, f);
    }

    fn wait(&mut self, mut done: impl FnMut(&Settings) -> bool) {
        let settings = self.settings.clone();
        wait_until(self.cx, |cx| settings.read_with(cx, |s, _| done(s)));
    }

    /// The snippet once its load settled (Ready or Failed), so a failure
    /// shows its message instead of a timeout.
    fn snippet(&mut self) -> String {
        self.wait(|s| !matches!(s.snippet, Load::Loading));
        match self.read(|s| s.snippet.clone()) {
            Load::Ready((_, text)) => text,
            other => panic!("the snippet failed to load: {other:?}"),
        }
    }

    fn call(&self, caller: Caller, action: &str, input: serde_json::Value) -> serde_json::Value {
        futures::executor::block_on(self.host.invoke(Invocation::new(action, input, caller)))
            .unwrap()
    }
}

fn ui_caller() -> Caller {
    Caller::Ui {
        client: "other-window".into(),
    }
}

#[gpui::test]
fn every_section_renders(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.wait(|s| s.grants.ready().is_some() && s.host.ready().is_some());
    for section in Section::ALL {
        h.update(|s, window, cx| s.show(section, window, cx));
        h.cx.run_until_parked();
        assert_eq!(h.read(|s| s.section), section);
    }
}

#[gpui::test]
fn daemon_start_and_stop(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.wait(|s| matches!(&s.daemon, Load::Ready(i) if !i.running));
    h.update(|s, window, cx| s.control_daemon(Control::Start, window, cx));
    assert_eq!(h.read(|s| s.daemon_busy), Some(Control::Start));
    h.wait(|s| s.daemon_busy.is_none() && matches!(&s.daemon, Load::Ready(i) if i.running));
    assert!(h.read(|s| {
        s.notices
            .iter()
            .any(|n| n.starts_with("Started daemon (pid 4242)"))
    }));
    let label = h.read(|s| s.daemon.ready().and_then(DaemonInfo::build_label));
    assert_eq!(label.as_deref(), Some("0.1.0+old"));

    h.update(|s, window, cx| s.control_daemon(Control::Stop, window, cx));
    h.wait(|s| s.daemon_busy.is_none() && matches!(&s.daemon, Load::Ready(i) if !i.running));
}

#[gpui::test]
fn an_outdated_daemon_offers_a_restart(cx: &mut TestAppContext) {
    let mut h = open(cx, true);
    h.wait(|s| matches!(&s.daemon, Load::Ready(i) if i.running));
    assert!(h.read(|s| s.daemon.ready().is_some_and(DaemonInfo::outdated)));
    h.update(|s, window, cx| s.show(Section::Daemon, window, cx));
    h.cx.run_until_parked();
    h.update(|s, window, cx| s.control_daemon(Control::Restart, window, cx));
    h.wait(|s| {
        s.daemon_busy.is_none()
            && s.notices
                .iter()
                .any(|n| n.contains("started daemon (pid 4243)"))
    });
}

#[gpui::test]
fn mcp_snippets_mask_the_token(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    let text = h.snippet();
    assert!(text.contains(r#""client":"claude-code""#), "{text}");

    h.update(|s, window, cx| {
        s.http = true;
        s.load_snippet(window, cx);
    });
    assert!(h.snippet().contains("Bearer"));
    let (hint, text) = h.read(|s| s.snippet.ready().cloned().unwrap());
    assert_eq!(
        hint.as_deref(),
        Some("Add to your config (it contains the token):")
    );
    assert!(!h.read(|s| s.reveal), "masked until Show is clicked");
    assert!(!model::mask_bearer(&text).contains("sekrit-token"));

    // Another harness: the snippet follows the select.
    h.update(|s, window, cx| {
        s.http = false;
        s.harness_ix = 3;
        s.load_snippet(window, cx);
    });
    let text = h.snippet();
    assert!(text.contains(r#""client":"cursor""#), "{text}");
}

#[gpui::test]
fn native_host_install_and_uninstall(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.wait(|s| s.host.ready().is_some());
    let chrome = |s: &Settings| {
        s.host
            .ready()
            .and_then(|h| h.browsers.iter().find(|b| b.browser == "chrome").cloned())
    };
    let before = h.read(chrome).unwrap();
    assert!(before.detected && !before.installed);

    h.update(|s, window, cx| s.host_action(true, vec!["chrome".into()], window, cx));
    h.wait(|s| chrome(s).is_some_and(|b| b.installed && !b.needs_repair));
    assert!(h.read(|s| s.notices.iter().any(|n| n == "Native host installed")));
    assert!(h.dir.path().join("data/native-host").is_file());

    h.update(|s, window, cx| s.host_action(false, vec!["chrome".into()], window, cx));
    h.wait(|s| chrome(s).is_some_and(|b| !b.installed));
    assert!(!h.dir.path().join("data/native-host").exists());
}

#[gpui::test]
fn site_access_can_be_revoked(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.call(
        ui_caller(),
        "browser.in_page.allow",
        json!({ "domain": "app.test" }),
    );
    h.update(|s, window, cx| s.load_browser(window, cx));
    h.wait(|s| {
        s.domains.ready().is_some_and(|d| {
            d.domains
                .iter()
                .any(|e| e.domain == "app.test" && e.in_page)
        })
    });
    h.update(|s, window, cx| {
        s.revoke_domain("browser.in_page.revoke", "app.test".into(), window, cx)
    });
    h.wait(|s| {
        s.domains
            .ready()
            .is_some_and(|d| d.domains.iter().all(|e| e.grants().is_empty()))
    });
}

#[gpui::test]
fn standing_grants_can_be_revoked(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.wait(|s| matches!(&s.grants, Load::Ready(g) if g.is_empty()));
    // An MCP client's write waits for approval; another window allows it
    // for the session.
    let ws = h.dir.path().join("ws");
    std::fs::create_dir_all(ws.join("requests")).unwrap();
    std::fs::write(
        ws.join("dispatcher.toml"),
        "format = 1\nname = \"T\"\nid = \"0f6c2d7e-1111-4222-8333-444455556666\"\n",
    )
    .unwrap();
    h.call(ui_caller(), "workspace.open", json!({ "path": ws }));
    let pending = h.host.invoke(Invocation::new(
        "request.create",
        json!({ "name": "From MCP" }),
        Caller::Mcp {
            client: "claude-code".into(),
        },
    ));
    let waiter = std::thread::spawn(move || futures::executor::block_on(pending));
    let mut id = None;
    for _ in 0..200 {
        let list = h.call(ui_caller(), "approval.list", json!({}));
        if let Some(found) = list["approvals"][0]["approval_id"].as_str() {
            id = Some(found.to_owned());
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    h.call(
        ui_caller(),
        "approval.respond",
        json!({ "approval_id": id.unwrap(), "decision": "allow_session" }),
    );
    waiter.join().unwrap().unwrap();

    h.update(|s, window, cx| s.load_grants(window, cx));
    h.wait(|s| matches!(&s.grants, Load::Ready(g) if g.len() == 1));
    let grant = h.read(|s| s.grants.ready().unwrap()[0].clone());
    assert_eq!(grant.action, "request.create");
    assert_eq!(
        model::caller_label(&grant.caller),
        "MCP client · claude-code"
    );
    h.update(|s, window, cx| s.revoke_grant(grant.grant_id.clone(), window, cx));
    h.wait(|s| matches!(&s.grants, Load::Ready(g) if g.is_empty()));
}

#[gpui::test]
fn advanced_shows_and_hides_the_built_in_agent(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    let shown = |h: &mut Harness<'_>| h.cx.update(|_, cx| crate::app::agent_shown(cx));
    assert!(!shown(&mut h), "parked: hidden by default");
    h.update(|s, window, cx| s.show(Section::Advanced, window, cx));
    h.update(|s, window, cx| s.set_show_agent(true, window, cx));
    assert!(shown(&mut h));
    h.update(|s, window, cx| s.show(Section::Agent, window, cx));
    // Hiding it again leaves its section.
    h.update(|s, window, cx| s.set_show_agent(false, window, cx));
    assert!(!shown(&mut h));
    assert_eq!(h.read(|s| s.section), Section::Advanced);
}

#[gpui::test]
fn agent_key_login_and_logout(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.cx.run_until_parked();
    // Read only when the section is shown: no keychain lookups otherwise.
    assert!(h.read(|s| s.credentials.clone()).ready().is_none());
    h.update(|s, window, cx| s.show(Section::Agent, window, cx));
    h.wait(|s| s.credentials.ready().is_some());
    let anthropic = |s: &Settings| s.credentials.ready().map(|c| c.providers[0].clone());
    let before = h.read(anthropic).unwrap();
    assert_eq!(before.source, CredentialSourceName::None);
    assert!(!before.ready);

    let location = serde_json::to_value(&before.secret).unwrap();
    h.update(|s, window, cx| s.save_key(location.clone(), "sk-test".into(), window, cx));
    h.wait(|s| anthropic(s).is_some_and(|p| p.source == CredentialSourceName::Keychain));
    // The key is only ever in the store.
    assert!(h.read(|s| !s.notices.iter().any(|n| n.contains("sk-test"))));

    h.update(|s, window, cx| s.remove_key(location.clone(), window, cx));
    h.wait(|s| anthropic(s).is_some_and(|p| p.source == CredentialSourceName::None));
}

#[gpui::test]
fn update_check_runs_only_on_click_and_reports_failures(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.cx.run_until_parked();
    assert_eq!(h.read(|s| s.update.clone()), UpdateState::Idle);
    // No HTTP transport in this host: the check fails readably.
    h.update(|s, window, cx| s.check_updates(window, cx));
    h.wait(|s| matches!(s.update, UpdateState::Failed(_)));
}

#[gpui::test]
fn settings_opens_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(crate::app::init);
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host), "test");
    // Twice before the first window exists (a double ⌘,): still one.
    cx.update(|cx| {
        open_with(api.clone(), None, None, cx);
        open_with(api.clone(), None, None, cx);
    });
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
    // ⌘, again focuses the open window.
    cx.update(|cx| open_with(api, None, None, cx));
    cx.run_until_parked();
    assert_eq!(cx.windows().len(), 1);
}

#[gpui::test]
fn stopping_with_running_jobs_asks_first(cx: &mut TestAppContext) {
    let mut h = open(cx, true);
    std::fs::write(h.dir.path().join("daemon-running"), "2").unwrap();
    h.update(|s, window, cx| s.load_daemon(window, cx));
    h.wait(|s| matches!(&s.daemon, Load::Ready(i) if i.jobs_running == 2));
    h.update(|s, window, cx| s.control_daemon(Control::Stop, window, cx));
    assert_eq!(h.read(|s| s.armed), Some(Control::Stop));
    assert_eq!(h.read(|s| s.daemon_busy), None, "nothing ran yet");
    assert!(h.read(|s| {
        s.notices
            .iter()
            .any(|n| n.contains("2 running job(s) will be cancelled"))
    }));
    h.update(|s, window, cx| s.control_daemon(Control::Stop, window, cx));
    h.wait(|s| s.daemon_busy.is_none() && matches!(&s.daemon, Load::Ready(i) if !i.running));
}

#[gpui::test]
fn every_harness_has_a_snippet(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    for (ix, (_, client)) in model::HARNESSES.iter().enumerate() {
        h.update(|s, window, cx| {
            s.harness_ix = ix;
            s.load_snippet(window, cx);
        });
        let want = format!(r#""client":"{client}""#);
        let text = h.snippet();
        assert!(text.contains(&want), "{text}");
    }
}

#[gpui::test]
fn a_stale_snippet_never_replaces_a_newer_one(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    let hold = h.dir.path().join("hold-claude-code");
    std::fs::write(&hold, "").unwrap();
    // Claude Code's snippet is slow; the user switches to Cursor meanwhile.
    h.update(|s, window, cx| {
        s.harness_ix = 0;
        s.load_snippet(window, cx);
        s.harness_ix = 3;
        s.load_snippet(window, cx);
    });
    let text = h.snippet();
    assert!(text.contains(r#""client":"cursor""#), "{text}");

    // The slow load finishes last and is dropped.
    std::fs::remove_file(&hold).unwrap();
    h.wait(|s| s.tasks.iter().all(|t| t.is_ready()));
    let text = h.snippet();
    assert!(text.contains(r#""client":"cursor""#), "{text}");
}

#[gpui::test]
fn daemon_control_runs_on_its_own_thread(cx: &mut TestAppContext) {
    // The thread owns the work and the reconnect: closing Settings (which
    // drops its tasks) can't cut it short.
    let mut h = open(cx, true);
    h.wait(|s| matches!(&s.daemon, Load::Ready(i) if i.running));
    let exe = h.dir.path().join("dispatch");
    let api = h.read(|s| s.api.clone());
    let rx = spawn_control(&exe, None, Control::Stop, api, None);
    let (result, moved) = futures::executor::block_on(rx).unwrap();
    assert!(result.unwrap().contains("stopped daemon"));
    assert!(moved.is_none());
}
