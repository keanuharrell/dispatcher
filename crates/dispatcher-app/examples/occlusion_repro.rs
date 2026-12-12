//! Checks how gpui redraws a covered window on macOS (#16). Not shipped.
//!
//! `cargo run -p dispatcher-app --example occlusion_repro`
//!
//! Window A ticks a counter every 500 ms (`cx.notify()`) and logs each render
//! to stderr. At 2 s window B opens on top and covers A; at 8 s B closes.
//! Expected with gpui 0.3: A logs `visibility Hidden` and no renders while
//! covered (ticks keep coming), then `render` with the latest count as soon
//! as B closes. Quit with Ctrl-C.

// A diagnostic: if a window fails to open there is nothing to observe.
#![allow(clippy::expect_used)]
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, Bounds, Context, IntoElement, ParentElement as _, Render, Styled as _,
    Window, WindowBounds, WindowOptions, div, point, px, rgb, size,
};

struct Counter {
    start: Instant,
    ticks: u32,
    renders: u32,
}

impl Render for Counter {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.renders += 1;
        eprintln!(
            "[{:5.2}s] A render #{} ticks={} visible={}",
            self.start.elapsed().as_secs_f32(),
            self.renders,
            self.ticks,
            window.is_visible()
        );
        div()
            .size_full()
            .bg(rgb(0x202020))
            .text_color(rgb(0xffdd00))
            .text_size(px(48.))
            .child(format!("ticks {}", self.ticks))
    }
}

struct Cover;

impl Render for Cover {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(rgb(0x3050a0))
    }
}

fn main() {
    gpui_platform::application().run(|cx: &mut App| {
        let start = Instant::now();
        cx.activate(true);
        cx.spawn(async move |cx| {
            let a_bounds = Bounds::new(point(px(200.), px(200.)), size(px(400.), px(300.)));
            let a = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(a_bounds)),
                        ..Default::default()
                    },
                    move |window, cx| {
                        window
                            .observe_window_visibility(move |v, _, _| {
                                let t = start.elapsed().as_secs_f32();
                                eprintln!("[{t:5.2}s] A visibility {v:?}")
                            })
                            .detach();
                        cx.new(|_| Counter {
                            start,
                            ticks: 0,
                            renders: 0,
                        })
                    },
                )
                .await
                .expect("open A");
            let counter = a.update(cx, |_, _, cx| cx.entity()).expect("A is open");

            // Ticks: a state change and `notify` every 500 ms.
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(500))
                        .await;
                    counter.update(cx, |c, cx| {
                        c.ticks += 1;
                        let t = c.start.elapsed().as_secs_f32();
                        eprintln!("[{t:5.2}s] A tick {} (notify)", c.ticks);
                        cx.notify();
                    });
                }
            })
            .detach();

            cx.background_executor().timer(Duration::from_secs(2)).await;
            let b_bounds = Bounds::new(point(px(100.), px(100.)), size(px(700.), px(600.)));
            let b = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(b_bounds)),
                        ..Default::default()
                    },
                    |_, cx| cx.new(|_| Cover),
                )
                .await
                .expect("open B");
            eprintln!("[{:5.2}s] B opened", start.elapsed().as_secs_f32());
            cx.background_executor().timer(Duration::from_secs(6)).await;
            b.update(cx, |_, window, _| window.remove_window()).ok();
            eprintln!("[{:5.2}s] B closed", start.elapsed().as_secs_f32());
        })
        .detach();
    });
}
