//! Whole frames of large opaque images: a grid of photos that scrolls, and a video.
use std::{sync::Arc, time::Duration};

use gpui::{
    BenchAppContext, Context, ImageFrame, IntoElement, ParentElement as _, Render, RenderImage,
    Styled as _, Window, div, img, px, size,
};

const COLUMNS: usize = 3;

struct Images {
    images: Vec<Arc<RenderImage>>,
    columns: usize,
    scrolled: f32,
}

impl Render for Images {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let width = 1280. / self.columns as f32;
        let height = width * 0.75;
        div()
            .size_full()
            .relative()
            .overflow_hidden()
            .children(self.images.iter().enumerate().map(|(index, image)| {
                let (column, row) = (index % self.columns, index / self.columns);
                img(image.clone())
                    .absolute()
                    .left(px(column as f32 * width))
                    .top(px(row as f32 * height - self.scrolled))
                    .w(px(width))
                    .h(px(height))
            }))
    }
}

fn opaque_pixels(width: u32, height: u32) -> Vec<u8> {
    (0..width * height)
        .flat_map(|index| {
            let (x, y) = (index % width, index / width);
            [(x / 9 + y / 7) as u8, (y * 5) as u8, (x * 3) as u8, 255]
        })
        .collect()
}

fn image(width: u32, height: u32, pixels: Vec<u8>) -> Arc<RenderImage> {
    let frame = ImageFrame::from_bgra(width, height, pixels, Duration::ZERO)
        .expect("the buffer holds every pixel");
    Arc::new(RenderImage::from_frames([frame]))
}

fn assert_images_are_drawn(window: &mut gpui::BenchWindowContext, count: usize) {
    let drawn = window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        counts.polychrome_sprites
    });
    assert_eq!(drawn, count);
}

#[gpui::bench]
fn scroll_photos(cx: &mut BenchAppContext) {
    let pixels = opaque_pixels(4032, 3024);
    let images: Vec<_> = (0..COLUMNS * 2)
        .map(|_| image(4032, 3024, pixels.clone()))
        .collect();
    let count = images.len();
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(1280.), px(800.)));
    let view = window.update(|window, cx| {
        window.replace_root(cx, |_, _| Images {
            images,
            columns: COLUMNS,
            scrolled: 0.,
        })
    });
    cx.run_until_idle();
    assert_images_are_drawn(&mut window, count);
    cx.bench_renderer(view, |view, _, cx| {
        view.scrolled = (view.scrolled + 1.5) % 200.;
        cx.notify();
    });
    assert_images_are_drawn(&mut window, count);
}

/// Every frame shows a new picture, as a video does.
#[gpui::bench]
fn play_video(cx: &mut BenchAppContext) {
    let pixels = opaque_pixels(1920, 1080);
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(1280.), px(800.)));
    let view = window.update(|window, cx| {
        window.replace_root(cx, |_, _| Images {
            images: vec![image(1920, 1080, pixels.clone())],
            columns: 1,
            scrolled: 0.,
        })
    });
    cx.run_until_idle();
    assert_images_are_drawn(&mut window, 1);
    cx.bench_renderer(view, |view, _, cx| {
        view.images = vec![image(1920, 1080, pixels.clone())];
        cx.notify();
    });
    assert_images_are_drawn(&mut window, 1);
}

gpui::bench_group!(benches, scroll_photos, play_video);
gpui::bench_main!(benches);
