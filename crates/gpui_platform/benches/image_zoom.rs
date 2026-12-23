//! Zooms a photo of 12 megapixels out and in again, with 120 frames a second.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use gpui::{
    AnyWindowHandle, AsyncWindowContext, BenchAppContext, Context, Entity, ImageFrame, IntoElement,
    Render, RenderImage, Styled, Window, img, px, size,
};

const WIDTH: u32 = 4032;
const HEIGHT: u32 = 3024;
const MAX_DRAWN_WIDTH: f32 = 1200.;
const MIN_DRAWN_WIDTH: f32 = 100.;
/// The frames of each direction.
const FRAMES: usize = 60;
const FRAME_TIME: Duration = Duration::from_nanos(1_000_000_000 / 120);

struct Photo {
    image: Arc<RenderImage>,
    width: f32,
}

impl Render for Photo {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        img(self.image.clone()).w(px(self.width))
    }
}

fn noise() -> Arc<RenderImage> {
    let mut pixels = vec![255; (WIDTH * HEIGHT * 4) as usize];
    let mut state = 1u32;
    for pixel in pixels.chunks_exact_mut(4) {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        pixel[..3].copy_from_slice(&state.to_le_bytes()[1..]);
    }
    let frame = ImageFrame::from_bgra(WIDTH, HEIGHT, pixels, Duration::ZERO).unwrap();
    Arc::new(RenderImage::from_frames([frame]))
}

struct Zoom {
    photo: Entity<Photo>,
    window: AsyncWindowContext,
    frame: usize,
    next_frame: Instant,
    stop: Arc<AtomicBool>,
}

impl Drop for Zoom {
    fn drop(&mut self) {
        self.window.update(|window, _| window.remove_window()).ok();
        assert_eq!(self.frame, 2 * FRAMES, "zoom was cut short");
    }
}

fn setup(cx: &mut BenchAppContext<'_, '_>) -> (Zoom, AnyWindowHandle, Arc<AtomicBool>) {
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(1280.), px(960.)));
    let image = noise();
    let (photo, async_window) = window.update(|window, cx| {
        let photo = window.replace_root(cx, |_, _| Photo {
            image,
            width: MAX_DRAWN_WIDTH,
        });
        (photo, window.to_async(cx))
    });
    window.run_until_idle();
    let stop = Arc::new(AtomicBool::new(false));
    let zoom = Zoom {
        photo,
        window: async_window,
        frame: 0,
        next_frame: Instant::now(),
        stop: stop.clone(),
    };
    (zoom, window.window_handle(), stop)
}

#[gpui::bench(fps = 120)]
fn zoom_12_megapixels(cx: &mut BenchAppContext) {
    assert!(!cfg!(debug_assertions), "use cargo bench");
    cx.bench_renderer_session(Duration::from_secs(20), setup, |zoom, _, _, cx| {
        if zoom.frame == 2 * FRAMES {
            zoom.stop.store(true, Ordering::Release);
            return;
        }
        // Work in the background needs the time between frames that it has in an app.
        thread::sleep(zoom.next_frame.saturating_duration_since(Instant::now()));
        zoom.next_frame = Instant::now() + FRAME_TIME;
        zoom.frame += 1;
        let position = (1. - zoom.frame as f32 / FRAMES as f32).abs();
        let zoom_range = MAX_DRAWN_WIDTH / MIN_DRAWN_WIDTH;
        zoom.photo.update(cx, |photo, cx| {
            photo.width = MIN_DRAWN_WIDTH * zoom_range.powf(position);
            cx.notify();
        });
    });
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_secs(5))
        .without_plots();
    targets = zoom_12_megapixels
}
gpui::bench_main!(benches);
