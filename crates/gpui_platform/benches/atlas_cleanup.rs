use std::{hint::black_box, rc::Rc, sync::Arc, time::Duration};

use gpui::{
    BenchAppContext, BenchWindowContext, Bounds, Context, Corners, ImageFrame, IntoElement, Render,
    RenderImage, Styled, Task, Window, canvas, point, px, size,
};

struct ImagePage(Rc<[Arc<RenderImage>]>);

impl Render for ImagePage {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let images = self.0.clone();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                for (i, image) in images.iter().enumerate() {
                    let origin = point(px((i % 10 * 64) as f32), px((i / 10 * 64) as f32));
                    let bounds = Bounds::new(origin, size(px(64.), px(64.)));
                    window
                        .paint_image(bounds, bounds, Corners::default(), image.clone(), 0, false)
                        .unwrap();
                }
            },
        )
        .size_full()
    }
}

fn show_page(page: &[Arc<RenderImage>], window: &mut BenchWindowContext, cx: &mut BenchAppContext) {
    window.update(|window, cx| {
        window.replace_root(cx, |_, _| ImagePage(page.into()));
    });
    cx.run_until_idle();
    window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        assert_eq!(counts.polychrome_sprites, page.len());
    });
}

fn scroll_to_end(
    count: usize,
    window: &mut BenchWindowContext,
    cx: &mut BenchAppContext,
) -> Vec<Arc<RenderImage>> {
    assert!(!cfg!(debug_assertions), "use cargo bench");
    let images = (0..count)
        .map(|index| {
            let pixels = [index as u8, (index >> 8) as u8, 0, 255].repeat(64 * 64);
            let frame = ImageFrame::from_bgra(64, 64, pixels, Duration::ZERO).unwrap();
            Arc::new(RenderImage::from_frames([frame]))
        })
        .collect::<Vec<_>>();
    window.simulate_resize(size(px(640.), px(640.)));
    for page in images.chunks(100) {
        show_page(page, window, cx);
    }
    images
}

#[gpui::bench(inputs = [100usize, 10_000], input_name = "images", group = "atlas_cleanup_100_updates")]
fn updates_after_scroll(count: &usize, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    let images = scroll_to_end(*count, &mut window, cx);
    cx.bench_iter(|cx| {
        for _ in 0..100 {
            cx.update(|_| ());
        }
    });
    black_box(&images);
}

#[gpui::bench(inputs = [100usize, 10_000], input_name = "images", group = "atlas_cleanup_redraw")]
fn redraw_after_scroll(count: &usize, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    let images = scroll_to_end(*count, &mut window, cx);
    cx.bench_iter(|_| {
        window.update(|window, cx| window.draw(cx).clear(cx));
    });
    window.update(|window, _| {
        let counts = window.rendered_scene().primitive_counts();
        assert_eq!(counts.polychrome_sprites, 100);
    });
    black_box(&images);
}

#[gpui::bench(inputs = [10_000usize], input_name = "images", group = "atlas_cleanup_scroll")]
fn scroll_one_page(count: &usize, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    let images = scroll_to_end(*count, &mut window, cx);
    let mut pages = images.chunks_exact(100).cycle();
    cx.bench_iter(|cx| {
        show_page(pages.next().unwrap(), &mut window, cx);
    });
}

#[gpui::bench(inputs = [1_000usize, 3_000], input_name = "images", group = "atlas_cleanup_drop_svg_images")]
fn drop_svg_images(count: &usize, cx: &mut BenchAppContext) {
    let mut window = cx.add_empty_window();
    window.simulate_resize(size(px(640.), px(640.)));
    let renderer = cx.read(|cx| cx.svg_renderer());
    cx.bench_batched_task(
        |cx| {
            let images = (0..*count)
                .map(|_| {
                    let icon = br#"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><circle cx="32" cy="32" r="30"/></svg>"#;
                    renderer.render_single_frame(icon, 1.0).unwrap()
                })
                .collect::<Vec<_>>();
            for page in images.chunks(100) {
                show_page(page, &mut window, cx);
            }
            show_page(&[], &mut window, cx);
            images
        },
        |images, cx| {
            cx.update(|cx| {
                for image in images.iter() {
                    cx.drop_image(image.clone(), None);
                }
            });
            Task::ready(())
        },
    );
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(400))
        .measurement_time(Duration::from_secs(1))
        .without_plots();
    targets = updates_after_scroll, redraw_after_scroll, scroll_one_page, drop_svg_images
}
gpui::bench_main!(benches);
