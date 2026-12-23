#![cfg_attr(target_family = "wasm", no_main)]

#[path = "example_support/fonts.rs"]
mod example_support;

use gpui::{
    App, Bounds, Context, DisplayId, Hsla, Pixels, SharedString, Size, Window,
    WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, point, prelude::*,
    px, rgb,
};
use gpui_platform::application;

struct WindowContent {
    text: SharedString,
    bounds: Bounds<Pixels>,
    bg: Hsla,
}

impl Render for WindowContent {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let window_bounds = window.bounds();

        div()
            .flex()
            .flex_col()
            .bg(self.bg)
            .size_full()
            .items_center()
            .text_color(rgb(0xffffff))
            .child(self.text.clone())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .text_sm()
                    .items_center()
                    .size_full()
                    .child(format!(
                        "origin: {}, {} size: {}, {}",
                        self.bounds.origin.x,
                        self.bounds.origin.y,
                        self.bounds.size.width,
                        self.bounds.size.height
                    ))
                    .child(format!(
                        "cx.bounds() origin: {}, {} size {}, {}",
                        window_bounds.origin.x,
                        window_bounds.origin.y,
                        window_bounds.size.width,
                        window_bounds.size.height
                    )),
            )
    }
}

fn build_window_options(display_id: DisplayId, bounds: Bounds<Pixels>) -> WindowOptions {
    WindowOptions {
        // Set the bounds of the window in screen coordinates
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // Specify the display_id to ensure the window is created on the correct screen
        display_id: Some(display_id),
        titlebar: None,
        window_background: WindowBackgroundAppearance::Transparent,
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: false,
        app_id: None,
        window_min_size: None,
        window_decorations: None,
        tabbing_identifier: None,
        ..Default::default()
    }
}

fn window_layout(screen: Bounds<Pixels>) -> [(&'static str, Hsla, Bounds<Pixels>); 9] {
    let size = Size {
        width: px(350.).min(screen.size.width * 0.25),
        height: px(75.).min(screen.size.height * 0.25),
    };
    let horizontal_margin = px(150.).min((screen.size.width - size.width * 3.) * 0.25);
    let vertical_margin = px(150.).min((screen.size.height - size.height * 3.) * 0.25);
    let left = screen.left() + horizontal_margin;
    let right = screen.right() - size.width - horizontal_margin;
    let top = screen.top() + vertical_margin;
    let bottom = screen.bottom() - size.height - vertical_margin;
    let center = screen.center() - size.center();

    [
        ("Top Left", gpui::red(), point(left, top)),
        ("Top Right", gpui::red(), point(right, top)),
        ("Bottom Left", gpui::blue(), point(left, bottom)),
        ("Bottom Right", gpui::blue(), point(right, bottom)),
        ("Top Center", gpui::black(), point(center.x, top)),
        ("Left Center", gpui::black(), point(left, center.y)),
        ("Center", gpui::black(), center),
        ("Right Center", gpui::black(), point(right, center.y)),
        ("Bottom Center", gpui::black(), point(center.x, bottom)),
    ]
    .map(|(name, color, origin)| (name, color, Bounds { origin, size }))
}

fn run_example() {
    application().run(|cx: &mut App| {
        if !example_support::load_fonts(cx) {
            return;
        }
        for screen in cx.displays() {
            let screen_id = screen.id();
            for (name, bg, bounds) in window_layout(screen.bounds()) {
                cx.open_window(build_window_options(screen_id, bounds), move |_, cx| {
                    cx.new(|_| WindowContent {
                        text: format!("{name} {screen_id:?}").into(),
                        bg,
                        bounds,
                    })
                })
                .detach_and_log_err(cx);
            }
        }
    });
}

#[cfg(not(target_family = "wasm"))]
fn main() {
    run_example();
}

#[cfg(target_family = "wasm")]
#[wasm_bindgen::prelude::wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    run_example();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placements_fit_without_overlap_on_a_compact_display() {
        let screen = Bounds::new(point(px(-1024.), px(120.)), gpui::size(px(1024.), px(768.)));
        let placements = window_layout(screen);

        for (index, (name, _, bounds)) in placements.iter().enumerate() {
            assert!(
                bounds.left() >= screen.left() && bounds.right() <= screen.right(),
                "{name}"
            );
            assert!(
                bounds.top() >= screen.top() && bounds.bottom() <= screen.bottom(),
                "{name}"
            );
            for (other_name, _, other) in &placements[index + 1..] {
                assert!(!bounds.intersects(other), "{name} overlaps {other_name}");
            }
        }
    }
}
