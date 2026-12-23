#![cfg_attr(target_family = "wasm", no_main)]

#[path = "example_support/fonts.rs"]
mod example_support;

use gpui::{
    App, Bounds, Context, FocusHandle, KeyBinding, QuitMode, SharedString, Window, WindowBounds,
    WindowOptions, actions, div, prelude::*, px, rgb, size,
};
use gpui_platform::application;

actions!(example, [CloseWindow]);

struct ExampleWindow {
    focus_handle: FocusHandle,
    instructions: SharedString,
}

impl Render for ExampleWindow {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .on_action(|_: &CloseWindow, window, _| {
                window.remove_window();
            })
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(0x505050))
            .size(px(500.0))
            .justify_center()
            .items_center()
            .shadow_lg()
            .border_1()
            .border_color(rgb(0x0000ff))
            .text_xl()
            .text_color(rgb(0xffffff))
            .child(self.instructions.clone())
    }
}

fn run_example() {
    let app = application().with_quit_mode(QuitMode::Explicit);
    app.run(|cx: &mut App| {
        if !example_support::load_fonts(cx) {
            return;
        }
        let mut bounds = Bounds::centered(None, size(px(500.), px(500.0)), cx);

        let close_binding =
            KeyBinding::load("secondary-w", Box::new(CloseWindow), None, false, None, cx)
                .expect("valid close-window shortcut");
        let shortcut = close_binding.keystrokes()[0].display(cx.platform_info().os);
        let instructions = SharedString::from(format!(
            "Use {shortcut} or the title-bar close button. The app quits after both windows close."
        ));
        cx.bind_keys([close_binding]);
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let first_instructions = instructions.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                cx.activate(false);
                cx.new(|cx| {
                    let focus_handle = cx.focus_handle();
                    focus_handle.focus(window, cx);
                    ExampleWindow {
                        focus_handle,
                        instructions: first_instructions,
                    }
                })
            },
        )
        .detach_and_log_err(cx);

        bounds.origin.x += bounds.size.width;

        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let focus_handle = cx.focus_handle();
                    focus_handle.focus(window, cx);
                    ExampleWindow {
                        focus_handle,
                        instructions,
                    }
                })
            },
        )
        .detach_and_log_err(cx);
    });
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    env_logger::init();
    run_example();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    run_example();
}
