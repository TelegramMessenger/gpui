//! Quitting an app started with [`gpui_platform::headless`] whose foreground
//! work never pauses.

use std::{cell::Cell, future::poll_fn, rc::Rc, task::Poll};

use gpui::QuitMode;

/// Ends the task, so that an app that can't quit fails the test instead of hanging it.
const GIVE_UP: usize = 1_000_000;

pub(crate) fn run_child(completed: &'static str) {
    gpui_platform::headless()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let polls = Rc::new(Cell::new(0));
            cx.foreground_executor()
                .spawn(poll_fn({
                    let polls = polls.clone();
                    move |cx| {
                        if polls.get() == GIVE_UP {
                            return Poll::Ready(());
                        }
                        polls.set(polls.get() + 1);
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                }))
                .detach();
            cx.on_app_quit(move |_| {
                assert!(
                    polls.get() < GIVE_UP,
                    "the app didn't quit until the task stopped yielding"
                );
                async move { println!("{completed}") }
            })
            .detach();
            cx.quit();
        });
}
