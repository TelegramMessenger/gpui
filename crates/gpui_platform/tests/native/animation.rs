use std::{cell::Cell, rc::Rc, thread, time::Duration};

use crate::{desktop::window_options, test};
use gpui::{
    AppContext, AsyncApp, Bounds, Context, IntoElement, Render, Styled, Window, WindowBounds,
    WindowKind, WindowOptions, div, point, px, rgb, size,
};

const DRAWS: usize = 60;

struct SlowAnimation(Rc<Cell<usize>>);

impl Render for SlowAnimation {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let draws = self.0.get() + 1;
        self.0.set(draws);
        if draws < DRAWS {
            window.request_animation_frame();
        }
        thread::sleep(Duration::from_millis(20));
        div().size_full().bg(rgb(draws as u32))
    }
}

#[test]
async fn timers_and_tasks_run_while_two_windows_draw(cx: &mut AsyncApp) {
    let draws = Rc::new(Cell::new(0));
    for width in [480., 360.] {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(40.), px(40.)),
                size(px(width), px(240.)),
            ))),
            show: true,
            kind: WindowKind::PopUp,
            ..window_options()
        };
        let animation = SlowAnimation(draws.clone());
        cx.open_window(options, |_, cx| cx.new(|_| animation))
            .await
            .unwrap();
    }

    let mut timers = 0;
    while draws.get() < DRAWS {
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
        timers += 1;
    }
    assert!(
        timers >= DRAWS / 10,
        "only {timers} timers fired during {DRAWS} draws"
    );
}
