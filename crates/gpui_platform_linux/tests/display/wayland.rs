use crate::{
    Empty, area,
    compositor::{Compositor, Request, WindowState},
    pause, run_app, update, wait_until,
};
use gpui::{
    AsyncApp, GraphicalEnvironment, Pixels, Size, WindowBounds, WindowDecorations, WindowHandle,
    WindowOptions, bounds, point, px,
};

fn run(test: impl AsyncFnOnce(&Compositor, &mut AsyncApp) + 'static) {
    let compositor = Compositor::start();
    let environment = GraphicalEnvironment {
        wayland_display: Some(compositor.socket_path().into()),
        ..Default::default()
    };
    run_app(environment, async move |cx| test(&compositor, cx).await);
}

const RESIZABLE: bool = true;

fn options(is_resizable: bool) -> WindowOptions {
    WindowOptions {
        is_resizable,
        window_decorations: Some(WindowDecorations::Client),
        ..Default::default()
    }
}

/// Opens a window that waits for the compositor to configure it.
async fn open_window(
    compositor: &Compositor,
    cx: &mut AsyncApp,
    size: Size<Pixels>,
    options: WindowOptions,
) -> WindowHandle<Empty> {
    let window = crate::open_window(cx, size, options).await;
    wait_until(cx, |_| compositor.has_window_committed()).await;
    window
}

#[test]
#[ignore = "requires a Vulkan driver"]
fn windows_that_cannot_be_resized_allow_only_their_size() {
    run(async |compositor, cx| {
        let window = open_window(compositor, cx, area(300., 200.), options(!RESIZABLE)).await;
        let only = |width, height| [Some((width, height)); 2];
        compositor.configure(None, &[]);
        wait_until(cx, |_| compositor.size_limits() == only(300, 200)).await;

        update(window, cx, |window| window.resize(area(350., 250.)));
        wait_until(cx, |_| compositor.size_limits() == only(350, 250)).await;

        // The shadow around the window is not part of its size.
        update(window, cx, |window| window.set_client_inset(px(10.)));
        wait_until(cx, |_| compositor.size_limits() == only(330, 230)).await;

        // A compositor may refuse fullscreen to a window with a fixed size.
        compositor.take_requests();
        update(window, cx, |window| window.toggle_fullscreen());
        wait_until(cx, |_| compositor.requests().contains(&Request::Fullscreen)).await;
        assert_eq!(compositor.size_limits(), only(0, 0));

        compositor.configure(Some((800, 600)), &[WindowState::Fullscreen]);
        wait_until(cx, |cx| update(window, cx, |window| window.is_fullscreen())).await;
        pause(cx, 100).await;
        assert_eq!(compositor.size_limits(), only(0, 0));

        compositor.configure(None, &[]);
        wait_until(cx, |_| compositor.size_limits() == only(330, 230)).await;
    });
}

#[test]
#[ignore = "requires a Vulkan driver"]
fn windows_opened_with_show_false_stay_hidden_until_they_are_activated() {
    run(async |compositor, cx| {
        let options = WindowOptions {
            show: false,
            ..options(RESIZABLE)
        };
        let window = open_window(compositor, cx, area(300., 200.), options).await;
        compositor.configure(None, &[]);
        pause(cx, 300).await;
        update(window, cx, |window| window.refresh());
        pause(cx, 300).await;
        assert!(!compositor.is_window_visible());

        update(window, cx, |window| window.activate_window());
        wait_until(cx, |_| compositor.is_window_visible()).await;
    });
}

#[test]
#[ignore = "requires a Vulkan driver"]
fn hidden_windows_stay_hidden_until_they_are_activated() {
    run(async |compositor, cx| {
        let window = open_window(compositor, cx, area(300., 200.), options(RESIZABLE)).await;
        for _ in 0..3 {
            compositor.configure(None, &[]);
            wait_until(cx, |_| compositor.is_window_visible()).await;

            compositor.take_requests();
            assert!(update(window, cx, |window| window.hide_window()));
            // A new toplevel, which the compositor has to configure again.
            wait_until(cx, |_| compositor.size_limits()[1].is_some()).await;
            compositor.configure(None, &[]);
            update(window, cx, |window| window.refresh());
            pause(cx, 300).await;
            assert!(!compositor.is_window_visible());

            update(window, cx, |window| window.activate_window());
            wait_until(cx, |_| compositor.is_window_visible()).await;
            let size = update(window, cx, |window| window.bounds().size);
            assert_eq!(size, area(300., 200.));
        }
    });
}

#[test]
#[ignore = "requires a Vulkan driver"]
fn inner_window_bounds_leave_out_the_client_inset() {
    run(async |compositor, cx| {
        let window = open_window(compositor, cx, area(300., 200.), options(RESIZABLE)).await;
        update(window, cx, |window| window.set_client_inset(px(10.)));
        compositor.configure(None, &[]);
        wait_until(cx, |_| compositor.is_window_visible()).await;
        let inner = |cx: &mut AsyncApp| update(window, cx, |window| window.inner_window_bounds());
        let restored = bounds(point(px(10.), px(10.)), area(280., 180.));
        assert_eq!(inner(cx), WindowBounds::Windowed(restored));

        compositor.configure(Some((800, 600)), &[WindowState::Maximized]);
        wait_until(cx, |cx| update(window, cx, |window| window.is_maximized())).await;
        assert_eq!(inner(cx), WindowBounds::Maximized(restored));

        compositor.configure(Some((800, 600)), &[WindowState::Fullscreen]);
        wait_until(cx, |cx| update(window, cx, |window| window.is_fullscreen())).await;
        assert_eq!(inner(cx), WindowBounds::Fullscreen(restored));

        // The app draws no shadow at an edge that touches the edge of the screen.
        compositor.configure(Some((400, 600)), &[WindowState::TiledLeft]);
        wait_until(cx, |cx| {
            !update(window, cx, |window| window.is_fullscreen())
        })
        .await;
        let tiled = bounds(point(px(0.), px(10.)), area(400., 600.));
        assert_eq!(inner(cx), WindowBounds::Windowed(tiled));
    });
}
