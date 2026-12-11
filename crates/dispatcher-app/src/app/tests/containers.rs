//! The Containers panel against an embedded host whose only engine is a
//! `FakeEngine` (no real Docker).

use dispatcher_containers::fake::FakeEngine;
use dispatcher_containers::{ContainerEngine, ContainersOptions, LogStream};

use super::*;
use crate::actions::ToggleContainersPanel;

fn has_line(panel: &crate::containers_panel::ContainersPanel, text: &str) -> bool {
    let logs = panel.logs();
    (0..logs.len()).any(|ix| logs.get(ix).is_some_and(|l| l.text == text))
}

#[gpui::test]
fn lists_follows_logs_and_stops(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(init);
    let engine = FakeEngine::new();
    let web = engine.add_container("web", "nginx", "running", &[]);
    engine.add_container("worker", "app", "exited", &[]);
    engine.add_log("web", LogStream::Stdout, "booted");
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .containers_options(ContainersOptions::fixed(vec![(
            "fake".into(),
            Arc::new(engine.clone()) as Arc<dyn ContainerEngine>,
        )]))
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host), "test");
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let app_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = cx.new(|cx| DispatcherApp::new(api, false, window, cx));
        *app_slot.borrow_mut() = Some(app.clone());
        ui::Root::new(app, window, cx)
    });
    let app: Entity<DispatcherApp> = slot.borrow_mut().take().unwrap();
    let panel = app.read_with(cx, |app, _| app.containers_panel.clone());

    // Hidden: nothing is listed.
    cx.run_until_parked();
    assert!(panel.read_with(cx, |p, _| p.containers().is_empty()));

    app.update_in(cx, |app, window, cx| {
        app.toggle_containers_panel(&ToggleContainersPanel, window, cx);
    });
    wait_until(cx, |cx| {
        panel.read_with(cx, |p, _| p.containers().len() == 2)
    });

    // Selecting a running container follows its logs.
    panel.update_in(cx, |p, window, cx| p.select(Some(web.clone()), window, cx));
    wait_until(cx, |cx| panel.read_with(cx, |p, _| has_line(p, "booted")));
    assert!(panel.read_with(cx, |p, _| p.following()));
    wait_until(cx, |_| engine.followers() == 1);
    engine.push_log("web", LogStream::Stderr, "live line");
    wait_until(cx, |cx| {
        panel.read_with(cx, |p, _| has_line(p, "live line"))
    });

    // Stop: the engine stops it, the follow ends, the list refreshes.
    panel.update_in(cx, |p, window, cx| p.act("container.stop", window, cx));
    wait_until(cx, |cx| {
        engine.state_of("web").as_deref() == Some("exited")
            && panel.read_with(cx, |p, _| {
                !p.following()
                    && p.containers()
                        .iter()
                        .any(|c| c.name == "web" && c.state == "exited")
            })
    });

    // Hiding stops everything; a new follow is cancelled with it.
    panel.update_in(cx, |p, window, cx| p.act("container.start", window, cx));
    wait_until(cx, |cx| panel.read_with(cx, |p, _| p.following()));
    wait_until(cx, |_| engine.followers() == 1);
    app.update_in(cx, |app, window, cx| {
        app.toggle_containers_panel(&ToggleContainersPanel, window, cx);
    });
    wait_until(cx, |cx| {
        engine.followers() == 0 && panel.read_with(cx, |p, _| !p.following())
    });
    assert_eq!(
        panel.read_with(cx, |p, _| p.selected().map(str::to_owned)),
        Some(web)
    );
}

#[gpui::test]
fn containers_and_playground_share_the_center(cx: &mut TestAppContext) {
    use crate::actions::TogglePlayground;

    cx.executor().allow_parking();
    cx.update(init);
    let engine = FakeEngine::new();
    engine.add_container("web", "nginx", "running", &[]);
    let host = Host::builder()
        .memory_secrets()
        .http(false)
        .containers_options(ContainersOptions::fixed(vec![(
            "fake".into(),
            Arc::new(engine) as Arc<dyn ContainerEngine>,
        )]))
        .build()
        .unwrap();
    let api = Api::embedded(Arc::new(host), "test");
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let app_slot = slot.clone();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let app = cx.new(|cx| DispatcherApp::new(api, false, window, cx));
        *app_slot.borrow_mut() = Some(app.clone());
        ui::Root::new(app, window, cx)
    });
    let app: Entity<DispatcherApp> = slot.borrow_mut().take().unwrap();
    let shown = |app: &Entity<DispatcherApp>, cx: &mut VisualTestContext| {
        app.read_with(cx, |app, _| {
            (app.playground_visible, app.containers_visible)
        })
    };

    app.update_in(cx, |app, window, cx| {
        app.toggle_containers_panel(&ToggleContainersPanel, window, cx);
    });
    assert_eq!(shown(&app, cx), (false, true));
    // Opening the playground closes the containers panel...
    app.update_in(cx, |app, window, cx| {
        app.toggle_playground(&TogglePlayground, window, cx);
    });
    assert_eq!(shown(&app, cx), (true, false));
    // ...and opening the containers panel closes the playground.
    app.update_in(cx, |app, window, cx| {
        app.toggle_containers_panel(&ToggleContainersPanel, window, cx);
    });
    assert_eq!(shown(&app, cx), (false, true));
    cx.run_until_parked();
}
