//! Compare the screen with what windows drew.
use super::open_window;
use futures::{FutureExt, channel::oneshot};
use gpui::{
    AsyncApp, Bounds, Hsla, Pixels, Window, WindowHandle, blue, div, green, point, prelude::*, px,
    red, size, white, yellow,
};
use std::time::Duration;
use x11rb::{
    connection::Connection as _,
    image::{Image, PixelLayout},
    protocol::xproto::{ConnectionExt as _, CreateGCAux, Rectangle},
    wrapper::ConnectionExt as _,
};

/// The size that linux-window-tests.sh gives the screen.
const SCREEN_SIZE: (usize, usize) = (1024, 768);

/// Two rows of two tiles that fill the window.
struct Tiles([Hsla; 4]);

impl Render for Tiles {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let tiles = self.0.map(|color| div().w_1_2().h_1_2().bg(color));
        div().size_full().flex().flex_wrap().children(tiles)
    }
}

pub(super) async fn check(cx: &mut AsyncApp) {
    let colors = [blue(), green(), red(), yellow()];
    let mut area = Bounds::new(point(px(40.), px(40.)), size(px(360.), px(240.)));
    let handle = open_window(cx, area.origin, move |_| Tiles(colors)).await;
    let (specs, draws_effects) = handle
        .update(cx, |_, window, _| {
            let specs = window.gpu_specs().unwrap();
            (specs, window.supports_backdrop_effects())
        })
        .unwrap();
    let expects_cpu_renderer = match std::env::var("GPUI_RENDERER").as_deref() {
        Ok("wgpu") => false,
        Ok("cpu") => true,
        // Without a GPU, GPUI doesn't fall back to a software implementation of one.
        _ => specs.is_software_emulated,
    };
    let is_cpu_renderer = specs.driver_name == "gpui_renderer_cpu";
    assert_eq!(is_cpu_renderer, expects_cpu_renderer, "{specs:?}");
    if is_cpu_renderer {
        assert!(!draws_effects, "the processor can't run shaders");
    }
    wait_for_tiles(handle, area, colors, cx).await;

    change_tiles(handle, area, colors, cx).await;
    check_expose(handle, area, cx).await;
    area.size = size(px(480.), px(320.));
    handle
        .update(cx, |_, window, _| window.resize(area.size))
        .unwrap();
    wait_for_tiles(handle, area, [white(); 4], cx).await;

    handle
        .update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

/// Needs no window manager and no tools, so it also runs on servers that most tests don't work on.
/// To test other visuals, run it on `Xvfb -screen 0 1024x768x16 -extension Composite`, and with a
/// depth of 30.
#[test]
#[ignore = "requires a private X server"]
fn isolated_display_shows_what_windows_drew() {
    use super::{LinuxPlatform, run_app};

    let platform = LinuxPlatform::new(gpui::WindowingModes::all());
    run_app(std::rc::Rc::new(platform), |cx| {
        Box::pin(async move {
            // Later windows use the renderer of the first one.
            check(cx).await;
            check(cx).await;
        })
    });
}

/// Turns one tile after the other white. Each frame leaves the other tiles as earlier ones drew
/// them.
async fn change_tiles(
    handle: WindowHandle<Tiles>,
    area: Bounds<Pixels>,
    mut colors: [Hsla; 4],
    cx: &mut AsyncApp,
) {
    for tile in [3, 0, 1, 2] {
        colors[tile] = white();
        handle
            .update(cx, |tiles, _, cx| {
                tiles.0 = colors;
                cx.notify();
            })
            .unwrap();
        wait_for_tiles(handle, area, colors, cx).await;
    }
}

/// Paints over the white tiles of a window and has the server report the loss.
async fn check_expose(handle: WindowHandle<Tiles>, area: Bounds<Pixels>, cx: &mut AsyncApp) {
    let (connection, _) = x11rb::connect(None).unwrap();
    let window = super::x11_window(handle, cx).parse().unwrap();
    let (x, y, width, height) = (100, 60, 200, 100);
    let black = connection.generate_id().unwrap();
    connection
        .create_gc(black, window, &CreateGCAux::new().foreground(0))
        .unwrap();
    let rectangle = Rectangle {
        x,
        y,
        width,
        height,
    };
    connection
        .poly_fill_rectangle(window, black, &[rectangle])
        .unwrap();
    connection.sync().unwrap();
    assert!(!screen_shows(area, [white(); 4], &screen()));
    // The window has no background, so this only sends the event.
    connection
        .clear_area(true, window, x, y, width, height)
        .unwrap();
    connection.sync().unwrap();
    wait_for_tiles(handle, area, [white(); 4], cx).await;
}

/// Presentation is asynchronous, so this looks at the screen again with every frame.
async fn wait_for_tiles(
    handle: WindowHandle<Tiles>,
    area: Bounds<Pixels>,
    colors: [Hsla; 4],
    cx: &mut AsyncApp,
) {
    let timeout = cx.background_executor().timer(Duration::from_secs(10));
    let mut timeout = timeout.fuse();
    while !screen_shows(area, colors, &screen()) {
        let (send, next_frame) = oneshot::channel();
        handle
            .update(cx, |_, window, _| {
                window.on_next_frame(move |_, _| {
                    let _ = send.send(());
                });
            })
            .unwrap();
        futures::select! {
            _ = next_frame.fuse() => {},
            _ = timeout => panic!("the screen doesn't show {colors:?} at {area:?}"),
        }
    }
}

fn screen_shows(area: Bounds<Pixels>, colors: [Hsla; 4], screen: &Screen) -> bool {
    let colors = colors.map(|color| u32::from(color.to_rgb()).to_be_bytes());
    let area = area.map(|position| position.as_f32() as usize);
    screen
        .pixels
        .chunks_exact(SCREEN_SIZE.0)
        .skip(area.origin.y)
        .take(area.size.height)
        .enumerate()
        .all(|(y, row)| {
            let row = &row[area.origin.x..][..area.size.width];
            row.iter().enumerate().all(|(x, pixel)| {
                let (right, bottom) = (x >= area.size.width / 2, y >= area.size.height / 2);
                let color = colors[2 * usize::from(bottom) + usize::from(right)];
                let mut channels = pixel.iter().zip(color);
                channels.all(|(shown, drawn)| shown.abs_diff(drawn) <= screen.precision)
            })
        })
}

struct Screen {
    /// The red, green and blue bytes of every pixel.
    pixels: Vec<[u8; 3]>,
    /// How much a color can be off. GPUs round either way, and the screen can have fewer bits.
    precision: u8,
}

fn screen() -> Screen {
    let (connection, screen) = x11rb::connect(None).unwrap();
    let screen = &connection.setup().roots[screen];
    let (width, height) = SCREEN_SIZE;
    let (image, _) =
        Image::get(&connection, screen.root, 0, 0, width as u16, height as u16).unwrap();
    let mut visuals = screen.allowed_depths.iter().flat_map(|it| &it.visuals);
    let visual = visuals
        .find(|it| it.visual_id == screen.root_visual)
        .unwrap();
    let layout = PixelLayout::from_visual_type(*visual).unwrap();
    let positions = (0..height as u16).flat_map(|y| (0..width as u16).map(move |x| (x, y)));
    let pixels = positions.map(|(x, y)| {
        let (red, green, blue) = layout.decode(image.get_pixel(x, y));
        [red, green, blue].map(|channel| (channel >> 8) as u8)
    });
    let lost_bits = 8_u32.saturating_sub(visual.red_mask.count_ones());
    Screen {
        pixels: pixels.collect(),
        precision: 1 << lost_bits,
    }
}
