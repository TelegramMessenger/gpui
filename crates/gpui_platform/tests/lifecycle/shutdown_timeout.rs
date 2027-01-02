//! Quitting an app started with [`gpui_platform::headless`] that gives its quit
//! handlers more time than the default.

use std::time::Duration;

use gpui::{QuitMode, SHUTDOWN_TIMEOUT};

/// Ends before the parent's watchdog, so that a handler that never finishes fails the test.
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
pub(crate) enum Configure {
    AtLaunch,
    WhileRunning,
}

pub(crate) fn run_child(configure: Configure, completed: &'static str) {
    let application = gpui_platform::headless().with_quit_mode(QuitMode::Explicit);
    let application = match configure {
        Configure::AtLaunch => application.with_shutdown_timeout(TIMEOUT),
        Configure::WhileRunning => application,
    };
    application.run(move |cx| {
        match configure {
            Configure::AtLaunch => {}
            Configure::WhileRunning => cx.set_shutdown_timeout(TIMEOUT),
        }
        cx.on_app_quit(move |cx| {
            let timer = cx.background_executor().timer(SHUTDOWN_TIMEOUT * 2);
            async move {
                timer.await;
                println!("{completed}");
            }
        })
        .detach();
        cx.quit();
    });
}
