//! The bounds and viewport that GPUI reports for windows AppKit moved or resized.
use crate::{desktop::window_options, macos::native_view, test};
use gpui::{
    AppContext, AsyncApp, Bounds, EmptyView, WindowBounds, WindowHandle, WindowOptions, point, px,
    size,
};

async fn open_window(options: WindowOptions, cx: &mut AsyncApp) -> WindowHandle<EmptyView> {
    cx.open_window(options, |_, cx| cx.new(|_| EmptyView))
        .await
        .unwrap()
}

#[test]
async fn bounds_describe_a_window_outside_every_screen(cx: &mut AsyncApp) {
    let handle = open_window(window_options(), cx).await;
    let parked = Bounds::new(point(px(-20000.), px(100.)), size(px(480.), px(320.)));
    handle
        .update(cx, |_, window, _| {
            window.set_bounds(parked, None);
            // The first request is relative to the window's screen, which can differ
            // from the main one. The second one starts without a screen.
            window.set_bounds(parked, None);
        })
        .unwrap();
    cx.foreground_executor().spawn(async {}).await;
    handle
        .update(cx, |_, window, _| {
            assert!(native_view(window).window().unwrap().screen().is_none());
            assert_eq!(window.bounds(), parked);
            assert_eq!(window.window_bounds(), WindowBounds::Windowed(parked));
        })
        .unwrap();
}

#[test]
async fn restoring_native_state_updates_the_viewport(cx: &mut AsyncApp) {
    let source = open_window(window_options(), cx).await;
    source
        .update(cx, |_, window, _| window.resize(size(px(500.), px(400.))))
        .unwrap();
    cx.foreground_executor().spawn(async {}).await;
    let (state, viewport) = source
        .update(cx, |_, window, _| {
            (window.native_window_state(), window.viewport_size())
        })
        .unwrap();

    let restored = open_window(window_options(), cx).await;
    restored
        .update(cx, |_, window, _| {
            assert_ne!(window.viewport_size(), viewport);
            window.restore_native_window_state(&state.expect("the state is encoded"));
        })
        .unwrap();
    cx.foreground_executor().spawn(async {}).await;
    restored
        .update(cx, |_, window, _| {
            assert_eq!(window.viewport_size(), viewport);
        })
        .unwrap();
}

#[test]
async fn windows_that_cannot_be_resized_stay_in_place_when_zoomed(cx: &mut AsyncApp) {
    let bounds = window_options().window_bounds.unwrap().get_bounds();
    for window_bounds in [
        WindowBounds::Windowed(bounds),
        WindowBounds::Maximized(bounds),
    ] {
        let options = WindowOptions {
            window_bounds: Some(window_bounds),
            is_resizable: false,
            ..window_options()
        };
        let handle = open_window(options, cx).await;
        handle
            .update(cx, |_, window, _| {
                assert_eq!(window.bounds(), bounds, "opened with {window_bounds:?}");
                window.zoom_window();
            })
            .unwrap();
        cx.foreground_executor().spawn(async {}).await;
        handle
            .update(cx, |_, window, _| assert_eq!(window.bounds(), bounds))
            .unwrap();
    }
}
