use super::{Edit, TextField, field};
use crate::linux::platform::{LinuxPlatform, display_mode_tests::run_app};
use async_process::Command;
use futures::{FutureExt, StreamExt, channel::oneshot};
use gpui::{AsyncApp, CursorHideMode, WindowHandle, WindowingModes};
use std::{rc::Rc, time::Duration};
use x11rb::protocol::{xfixes::ConnectionExt as _, xproto::ConnectionExt as _};

#[test]
#[ignore = "requires a private X11 display"]
fn x11_cursor_visible_after_normal_pointer_leave() {
    assert_eq!(
        std::env::var("GPUI_TEST_ISOLATED_DISPLAY").unwrap(),
        std::env::var("DISPLAY").unwrap()
    );
    run_app(Rc::new(LinuxPlatform::new(WindowingModes::X11)), |cx| {
        Box::pin(async move {
            let timeout = cx.background_executor().timer(Duration::from_secs(30));
            futures::select! {
                _ = check(cx).fuse() => {},
                _ = timeout.fuse() => panic!("timed out waiting for X11 cursor events"),
            }
        })
    });
}

async fn check(cx: &mut AsyncApp) {
    cx.update(|cx| cx.set_cursor_hide_mode(CursorHideMode::OnTyping));
    let (handle, mut edits) = field(cx).await;
    let id = super::super::x11_window(handle, cx);
    let window_id: u32 = id.parse().unwrap();
    let (connection, _) = x11rb::connect(None).unwrap();
    connection
        .xfixes_query_version(5, 0)
        .unwrap()
        .reply()
        .unwrap();
    let cursor_has_pixels = || {
        connection
            .xfixes_get_cursor_image()
            .unwrap()
            .reply()
            .unwrap()
            .cursor_image
            .iter()
            .any(|pixel| pixel >> 24 != 0)
    };
    let focused_window = || connection.get_input_focus().unwrap().reply().unwrap().focus;

    xdotool(&["windowfocus", &id, "mousemove", "--window", &id, "60", "60"]).await;
    wait_for_hover(handle, true, cx).await;
    assert_eq!(focused_window(), window_id);
    assert!(cursor_has_pixels());
    assert!(cx.update(|cx| cx.is_cursor_visible()));

    xdotool(&["key", "dead_acute", "e"]).await;
    assert!(matches!(edits.next().await, Some(Edit::Mark { .. })));
    assert_eq!(edits.next().await, Some(Edit::Commit(None, "é".into())));
    assert!(!cx.update(|cx| cx.is_cursor_visible()));
    assert!(!cursor_has_pixels());

    xdotool(&["mousemove", "0", "0"]).await;
    wait_for_hover(handle, false, cx).await;
    assert_eq!(focused_window(), window_id);
    assert!(cursor_has_pixels());
    assert!(cx.update(|cx| cx.is_cursor_visible()));
}

async fn wait_for_hover(handle: WindowHandle<TextField>, expected: bool, cx: &mut AsyncApp) {
    loop {
        let (send, frame) = oneshot::channel();
        let hovered = handle
            .update(cx, |_, window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
                window.is_window_hovered()
            })
            .unwrap();
        if hovered == expected {
            break;
        }
        frame.await.unwrap();
    }
}

async fn xdotool(args: &[&str]) {
    assert!(
        Command::new("xdotool")
            .args(args)
            .status()
            .await
            .unwrap()
            .success()
    );
}
