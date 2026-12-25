//! Loading GIF animations of 500x500 pixels, the memory that they keep, and playing them.
use std::{hint::black_box, sync::Arc, time::Duration};

use criterion::Criterion;
use gpui::{
    BenchAppContext, BenchMeasurement, Context, DefaultImageDecoder, ImageDecodeLimits,
    ImageDecoder as _, InteractiveElement as _, IntoElement, Render, RenderImage, Window, img,
};

const FRAME_COUNTS: [usize; 2] = [25, 100];

/// Repeats an animation of 25 frames, each shown for 40 ms.
fn gif(frame_count: usize) -> Vec<u8> {
    const CAT: &[u8] = include_bytes!("../../gpui/examples/image/black-cat-typing.gif");
    const PALETTE_END: usize = 13 + 256 * 3;

    let (header, frames) = CAT.split_at(PALETTE_END);
    let (trailer, frames) = frames.split_last().unwrap();
    let mut gif = header.to_vec();
    for _ in 0..frame_count / 25 {
        gif.extend(frames);
    }
    gif.push(*trailer);
    gif
}

fn decode(gif: &[u8]) -> RenderImage {
    DefaultImageDecoder
        .decode(gif, None, ImageDecodeLimits::default())
        .unwrap()
        .unwrap()
}

fn print_kept_memory(_: &mut Criterion<BenchMeasurement>) {
    let live_bytes = || bench_metrics::allocation_stats().unwrap().live_bytes();
    for frame_count in FRAME_COUNTS {
        let gif = gif(frame_count);
        let before = live_bytes();
        let image = decode(&gif);
        let kept = live_bytes() - before;
        assert_eq!(image.frame_count(), frame_count);
        eprintln!(
            "A GIF of {:.1} MB with {frame_count} frames keeps {:.1} MB",
            gif.len() as f64 / 1e6,
            kept as f64 / 1e6
        );
    }
}

#[gpui::bench(inputs = FRAME_COUNTS, input_name = "frames", group = "animated_image_load")]
fn load(frame_count: &usize, cx: &mut BenchAppContext) {
    let gif = gif(*frame_count);
    cx.bench_iter(|_| {
        black_box(decode(&gif));
    });
}

struct Player(Arc<RenderImage>);

impl Render for Player {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        img(self.0.clone()).id("animation")
    }
}

/// Takes a second whatever the frames cost, so compare the instructions.
#[gpui::bench(inputs = FRAME_COUNTS, input_name = "frames", group = "animated_image_play")]
fn play_for_a_second(frame_count: &usize, cx: &mut BenchAppContext) {
    let image = Arc::new(decode(&gif(*frame_count)));
    let mut window = cx.add_empty_window();
    window.update(|window, cx| {
        window.replace_root(cx, |_, _| Player(image));
    });
    cx.run_until_idle();
    cx.bench_task(|cx| {
        let executor = cx.background_executor();
        executor.spawn(executor.timer(Duration::from_secs(1)))
    });
}

gpui::bench_group! {
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(5))
        .without_plots();
    targets = print_kept_memory, load, play_for_a_second
}
gpui::bench_main!(benches);
