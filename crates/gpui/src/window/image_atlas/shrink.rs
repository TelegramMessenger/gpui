//! Smaller tiles for images that are drawn at most half as large as they are.
//!
//! A sprite reads its tile once for each pixel, between four texels. If more texels than that fall
//! on a pixel, the others are skipped, so thin lines break up, and shimmer when the image moves.
//! A still image is therefore stored with its sides halved as often as its drawn size allows.

use super::{ImageTileKey, WindowImageAtlasCache, premultiply};
use crate::{
    App, AtlasKey, AtlasTile, DevicePixels, EntityId, ImageId, PlatformAtlas, RenderImage,
    RenderImageParams, Size, Task, Window,
};
use gpui_util::{ResultExt, collections::FxHashSet};
use std::{
    borrow::Cow,
    sync::{Arc, Weak},
    time::Duration,
};

/// An image of at most this many pixels, such as an avatar, is shrunk while it's painted. That
/// takes up to about a millisecond, and its full-size tile is never uploaded.
const MAX_PIXELS_SHRUNK_IN_PAINT: i32 = 640 * 640;

/// How long a larger image has to be shown before it's shrunk. Each frame of a video is a new
/// image that is gone by then.
const LARGE_IMAGE_DELAY: Duration = Duration::from_millis(100);

/// A still image with both sides halved `level` times.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::window) struct ShrunkImageKey {
    pub(super) image_id: ImageId,
    level: u32,
}

/// An image that is drawn from a tile of another size until the right one is ready.
pub(super) struct ShrinkRequest {
    image: Weak<RenderImage>,
    /// The level the image was last drawn at.
    level: u32,
    /// Whether the full-size tile was uploaded only now, to have something to draw.
    is_new: bool,
    /// The views to draw again with the right tile.
    views: FxHashSet<EntityId>,
    task: Option<Task<()>>,
}

impl WindowImageAtlasCache {
    /// The level that an image is still drawn at after [`LARGE_IMAGE_DELAY`].
    fn level_after_delay(&mut self, image_id: ImageId) -> Option<u32> {
        let tile = self.resident_tiles.get(&tile_key(image_id, 0));
        if tile.is_some_and(|tile| tile.last_used_frame == self.frame_counter) {
            return Some(self.shrink_requests.get(&image_id)?.level);
        }
        self.shrink_requests.remove(&image_id);
        None
    }
}

impl Window {
    /// The tile for a still image that is drawn at most half as large as it is, or another tile
    /// of the image until that one is ready. `None` stands for the full-size tile.
    pub(super) fn shrunk_image(
        &mut self,
        image: &Arc<RenderImage>,
        frame_index: usize,
        drawn_size: Size<DevicePixels>,
    ) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
        let size = image.size(frame_index);
        let level = shrink_level(size, drawn_size);
        let sprite_atlas = self.sprite_atlas.as_ref();
        if level == 0
            || image.frame_count() > 1
            || size.width.max(size.height).0 >> level > sprite_atlas.max_texture_dimension().0
        {
            return None;
        }
        let cache = &mut self.image_atlas_cache;
        let mut resident = |level| cache.resident_tile(tile_key(image.id, level), sprite_atlas);
        if let Some(tile) = resident(level) {
            return Some(tile);
        }
        let finer = (0..level).rev().find_map(&mut resident);
        let is_small = size.width.0.saturating_mul(size.height.0) <= MAX_PIXELS_SHRUNK_IN_PAINT;
        if finer.is_none() && is_small {
            return insert_shrunk(image.id, level, shrink(image, level), sprite_atlas);
        }
        // While a large image grows, it's stretched for a few frames instead of uploading all of it.
        let stand_in = finer.or_else(|| resident(level + 1));
        let request = cache
            .shrink_requests
            .entry(image.id)
            .or_insert_with(|| ShrinkRequest {
                image: Arc::downgrade(image),
                level,
                is_new: stand_in.is_none(),
                views: FxHashSet::default(),
                task: None,
            });
        request.level = level;
        request.views.extend(self.rendered_entity_stack.last());
        stand_in
    }

    /// Starts to shrink the images that this frame drew from a tile of another size.
    pub(in crate::window) fn start_image_shrinks(&mut self, cx: &App) {
        let window = self.handle;
        for (&image_id, request) in &mut self.image_atlas_cache.shrink_requests {
            if request.task.is_some() {
                continue;
            }
            let executor = cx.background_executor().clone();
            let (image, mut level) = (request.image.clone(), request.level);
            let is_new = request.is_new;
            request.task = Some(cx.spawn(async move |cx| {
                if is_new {
                    executor.timer(LARGE_IMAGE_DELAY).await;
                    let current = window.update(cx, |_, window, _| {
                        window.image_atlas_cache.level_after_delay(image_id)
                    });
                    let Ok(Some(current)) = current else {
                        return;
                    };
                    level = current;
                }
                let shrunk = executor
                    .spawn(async move { Some(shrink(&*image.upgrade()?, level)) })
                    .await;
                window
                    .update(cx, |_, window, cx| {
                        window.finish_image_shrink(image_id, level, shrunk, cx);
                    })
                    .ok();
            }));
        }
    }

    fn finish_image_shrink(
        &mut self,
        image_id: ImageId,
        level: u32,
        shrunk: Option<(Size<DevicePixels>, Vec<u8>)>,
        cx: &mut App,
    ) {
        let sprite_atlas = self.sprite_atlas.as_ref();
        let cache = &mut self.image_atlas_cache;
        let Some(request) = cache.shrink_requests.remove(&image_id) else {
            return;
        };
        let (Some(image), Some(shrunk)) = (request.image.upgrade(), shrunk) else {
            return;
        };
        let key = tile_key(image_id, level);
        if cache.resident_tile(key, sprite_atlas).is_none() {
            let Some((key, params, tile)) = insert_shrunk(image_id, level, shrunk, sprite_atlas)
            else {
                return;
            };
            cache.record_tile(&image, key, params, sprite_atlas, tile);
        }
        for view in request.views {
            cx.notify(view);
        }
    }
}

