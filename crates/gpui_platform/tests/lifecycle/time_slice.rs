//! How many foreground tasks that each take long run before the event loop gets
//! control back, in an app started with [`gpui_platform::headless`].

use std::{cell::Cell, rc::Rc, thread, time::Duration};

use gpui::QuitMode;

/// At least as long as any backend runs foreground tasks without a break, so
/// that each task uses up the time there is for one.
const TASK_DURATION: Duration = Duration::from_millis(5);
const TASKS: usize = 50;
/// Leaves room for the passes that a backend's event loop takes to stop.
const MAX_RUN: usize = 10;

/// Quitting takes effect once control is back in the event loop, which makes it
/// a probe for the event loop that every backend has.
pub(crate) fn run_child(completed: &'static str) {
    gpui_platform::headless()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let tasks_run = Rc::new(Cell::new(0));
            cx.on_app_quit({
                let tasks_run = tasks_run.clone();
                move |_| {
                    let tasks_run = tasks_run.get();
                    assert!(
                        tasks_run <= MAX_RUN,
                        "the event loop only quit after {tasks_run} of {TASKS} slow tasks"
                    );
                    async move { println!("{completed}") }
                }
            })
            .detach();
            cx.spawn(async move |cx| {
                cx.update(|cx| {
                    cx.quit();
                    for _ in 0..TASKS {
                        let tasks_run = tasks_run.clone();
                        cx.foreground_executor()
                            .spawn(async move {
                                thread::sleep(TASK_DURATION);
                                tasks_run.set(tasks_run.get() + 1);
                            })
                            .detach();
                    }
                });
            })
            .detach();
        });
}
