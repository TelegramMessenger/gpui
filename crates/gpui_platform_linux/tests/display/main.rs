//! Windows and the clipboard on real display connections.
//!
//! The tests play the window manager, the Wayland compositor and the other programs.
#![cfg(all(target_os = "linux", feature = "wayland", feature = "x11"))]

mod compositor;
mod wayland;
mod x11;

use gpui::{
    App, AppContext as _, Application, AsyncApp, Bounds, Context, GraphicalEnvironment,
    IntoElement, Pixels, Render, Size, Window, WindowBounds, WindowHandle, WindowOptions,
    WindowingRequest, div, px, size,
};
use std::time::Duration;

struct Empty;

impl Render for Empty {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Runs `test` in an app that is connected to the display server in `environment`.
fn run_app(environment: GraphicalEnvironment, test: impl AsyncFnOnce(&mut AsyncApp) + 'static) {
    let platform = gpui_platform_linux::current_platform(false);
    platform
        .request_windowing(WindowingRequest::Windowed(environment))
        .detach();
    Application::with_platform(platform).run(move |cx: &mut App| {
        cx.spawn(async move |cx| {
            test(cx).await;
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

async fn open_window(
    cx: &mut AsyncApp,
    window_size: Size<Pixels>,
    options: WindowOptions,
) -> WindowHandle<Empty> {
    cx.update(|cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: Default::default(),
                size: window_size,
            })),
            ..options
        };
        cx.open_window(options, |_, cx| cx.new(|_| Empty))
    })
    .await
    .expect("failed to open a window")
}

fn update<R>(
    window: WindowHandle<Empty>,
    cx: &mut AsyncApp,
    update: impl FnOnce(&mut Window) -> R,
) -> R {
    window
        .update(cx, |_, window, _| update(window))
        .expect("the window is open")
}

#[track_caller]
fn wait_until(
    cx: &mut AsyncApp,
    mut condition: impl FnMut(&mut AsyncApp) -> bool,
) -> impl Future<Output = ()> {
    let caller = std::panic::Location::caller();
    async move {
        for _ in 0..500 {
            if condition(cx) {
                return;
            }
            pause(cx, 10).await;
        }
        panic!("nothing changed in time for the condition at {caller}");
    }
}

/// Lets the app handle what the display server has sent.
async fn pause(cx: &AsyncApp, milliseconds: u64) {
    let duration = Duration::from_millis(milliseconds);
    cx.background_executor().timer(duration).await;
}

fn area(width: f32, height: f32) -> Size<Pixels> {
    size(px(width), px(height))
}