/// The tile of a still image whose sides were halved `level` times.
fn tile_key(image_id: ImageId, level: u32) -> ImageTileKey {
    if level == 0 {
        ImageTileKey::Frame(RenderImageParams {
            image_id,
            frame_index: 0,
        })
    } else {
        ImageTileKey::Shrunk(ShrunkImageKey { image_id, level })
    }
}

fn insert_shrunk(
    image_id: ImageId,
    level: u32,
    (size, bytes): (Size<DevicePixels>, Vec<u8>),
    sprite_atlas: &dyn PlatformAtlas,
) -> Option<(ImageTileKey, RenderImageParams, AtlasTile)> {
    let params = RenderImageParams {
        image_id: ImageId::next(),
        frame_index: 0,
    };
    let tile = sprite_atlas
        .get_or_insert_with(AtlasKey::from(params), &mut || {
            Ok(Some((size, Cow::Borrowed(&bytes))))
        })
        .log_err()
        .flatten()?;
    Some((tile_key(image_id, level), params, tile))
}

/// How often both sides of an image can be halved without getting smaller than it's drawn.
fn shrink_level(size: Size<DevicePixels>, drawn_size: Size<DevicePixels>) -> u32 {
    // An image that grows from nothing doesn't need a tile for each of its first sizes.
    const MIN_SIDE: i32 = 8;
    let halvings = |side: DevicePixels, drawn: DevicePixels| {
        (side.0 / drawn.0.max(MIN_SIDE))
            .checked_ilog2()
            .unwrap_or(0)
    };
    halvings(size.width, drawn_size.width).min(halvings(size.height, drawn_size.height))
}

