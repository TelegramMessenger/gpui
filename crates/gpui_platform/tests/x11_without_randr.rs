//! Windows have to draw on X servers without the RandR extension, which reports refresh rates.

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", not(target_env = "ohos"), feature = "x11"))]

use std::{
    env,
    io::{BufRead as _, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

use futures::{
    channel::oneshot,
    future::{Either, select},
};
use gpui::{
    AppContext as _, Context, IntoElement, Render, Styled as _, Window, WindowOptions, div, rgb,
};

const CHILD: &str = "GPUI_X11_WITHOUT_RANDR_CHILD";

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct View;

impl Render for View {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().bg(rgb(0x505050))
    }
}

/// Fails by itself when no frame comes, so that the parent can wait for it.
fn quit_after_the_second_frame() {
    gpui_platform::application().run(|cx| {
        cx.spawn(async move |cx| {
            let (send, second_frame) = oneshot::channel();
            cx.open_window(WindowOptions::default(), |window, cx| {
                window.on_next_frame(|window, _| {
                    window.on_next_frame(|_, _| {
                        let _ = send.send(());
                    });
                });
                cx.new(|_| View)
            })
            .await
            .unwrap();
            let timeout = cx.background_executor().timer(Duration::from_secs(10));
            match select(second_frame, Box::pin(timeout)).await {
                Either::Left((Ok(()), _)) => cx.update(|cx| cx.quit()),
                _ => panic!("the window did not draw"),
            }
        })
        .detach();
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test has no executor, and waits for the app that it starts"
)]
fn a_window_draws_on_an_x_server_without_randr() {
    if env::var_os(CHILD).is_some() {
        return quit_after_the_second_frame();
    }
    let Ok(server) = Command::new("Xvfb")
        .args(["-displayfd", "1", "-screen", "0", "1024x768x24"])
        .args(["-nolisten", "tcp", "-extension", "RANDR"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        eprintln!("skipped: Xvfb is not installed");
        return;
    };
    let mut server = Server(server);
    let mut display = String::new();
    BufReader::new(server.0.stdout.take().unwrap())
        .read_line(&mut display)
        .unwrap();

    let status = Command::new(env::current_exe().unwrap())
        .args(["--exact", "a_window_draws_on_an_x_server_without_randr"])
        .env(CHILD, "1")
        .env("DISPLAY", format!(":{}", display.trim()))
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "the app failed: {status}");
}
