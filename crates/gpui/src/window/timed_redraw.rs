//! Wakes an idle window for the redraws asked for with [`Window::request_animation_frame_at`].
//!
//! The requests are part of the [frame records](super::frame_records), so a cached view that is
//! reused keeps its requests, and drawing it again or removing it drops them. One timer per window
//! waits for the earliest request in the rendered frame.

use super::Window;
use crate::App;

impl Window {
    /// Starts the timer for the next redraw that the rendered frame asks for. A timer that is due
    /// sooner is kept, since it schedules the next one.
    pub(super) fn schedule_timed_redraw(&mut self, cx: &App) {
        let Some(next) = self.rendered_frame.records.next_timed_redraw() else {
            return;
        };
        if let Some((due, _)) = &self.redraw_timer
            && *due <= next
        {
            return;
        }
        let executor = cx.background_executor();
        let timer = executor.timer(next.saturating_duration_since(executor.now()));
        let wake = self.spawn(cx, async move |cx| {
            timer.await;
            cx.update(|window, cx| window.run_timed_redraws(cx)).ok();
        });
        self.redraw_timer = Some((next, wake));
    }

    fn run_timed_redraws(&mut self, cx: &mut App) {
        self.redraw_timer = None;
        let now = cx.background_executor().now();
        for view in self.rendered_frame.records.take_due_redraws(now) {
            match view {
                Some(view) => cx.notify(view),
                None => self.refresh(),
            }
        }
        self.schedule_timed_redraw(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{FnView, cached_box};
    use crate::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, TestAppContext,
        VisualTestContext, Window, canvas, div,
    };
    use gpui_scheduler::Instant;
    use std::{cell::Cell, rc::Rc, time::Duration};

    const SECOND: Duration = Duration::from_secs(1);

    /// Asks for a redraw at each of `redraws` that is still ahead.
    struct Timed {
        redraws: Vec<Instant>,
        renders: usize,
    }

    impl Render for Timed {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let now = cx.background_executor().now();
            for at in self.redraws.iter().filter(|at| **at > now) {
                window.request_animation_frame_at(*at);
            }
            div()
        }
    }

    struct Root {
        views: Vec<Entity<Timed>>,
    }

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().children(self.views.iter().map(|view| cached_box(view, 10.)))
        }
    }

    struct Fixture {
        start: Instant,
        root: Entity<Root>,
        cx: VisualTestContext,
    }

    impl Fixture {
        /// Opens a window with one cached view for each list of redraws, in seconds from now.
        fn open<const N: usize>(redraws: [&[u32]; N], cx: &mut TestAppContext) -> Self {
            let start = cx.executor().now();
            let (root, mut cx) = cx.add_window_view(|_, cx| Root {
                views: redraws
                    .map(|redraws| {
                        cx.new(|_| Timed {
                            redraws: redraws.iter().map(|at| start + SECOND * *at).collect(),
                            renders: 0,
                        })
                    })
                    .into(),
            });
            settle(&mut cx);
            Self { start, root, cx }
        }

        fn renders(&self) -> Vec<usize> {
            self.cx.read(|cx| {
                let views = &self.root.read(cx).views;
                views.iter().map(|view| view.read(cx).renders).collect()
            })
        }

        /// Advances to `at` seconds after the start and delivers a vsync. Returns whether the
        /// window drew.
        fn advance_to(&mut self, at: f32) -> bool {
            let at = self.start + SECOND.mul_f32(at);
            self.cx
                .advance_clock(at.saturating_duration_since(self.cx.executor().now()));
            vsync(&mut self.cx)
        }
    }

    fn vsync(cx: &mut VisualTestContext) -> bool {
        cx.run_until_parked();
        let draw_count = cx.platform_window().draw_count();
        cx.run_frame();
        cx.platform_window().draw_count() > draw_count
    }

    #[track_caller]
    fn settle(cx: &mut VisualTestContext) {
        assert!(
            (0..10).any(|_| !vsync(cx)),
            "the window never stops drawing"
        );
    }

    #[gpui::test]
    fn only_the_views_that_are_due_are_drawn(cx: &mut TestAppContext) {
        let mut window = Fixture::open([&[1, 3], &[2], &[2, 3]], cx);
        assert_eq!(window.renders(), [1, 1, 1]);
        for (at, drew, renders) in [
            (0.5, false, [1, 1, 1]),
            (1., true, [2, 1, 1]),
            (1.5, false, [2, 1, 1]),
            (2., true, [2, 2, 2]),
            (3., true, [3, 2, 3]),
            (10., false, [3, 2, 3]),
        ] {
            assert_eq!(window.advance_to(at), drew, "at {at}");
            assert_eq!(window.renders(), renders, "at {at}");
        }
    }

    #[gpui::test]
    fn drawing_a_view_again_replaces_its_redraws(cx: &mut TestAppContext) {
        for (later, sooner) in [([3], [2]), ([2], [3])] {
            let mut window = Fixture::open([&later], cx);
            window.advance_to(1.);
            let replacement = window.start + SECOND * sooner[0];
            let view = window
                .root
                .read_with(&window.cx, |root, _| root.views[0].clone());
            view.update(&mut window.cx, |view, cx| {
                view.redraws = vec![replacement];
                cx.notify();
            });
            assert!(vsync(&mut window.cx));
            for at in [2, 3] {
                assert_eq!(window.advance_to(at as f32), at == sooner[0], "at {at}");
            }
            assert_eq!(window.renders(), [3]);
        }
    }

    #[gpui::test]
    fn a_reused_view_keeps_its_redraws_and_a_removed_one_loses_them(cx: &mut TestAppContext) {
        let mut window = Fixture::open([&[2], &[3]], cx);
        window.advance_to(1.);
        window.root.update(&mut window.cx, |_, cx| cx.notify());
        assert!(vsync(&mut window.cx));
        assert_eq!(window.renders(), [1, 1]);
        assert!(window.advance_to(2.));
        assert_eq!(window.renders(), [2, 1]);

        window.root.update(&mut window.cx, |root, cx| {
            root.views.pop();
            cx.notify();
        });
        assert!(vsync(&mut window.cx));
        assert!(!window.advance_to(3.));
    }

    #[gpui::test]
    fn a_redraw_that_is_overdue_happens_on_the_next_frame(cx: &mut TestAppContext) {
        let start = cx.executor().now();
        let renders = Rc::new(Cell::new(0));
        let (_, mut cx) = cx.add_window_view(|_, _| {
            let renders = renders.clone();
            FnView(Box::new(move |window, _| {
                renders.set(renders.get() + 1);
                if renders.get() < 5 {
                    window.request_animation_frame_at(start);
                }
                div().into_any_element()
            }))
        });
        settle(&mut cx);
        assert_eq!(renders.get(), 5);
    }

    #[gpui::test]
    fn a_prepaint_that_is_rolled_back_asks_for_no_redraw(cx: &mut TestAppContext) {
        for kept in [false, true] {
            let at = cx.executor().now() + SECOND;
            let (_, mut cx) = cx.add_window_view(|_, _| {
                FnView(Box::new(move |_, _| {
                    let prepaint = move |_, window: &mut Window, _: &mut _| {
                        window
                            .transact(|window| {
                                window.request_animation_frame_at(at);
                                if kept { Ok(()) } else { Err(()) }
                            })
                            .ok();
                    };
                    canvas(prepaint, |_, _, _, _| {}).into_any_element()
                }))
            });
            settle(&mut cx);
            cx.advance_clock(SECOND);
            assert_eq!(vsync(&mut cx), kept);
        }
    }
}
