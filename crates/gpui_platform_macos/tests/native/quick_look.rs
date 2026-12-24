use crate::{desktop::window_options, macos::native_view, test};
use gpui::{AppContext, AsyncApp, EmptyView, WindowHandle, WindowOptions, actions};
use objc2::{
    MainThreadMarker, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject},
};
use objc2_app_kit::NSApplication;
use objc2_foundation::NSURL;
use std::{
    path::Path,
    ptr,
    time::{Duration, Instant},
};

actions!(quick_look_test, [ToggleQuickLook]);

fn shared_panel() -> Option<Retained<AnyObject>> {
    let cls = AnyClass::get(c"QLPreviewPanel")?;
    // SAFETY: `QLPreviewPanel` is loaded and queried on the main thread.
    unsafe {
        let exists: bool = msg_send![cls, sharedPreviewPanelExists];
        exists.then(|| msg_send![cls, sharedPreviewPanel])
    }
}

fn panel_state(panel: &AnyObject) -> (bool, bool, *const AnyObject, Option<Retained<NSURL>>) {
    // SAFETY: `panel` is the live shared `QLPreviewPanel` on the main thread.
    unsafe {
        let visible: bool = msg_send![panel, isVisible];
        let key: bool = msg_send![panel, isKeyWindow];
        let controller: *const AnyObject = msg_send![panel, currentController];
        let item: Option<Retained<NSURL>> = msg_send![panel, currentPreviewItem];
        (visible, key, controller, item)
    }
}

fn is_showing(panel: &AnyObject, owner: *const AnyObject, url: &NSURL) -> bool {
    let (visible, key, controller, item) = panel_state(panel);
    visible && key && ptr::eq(controller, owner) && item.as_deref() == Some(url)
}

async fn wait_until(
    cx: &mut AsyncApp,
    description: &str,
    mut check: impl FnMut(&mut AsyncApp) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !check(cx) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        cx.background_executor()
            .timer(Duration::from_millis(20))
            .await;
    }
}

async fn activate_window(app: &NSApplication, handle: WindowHandle<EmptyView>, cx: &mut AsyncApp) {
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    handle
        .update(cx, |_, window, _| {
            native_view(window)
                .window()
                .unwrap()
                .makeKeyAndOrderFront(None);
        })
        .unwrap();
    wait_until(cx, "window to become key", |cx| {
        handle
            .update(cx, |_, window, _| {
                native_view(window).window().unwrap().isKeyWindow()
            })
            .unwrap()
    })
    .await;
}

#[test(window_manager)]
async fn quick_look_focuses_updates_and_toggles_visible_panel(cx: &mut AsyncApp) {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file_a = manifest_dir.join("Cargo.toml");
    let file_b = manifest_dir.join("README.md");
    let url_a = NSURL::from_file_path(&file_a).unwrap();
    let url_b = NSURL::from_file_path(&file_b).unwrap();

    let main = MainThreadMarker::new().expect("Quick Look must run on the main thread");
    let app = NSApplication::sharedApplication(main);

    let options = || WindowOptions {
        show: true,
        ..window_options()
    };
    let first = cx
        .open_window(options(), |_, cx| cx.new(|_| EmptyView))
        .await
        .unwrap();
    let second = cx
        .open_window(options(), |_, cx| cx.new(|_| EmptyView))
        .await
        .unwrap();
    let first_view = first
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let second_view = second
        .update(cx, |_, window, _| native_view(window))
        .unwrap();
    let first_ptr = Retained::as_ptr(&first_view).cast::<AnyObject>();
    let second_ptr = Retained::as_ptr(&second_view).cast::<AnyObject>();

    // Open the preview from the first window so the panel becomes key.
    activate_window(&app, first, cx).await;
    first
        .update(cx, |_, window, _| {
            window.preview_file(&file_a, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "initial Quick Look panel", |_| {
        shared_panel().is_some_and(|panel| is_showing(&panel, first_ptr, &url_a))
    })
    .await;
    let panel = shared_panel().expect("shared Quick Look panel");

    // A background window must not take over while the first window owns the key panel.
    second
        .update(cx, |_, window, _| {
            window.preview_file(&file_b, &ToggleQuickLook);
        })
        .unwrap();
    cx.background_executor()
        .timer(Duration::from_millis(150))
        .await;
    assert!(is_showing(&panel, first_ptr, &url_a));

    // The owning window can switch the previewed file while the panel itself is key.
    first
        .update(cx, |_, window, _| {
            window.preview_file(&file_b, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "file switch while panel is key", |_| {
        is_showing(&panel, first_ptr, &url_b)
    })
    .await;

    // Previewing the same file again closes the panel even while the panel is key.
    first
        .update(cx, |_, window, _| {
            window.preview_file(&file_b, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "same-file toggle close while panel is key", |_| {
        let (visible, _, controller, _) = panel_state(&panel);
        !visible && controller.is_null()
    })
    .await;

    // Reopen, return focus to the window, and switch files: the visible panel must become key.
    activate_window(&app, first, cx).await;
    first
        .update(cx, |_, window, _| {
            window.preview_file(&file_a, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "reopened Quick Look panel", |_| {
        is_showing(&panel, first_ptr, &url_a)
    })
    .await;
    activate_window(&app, first, cx).await;
    let (visible, key, _, _) = panel_state(&panel);
    assert!(visible && !key);

    first
        .update(cx, |_, window, _| {
            window.preview_file(&file_b, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "file switch to focus visible panel", |_| {
        is_showing(&panel, first_ptr, &url_b)
    })
    .await;

    // Switching to another window and previewing there must transfer control and focus the panel.
    activate_window(&app, second, cx).await;
    second
        .update(cx, |_, window, _| {
            window.preview_file(&file_a, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "second window to take and focus visible panel", |_| {
        is_showing(&panel, second_ptr, &url_a)
    })
    .await;

    // Close the panel cleanly via same-file toggle.
    second
        .update(cx, |_, window, _| {
            window.preview_file(&file_a, &ToggleQuickLook);
        })
        .unwrap();
    wait_until(cx, "final Quick Look panel close", |_| {
        let (visible, _, controller, _) = panel_state(&panel);
        !visible && controller.is_null()
    })
    .await;
}
