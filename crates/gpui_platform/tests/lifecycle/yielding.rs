//! How often a foreground task that keeps yielding runs before the event loop
//! gets control back, in an app started with [`gpui_platform::headless`].

use std::{cell::Cell, future::poll_fn, rc::Rc, task::Poll};

use gpui::QuitMode;

/// The yielding task can be queued ahead of the task in which the platform asks
/// its event loop to stop, and once more behind it in the same pass.
const MAX_POLLS: usize = 2;
/// Ends the task, so that an event loop it starves fails the test instead of hanging it.
const GIVE_UP: usize = 1_000_000;

/// Quitting takes effect once control is back in the event loop, which makes it
/// a probe for the event loop that every backend has.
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
            cx.spawn(async move |cx| {
                cx.update(|cx| {
                    cx.on_app_quit({
                        let polls = polls.clone();
                        move |_| {
                            let polls = polls.get();
                            assert_ne!(
                                polls, GIVE_UP,
                                "the event loop didn't quit until the task stopped yielding"
                            );
                            assert!(
                                polls <= MAX_POLLS,
                                "the event loop only quit after polling a yielding task {polls} times"
                            );
                            async move { println!("{completed}") }
                        }
                    })
                    .detach();
                    polls.set(0);
                    cx.quit();
                });
            })
            .detach();
        });
}