/// Averages the pixels of a still image into one with both sides halved `level` times, in
/// premultiplied BGRA.
fn shrink(image: &RenderImage, level: u32) -> (Size<DevicePixels>, Vec<u8>) {
    let size = image.size(0).map(|side| side.0 as usize);
    let shrunk = size.map(|side| side >> level);
    // If a side can't be halved evenly, some of the averaged blocks are a pixel longer.
    let edges = |side: usize, shrunk: usize| -> Vec<usize> {
        (0..=shrunk).map(|index| index * side / shrunk).collect()
    };
    let columns = edges(size.width, shrunk.width);
    let rows = edges(size.height, shrunk.height);

    let row_len = size.width * 4;
    let pixels = image.as_bytes(0).unwrap_or_default();
    let mut column_sums = vec![[0u32; 4]; size.width];
    let mut output = vec![[0; 4]; shrunk.width * shrunk.height];
    for (output, rows) in output.chunks_exact_mut(shrunk.width).zip(rows.windows(2)) {
        column_sums.fill([0; 4]);
        for row in pixels[rows[0] * row_len..rows[1] * row_len].chunks_exact(row_len) {
            let mut row = Cow::Borrowed(row);
            if !image.is_premultiplied(0) {
                row = premultiply(row);
            }
            for (sum, channel) in column_sums.as_flattened_mut().iter_mut().zip(row.iter()) {
                *sum += u32::from(*channel);
            }
        }
        for (pixel, columns) in output.iter_mut().zip(columns.windows(2)) {
            let count = ((rows[1] - rows[0]) * (columns[1] - columns[0])) as u32;
            let mut sums = [count / 2; 4];
            for column in &column_sums[columns[0]..columns[1]] {
                for (sum, channel) in sums.iter_mut().zip(column) {
                    *sum += channel;
                }
            }
            *pixel = if count.is_power_of_two() {
                sums.map(|sum| (sum >> count.trailing_zeros()) as u8)
            } else {
                sums.map(|sum| (sum / count) as u8)
            };
        }
    }
    let size = shrunk.map(|side| DevicePixels(side as i32));
    (size, output.into_flattened())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppContext as _, Bounds, Context, Corners, Entity, ImageFrame, IntoElement,
        ParentElement as _, Pixels, Render, StyleRefinement, Styled as _, TestAppContext,
        VisualTestContext, canvas, div, img, px, size,
    };

    /// Shows an image at a size in device pixels, in a view that is only painted when it changes.
    struct Picture {
        image: Arc<RenderImage>,
        size: Size<Pixels>,
    }

    impl Render for Picture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let (image, size) = (self.image.clone(), self.size);
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let bounds = Bounds::new(bounds.origin, size);
                    window
                        .paint_image(bounds, bounds, Corners::default(), image, 0, false)
                        .unwrap();
                },
            )
        }
    }

    struct Avatar(Arc<RenderImage>);

    impl Render for Avatar {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            img(self.0.clone()).w(px(80. / window.scale_factor()))
        }
    }

    struct Root(Entity<Picture>);

    impl Render for Root {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let style = StyleRefinement::default().w(px(2000.)).h(px(2000.));
            div().size_full().child(self.0.clone().cached(style))
        }
    }

    const SMALL: (u32, u32) = (160, 120);
    const LARGE: (u32, u32) = (1600, 1200);

    fn still(size: (u32, u32)) -> Arc<RenderImage> {
        Arc::new(RenderImage::for_test(1, size.0, size.1))
    }

    fn open_window(
        image: Arc<RenderImage>,
        cx: &mut TestAppContext,
    ) -> (Entity<Picture>, &mut VisualTestContext) {
        let (root, cx) = cx.add_window_view(|_, cx| {
            Root(cx.new(|_| Picture {
                image,
                size: size(px(0.), px(0.)),
            }))
        });
        cx.simulate_scale_factor_change(1.);
        let view = root.read_with(cx, |root, _| root.0.clone());
        (view, cx)
    }

    fn resize(view: &Entity<Picture>, (width, height): (f32, f32), cx: &mut VisualTestContext) {
        view.update(cx, |view, cx| {
            view.size = size(px(width), px(height));
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    /// Draws the image at this size, and returns the size of the tile it's drawn from.
    fn draw(view: &Entity<Picture>, size: (f32, f32), cx: &mut VisualTestContext) -> (i32, i32) {
        resize(view, size, cx);
        shown_tile(cx)
    }

    fn shown_tile(cx: &mut VisualTestContext) -> (i32, i32) {
        cx.update(|window, _| {
            let sprite = window.rendered_frame.scene.polychrome_sprites[0];
            let size = sprite.tile.bounds.size;
            (size.width.0, size.height.0)
        })
    }

    /// The levels of the image's tiles in the atlas.
    fn stored_levels(cx: &mut VisualTestContext) -> Vec<u32> {
        cx.update(|window, _| {
            let keys = window.image_atlas_cache.resident_tiles.keys();
            let mut levels: Vec<_> = keys
                .map(|key| match key {
                    ImageTileKey::Shrunk(key) => key.level,
                    _ => 0,
                })
                .collect();
            levels.sort();
            levels
        })
    }

    #[gpui::test]
    fn images_are_halved_as_often_as_their_size_allows(cx: &mut TestAppContext) {
        let (view, cx) = open_window(still(SMALL), cx);
        for (drawn, stored) in [
            ((320., 240.), (160, 120)),
            ((160., 120.), (160, 120)),
            ((81., 60.75), (160, 120)),
            ((80., 60.), (80, 60)),
            ((80.9, 60.7), (80, 60)),
            ((41., 30.), (80, 60)),
            ((40., 30.), (40, 30)),
            // A squeezed image keeps the detail of its long side.
            ((160., 30.), (160, 120)),
            ((20., 120.), (160, 120)),
            ((1., 1.), (20, 15)),
        ] {
            view.update(cx, |view, _| view.image = still(SMALL));
            assert_eq!(draw(&view, drawn, cx), stored, "drawn at {drawn:?}");
        }
        view.update(cx, |view, _| view.image = still((101, 75)));
        assert_eq!(draw(&view, (25., 18.), cx), (25, 18));

        // At half its width, this image is 60.5 pixels high.
        let (_, cx) = cx.add_window_view(|_, _| Avatar(still((160, 121))));
        assert_eq!(shown_tile(cx), (80, 60));
    }

    #[gpui::test]
    fn a_large_image_is_shrunk_in_the_background(cx: &mut TestAppContext) {
        let (view, cx) = open_window(still(LARGE), cx);
        cx.update(|window, _| window.set_max_inactive_image_atlas_bytes(0));
        assert_eq!(draw(&view, (400., 300.), cx), (1600, 1200));

        // Other frames in the meantime don't delay it any further.
        cx.executor()
            .advance_clock(LARGE_IMAGE_DELAY - Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(draw(&view, (400., 300.), cx), (1600, 1200));

        // The new tile draws the view again, which releases the old one.
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert_eq!(shown_tile(cx), (400, 300));
        assert_eq!(stored_levels(cx), [2]);
    }

    #[gpui::test]
    fn an_image_on_screen_is_resized_in_the_background(cx: &mut TestAppContext) {
        for (size, is_large) in [(SMALL, false), (LARGE, true)] {
            let (view, cx) = open_window(still(size), cx);
            let at = |level: u32| ((size.0 >> level) as f32, (size.1 >> level) as f32);
            let tile = |level: u32| ((size.0 >> level) as i32, (size.1 >> level) as i32);
            assert_eq!(draw(&view, at(0), cx), tile(0));

            // Until the tile is ready, a finer one is drawn. Two sizes only take one step here.
            for level in 1..=3 {
                assert_eq!(draw(&view, at(level), cx), tile(level - 1));
                assert_eq!(draw(&view, at(level), cx), tile(level - 1));
                cx.run_until_parked();
                assert_eq!(shown_tile(cx), tile(level));
            }
            assert_eq!(stored_levels(cx), [0, 1, 2, 3]);

            // Without a finer tile, a large image is stretched, and a small one shrunk at once.
            cx.update(|window, _| window.set_max_inactive_image_atlas_bytes(0));
            draw(&view, at(3), cx);
            assert_eq!(stored_levels(cx), [3]);
            assert_eq!(
                draw(&view, at(2), cx),
                if is_large { tile(3) } else { tile(2) }
            );
            cx.run_until_parked();
            assert_eq!(shown_tile(cx), tile(2));
            assert_eq!(draw(&view, at(0), cx), tile(0));
        }
    }

    #[gpui::test]
    fn a_size_is_stored_once(cx: &mut TestAppContext) {
        let (view, cx) = open_window(still(SMALL), cx);
        cx.update(|window, _| window.set_max_inactive_image_atlas_bytes(0));
        let tile = |cx: &mut VisualTestContext| {
            cx.update(|window, _| window.rendered_frame.scene.polychrome_sprites[0].tile)
        };
        draw(&view, (160., 120.), cx);

        // The background shrinks this image, but it's gone for a frame and then shrunk at once.
        assert_eq!(draw(&view, (80., 60.), cx), (160, 120));
        resize(&view, (0., 0.), cx);
        assert_eq!(draw(&view, (80., 60.), cx), (80, 60));
        let shrunk = tile(cx);
        cx.run_until_parked();
        assert_eq!(tile(cx), shrunk);
    }

    #[gpui::test]
    fn images_shown_for_a_short_time_are_not_shrunk(cx: &mut TestAppContext) {
        let video: Vec<_> = (0..4).map(|_| still(LARGE)).collect();
        let (view, cx) = open_window(video[0].clone(), cx);
        for frame in &video {
            view.update(cx, |view, _| view.image = frame.clone());
            assert_eq!(draw(&view, (400., 300.), cx), (1600, 1200));
            cx.executor()
                .advance_clock(LARGE_IMAGE_DELAY - Duration::from_millis(1));
            cx.run_until_parked();
        }
        assert_eq!(stored_levels(cx), [0, 0, 0, 0]);
        cx.update(|window, _| {
            let requests = &window.image_atlas_cache.shrink_requests;
            assert!(requests.keys().eq([&video[3].id]));
        });
    }

    #[gpui::test]
    fn an_image_is_shrunk_to_its_latest_size(cx: &mut TestAppContext) {
        let (view, cx) = open_window(still(LARGE), cx);
        for width in [8., 80., 800.] {
            assert_eq!(draw(&view, (width, width * 0.75), cx), (1600, 1200));
        }
        cx.executor().advance_clock(LARGE_IMAGE_DELAY);
        cx.run_until_parked();
        assert_eq!(stored_levels(cx), [0, 1]);
    }

    #[gpui::test]
    fn animated_images_keep_their_size(cx: &mut TestAppContext) {
        let (view, cx) = open_window(Arc::new(RenderImage::for_test(2, 160, 120)), cx);
        assert_eq!(draw(&view, (40., 30.), cx), (160, 120));
        assert_eq!(stored_levels(cx), [0]);
    }

    #[gpui::test]
    fn dropped_images_leave_no_shrunk_tiles(cx: &mut TestAppContext) {
        for (width, height) in [SMALL, LARGE] {
            let image = still((width, height));
            let (view, cx) = open_window(image.clone(), cx);
            let has_tile = |window: &mut Window, _: &mut App| window.has_image_atlas_entry(&image);
            let quarter = (width as f32 / 4., height as f32 / 4.);

            // A tile that is still painted stays until it isn't.
            draw(&view, quarter, cx);
            cx.executor().advance_clock(LARGE_IMAGE_DELAY);
            cx.run_until_parked();
            assert_eq!(shown_tile(cx).0 as u32, width / 4);
            cx.update(|window, _| window.drop_image(image.clone()).unwrap());
            assert!(cx.update(has_tile));
            resize(&view, (0., 0.), cx);
            assert_eq!(stored_levels(cx), [0; 0]);

            // A tile isn't stored any more if its image is dropped before it's ready.
            draw(&view, (width as f32, height as f32), cx);
            draw(&view, quarter, cx);
            resize(&view, (0., 0.), cx);
            cx.update(|window, _| window.drop_image(image.clone()).unwrap());
            cx.run_until_parked();
            assert!(!cx.update(has_tile));
        }
    }

    #[test]
    fn shrinking_averages_premultiplied_colors() {
        const CLEAR: [u8; 4] = [0; 4];
        let halve = |width: usize, pixels: &[[u8; 4]], premultiplied: bool| {
            let height = (pixels.len() / width) as u32;
            let bytes = pixels.as_flattened().to_vec();
            let image = if premultiplied {
                crate::BgraImage::keep_premultiplied(width as u32, height, bytes)
            } else {
                crate::BgraImage::from_bgra(width as u32, height, bytes)
            };
            let frame = ImageFrame {
                image: image.unwrap(),
                delay: Duration::ZERO,
            };
            shrink(&RenderImage::from_frames([frame]), 1).1
        };

        let opaque = [
            [
                [10, 20, 30, 255],
                [20, 40, 60, 255],
                [0, 0, 0, 255],
                [1, 2, 3, 255],
            ],
            [
                [30, 60, 90, 255],
                [40, 80, 120, 255],
                [0, 1, 1, 255],
                [0, 0, 1, 255],
            ],
        ];
        let expected = [[25, 50, 75, 255], [0, 1, 1, 255]];
        assert_eq!(
            halve(4, opaque.as_flattened(), false),
            expected.as_flattened()
        );

        // Clear pixels don't tint their neighbors.
        let straight = [[0, 0, 255, 255], [255, 0, 0, 0], [0, 200, 0, 128], CLEAR];
        let premultiplied = [[0, 0, 255, 255], CLEAR, [0, 100, 0, 128], CLEAR];
        assert_eq!(halve(2, &straight, false), [0, 25, 64, 96]);
        assert_eq!(halve(2, &premultiplied, true), [0, 25, 64, 96]);

        // All pixels count if a side can't be halved evenly.
        let row = [0, 50, 100, 150, 200].map(|blue| [blue, 255, 0, 255]);
        let expected = [[[25, 255, 0, 255], [150, 255, 0, 255]]; 2];
        assert_eq!(
            halve(5, [row; 5].as_flattened(), false),
            expected.as_flattened().as_flattened()
        );
    }
}
