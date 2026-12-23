use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use gpui::{
    AnyWindowHandle, AsyncWindowContext, BenchAppContext, Bounds, Context, Corners, Entity,
    ImageFrame, IntoElement, ParentElement, Render, RenderImage, Styled, Window, canvas, div,
    point, px, size,
};

const SOURCE_WIDTH: u32 = 4032;
const SOURCE_HEIGHT: u32 = 3024;
const ZOOM_STEPS: usize = 10;
const FIRST_WIDTH: f32 = 1200.;
const ZOOM_FACTOR: f32 = 0.8;

struct ZoomingImage {
    image: Arc<RenderImage>,
    step: usize,
}

impl Render for ZoomingImage {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let image = self.image.clone();
        let width = zoom_width(self.step);
        let height = width * SOURCE_HEIGHT as f32 / SOURCE_WIDTH as f32;
        div().w(px(width)).h(px(height)).child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    window
                        .paint_image(
                            Bounds::new(point(bounds.origin.x, bounds.origin.y), bounds.size),
                            bounds,
                            Corners::default(),
                            image,
                            0,
                            false,
                        )
                        .unwrap();
                },
            )
            .w(px(width))
            .h(px(height)),
        )
    }
}

fn zoom_width(step: usize) -> f32 {
    FIRST_WIDTH * ZOOM_FACTOR.powi(step as i32)
}

fn source_image() -> Arc<RenderImage> {
    let len = SOURCE_WIDTH as usize * SOURCE_HEIGHT as usize * 4;
    let mut pixels = vec![0; len];
    for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
        let x = index % SOURCE_WIDTH as usize;
        let y = index / SOURCE_WIDTH as usize;
        pixel.copy_from_slice(&[(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8, 255]);
    }
    let frame = ImageFrame::from_bgra(SOURCE_WIDTH, SOURCE_HEIGHT, pixels, Duration::ZERO).unwrap();
    Arc::new(RenderImage::from_frames([frame]))
}

struct ClosingWindow(AsyncWindowContext);

impl Drop for ClosingWindow {
    fn drop(&mut self) {
        self.0.update(|window, _| window.remove_window()).ok();
    }
}

struct ZoomRun {
    view: Entity<ZoomingImage>,
    stop: Arc<AtomicBool>,
    updates: usize,
    _closing: ClosingWindow,
}

impl Drop for ZoomRun {
    fn drop(&mut self) {
        assert_eq!(self.updates, ZOOM_STEPS, "zoom frames skipped or repeated");
    }
}

fn setup_zoom(cx: &mut BenchAppContext<'_, '_>) -> (ZoomRun, AnyWindowHandle, Arc<AtomicBool>) {
    let image = source_image();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(1280.), px(960.)));
    let mut closing = None;
    let view = window.update(|window, cx| {
        let view = window.replace_root(cx, |_, _| ZoomingImage { image, step: 0 });
        closing = Some(ClosingWindow(window.to_async(cx)));
        view
    });
    window.run_until_idle();
    window.update(|window, _| {
        let scene = window.rendered_scene();
        assert_eq!(scene.polychrome_sprites.len(), 1);
    });
    let stop = Arc::new(AtomicBool::new(false));
    (
        ZoomRun {
            view,
            stop: stop.clone(),
            updates: 0,
            _closing: closing.expect("window async context"),
        },
        window.window_handle(),
        stop,
    )
}

#[gpui::bench(fps = 120)]
fn zoom_12mp_image(cx: &mut BenchAppContext) {
    assert!(
        !cfg!(debug_assertions),
        "run this benchmark with cargo bench"
    );
    cx.bench_renderer_session(Duration::from_secs(10), setup_zoom, |run, _, window, cx| {
        if run.updates < ZOOM_STEPS {
            run.updates += 1;
            run.view.update(cx, |view, cx| {
                view.step += 1;
                cx.notify();
            });
            return;
        }
        let final_tile_ready = window
            .rendered_scene()
            .polychrome_sprites
            .first()
            .is_some_and(|sprite| sprite.tile.bounds.size.width.0 <= 320);
        if final_tile_ready {
            run.stop.store(true, Ordering::Release);
        }
    });
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(200))
        .measurement_time(Duration::from_secs(1))
        .without_plots();
    targets = zoom_12mp_image
}
gpui::bench_main!(benches);
