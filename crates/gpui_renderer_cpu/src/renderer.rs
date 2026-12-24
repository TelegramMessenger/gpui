use std::rc::Rc;

#[cfg(not(gpui_frame_damage))]
use crate::damage::FrameDamage;
use crate::{DamageRegion, MAX_DAMAGE_REGIONS};
use gpui::{
    BackgroundKind, Bounds, ContentMask, Corners, Edges, PrimitiveBatch, Quad, ScaledPixels, Scene,
};
#[cfg(gpui_frame_damage)]
use gpui::{FrameDamage, FrameTarget, PaintedFrame};
use smallvec::SmallVec;

use crate::{
    Canvas, CpuAtlas, glyph::Glyphs, image, path::Paths, quad, shadow::Shadows, shape::Shapes,
    underline,
};

/// Draws scenes on the processor.
///
/// It keeps no pixels: the caller owns the memory of its window and passes it to
/// [`draw`](Self::draw). On platforms without GPUI frame damage tracking, mixed
/// scenes are drawn in full and only single-buffered quad scenes update incrementally.
#[derive(Default)]
pub struct CpuRenderer {
    atlas: Rc<CpuAtlas>,
    damage: FrameDamage,
    #[cfg(gpui_frame_damage)]
    shown: Option<PaintedFrame>,
    glyphs: Glyphs,
    shapes: Shapes,
    shadows: Shadows,
    paths: Paths,
    /// The pixels under the scene.
    pub(crate) background: u32,
    #[cfg(gpui_custom_passes)]
    skipped_custom_passes: bool,
}

impl CpuRenderer {
    /// The glyphs and images that scenes refer to.
    pub fn sprite_atlas(&self) -> &Rc<CpuAtlas> {
        &self.atlas
    }

    /// Sets the order of the display's subpixels.
    pub fn set_subpixel_layout(&mut self, is_bgr: bool) {
        self.glyphs.is_bgr = is_bgr;
        self.forget();
    }

    /// Makes the next frames draw everything, because the contents of the caller's memory are
    /// unknown.
    pub fn forget(&mut self) {
        #[cfg(gpui_frame_damage)]
        {
            self.damage.reset();
            self.shown = None;
        }
        #[cfg(not(gpui_frame_damage))]
        {
            self.damage = FrameDamage::default();
        }
    }

    /// Whether the last frame looks like `scene`, so that drawing it would change nothing.
    pub fn shows(&self, scene: &Scene) -> bool {
        #[cfg(not(gpui_frame_damage))]
        {
            self.damage.matches(scene)
        }
        #[cfg(gpui_frame_damage)]
        {
            !self.atlas.changed_since_frame()
                && self
                    .shown
                    .as_ref()
                    .is_some_and(|shown| shown.matches(scene))
        }
    }

    /// Draws what `canvas` doesn't show yet and returns the regions that changed in it.
    ///
    /// `age` is how many frames ago `canvas` was last drawn: 1 for a single canvas, 2 for two
    /// that take turns. It has to stay the same until [`forget`](Self::forget).
    pub fn draw(
        &mut self,
        scene: &Scene,
        mut canvas: Canvas<'_>,
        age: usize,
    ) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        let size = canvas.size();
        #[cfg(not(gpui_frame_damage))]
        let regions = self.damage.advance(
            scene,
            DamageRegion {
                left: 0,
                top: 0,
                right: size.width.0,
                bottom: size.height.0,
            },
            age,
        );
        #[cfg(gpui_frame_damage)]
        let regions = {
            let target = FrameTarget {
                width: size.width.0 as u32,
                height: size.height.0 as u32,
                clear_color: [0.0; 4],
            };
            let damage = self
                .damage
                .advance(scene, &self.atlas.take_changes(), target, age);
            damage.separate_regions()
        };
        for &region in &regions {
            self.draw_region(scene, &mut canvas, region);
        }
        #[cfg(gpui_frame_damage)]
        {
            let mut shown = self.shown.take().unwrap_or_default();
            if shown.record(scene) {
                self.shown = Some(shown);
            }
        }
        regions
    }

    fn draw_region(&mut self, scene: &Scene, canvas: &mut Canvas<'_>, region: DamageRegion) {
        if region.is_empty() {
            return;
        }
        let start = self.last_opaque_cover(scene, region);
        if start.is_none() {
            for (_, row) in canvas.rows(region) {
                row.fill(self.background);
            }
        }
        let tiles = self.atlas.tiles();
        for (batch_index, batch) in scene.batches().enumerate() {
            if let Some((start_batch, _)) = start
                && batch_index < start_batch
            {
                continue;
            }
            match batch {
                PrimitiveBatch::Shadows(range) => {
                    for shadow in &scene.shadows[range] {
                        self.shadows.draw(shadow, &mut self.shapes, canvas, region);
                    }
                }
                PrimitiveBatch::Quads(range) => {
                    let first = match start {
                        Some((start_batch, start_quad)) if batch_index == start_batch => start_quad,
                        _ => range.start,
                    };
                    for quad in &scene.quads[first..range.end] {
                        quad::draw(quad, &mut self.shapes, canvas, region);
                    }
                }
                PrimitiveBatch::Paths(range) => {
                    for path in &scene.paths[range] {
                        self.paths.draw(path, canvas, region);
                    }
                }
                PrimitiveBatch::Underlines(range) => {
                    for underline in &scene.underlines[range] {
                        underline::draw(underline, canvas, region);
                    }
                }
                PrimitiveBatch::MonochromeSprites { range, .. } => {
                    for sprite in &scene.monochrome_sprites[range] {
                        self.glyphs.draw_monochrome(sprite, &tiles, canvas, region);
                    }
                }
                PrimitiveBatch::SubpixelSprites { range, .. } => {
                    for sprite in &scene.subpixel_sprites[range] {
                        self.glyphs.draw_subpixel(sprite, &tiles, canvas, region);
                    }
                }
                PrimitiveBatch::PolychromeSprites { range, .. } => {
                    for sprite in &scene.polychrome_sprites[range] {
                        image::draw(sprite, &tiles, &mut self.shapes, canvas, region);
                    }
                }
                #[cfg(gpui_custom_passes)]
                PrimitiveBatch::Customs(_) => {
                    if !std::mem::replace(&mut self.skipped_custom_passes, true) {
                        log::warn!("custom passes need a GPU, so they are not drawn");
                    }
                }
                // Only macOS has surfaces and composes native views.
                PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
            }
        }
    }

    /// Finds the last opaque, unbordered, sharp-cornered quad that overwrites every pixel of
    /// `region`, so `draw_region` can skip the background clear and all earlier occluded layers.
    fn last_opaque_cover(&self, scene: &Scene, region: DamageRegion) -> Option<(usize, usize)> {
        let mut cover = None;
        for (batch_index, batch) in scene.batches().enumerate() {
            match batch {
                PrimitiveBatch::Quads(range) => {
                    for quad_index in (range.start..range.end).rev() {
                        if quad_covers_region_opaquely(&scene.quads[quad_index], region) {
                            cover = Some((batch_index, quad_index));
                            break;
                        }
                    }
                }
                #[cfg(gpui_custom_passes)]
                PrimitiveBatch::Customs(_) if !self.skipped_custom_passes => break,
                PrimitiveBatch::Shadows(_)
                | PrimitiveBatch::Paths(_)
                | PrimitiveBatch::Underlines(_)
                | PrimitiveBatch::MonochromeSprites { .. }
                | PrimitiveBatch::SubpixelSprites { .. }
                | PrimitiveBatch::PolychromeSprites { .. }
                | PrimitiveBatch::Surfaces(_)
                | PrimitiveBatch::NativeViews(_) => {}
                #[cfg(gpui_custom_passes)]
                PrimitiveBatch::Customs(_) => {}
            }
        }
        cover
    }
}

fn quad_covers_region_opaquely(quad: &Quad, region: DamageRegion) -> bool {
    if quad.border_widths != Edges::default() || quad.corner_radii != Corners::default() {
        return false;
    }
    let is_opaque = match quad.background.kind() {
        BackgroundKind::Solid(color) => color.a >= 1.0,
        BackgroundKind::LinearGradient { stops, .. } => {
            stops[0].color.a >= 1.0 && stops[1].color.a >= 1.0
        }
        BackgroundKind::PatternSlash { .. } | BackgroundKind::Checkerboard { .. } => false,
    };
    is_opaque && covered(&quad.bounds, &quad.content_mask, region) == region
}

/// The pixels of `region` whose centers are inside `bounds` and `mask`.
///
/// Like graphics hardware, this rounds edges to 1/256 of a pixel. So two edges that are at the
/// same place but for a rounding error leave no gap.
pub(crate) fn covered(
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    region: DamageRegion,
) -> DamageRegion {
    let edges = |bounds: &Bounds<ScaledPixels>| {
        let Bounds { origin, size } = bounds;
        let [left, top] = [origin.x.as_f32(), origin.y.as_f32()];
        [
            left,
            top,
            left + size.width.as_f32(),
            top + size.height.as_f32(),
        ]
    };
    let ([left, top, right, bottom], mask) = (edges(bounds), edges(&mask.bounds));
    let [left, top, right, bottom] = [
        left.max(mask[0]),
        top.max(mask[1]),
        right.min(mask[2]),
        bottom.min(mask[3]),
    ]
    .map(first_center);
    DamageRegion {
        left: left.max(region.left),
        top: top.max(region.top),
        right: right.min(region.right),
        bottom: bottom.min(region.bottom),
    }
}

/// The first pixel whose center isn't before `position`.
fn first_center(position: f32) -> i32 {
    // Between 2^15 and 2^16, the last bit of an `f32` is 1/256, so an addition rounds without a
    // call into the math library. No canvas is larger than the range that is left.
    const OFFSET: f32 = 33792.0;
    let position = position.clamp(-1000.0, 30000.0) + OFFSET;
    let fixed = position.to_bits() as i32 - OFFSET.to_bits() as i32;
    (fixed + 127) >> 8
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, Result};
    use gpui::{
        AtlasKey, AtlasTile, DevicePixels, FontId, GlyphId, Hsla, ImageId, Pixels,
        PlatformAtlas as _, Point, PolychromeSprite, Primitive, Quad, RenderGlyphParams,
        RenderImageParams, SubpixelSprite, TransformationMatrix, point, size,
    };

    #[cfg(gpui_changing_scene)]
    use gpui::ChangingScene;
    #[cfg(gpui_custom_passes)]
    use gpui::{MonochromeSprite, PaintCustom, RenderSvgParams, test_effects};

    const SIDE: usize = 128;

    fn square(x: f32, y: f32, side: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(x.into(), y.into()),
            size: size(side.into(), side.into()),
        }
    }

    fn quad(bounds: Bounds<ScaledPixels>, color: Hsla) -> Primitive {
        Primitive::from(Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: color.into(),
            ..Quad::default()
        })
    }

    fn scene(primitives: impl IntoIterator<Item = Primitive>) -> Scene {
        let mut scene = Scene::default();
        for primitive in primitives {
            scene.insert_primitive(primitive);
        }
        scene.finish();
        scene
    }

    fn image_key(id: usize) -> AtlasKey {
        AtlasKey::Image(RenderImageParams {
            image_id: ImageId(id),
            frame_index: 0,
        })
    }

    /// Adds a tile of 4 × 4 pixels that all have the same `texel`.
    fn insert(renderer: &CpuRenderer, key: AtlasKey, texel: &[u8]) -> Result<AtlasTile> {
        let extent = size(DevicePixels(4), DevicePixels(4));
        renderer
            .sprite_atlas()
            .get_or_insert_with(key, &mut || Ok(Some((extent, texel.repeat(16).into()))))?
            .context("the atlas has no tile")
    }

    fn image(tile: AtlasTile, bounds: Bounds<ScaledPixels>) -> Primitive {
        Primitive::from(PolychromeSprite {
            order: 0,
            #[cfg(gpui_corner_curve)]
            corner_curve: Default::default(),
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds,
            content_mask: ContentMask { bounds },
            corner_radii: Default::default(),
        })
    }

    /// Draws a scene over `background` and returns the pixel in the top left corner.
    fn corner_over(background: u32, renderer: &mut CpuRenderer, scene: &Scene) -> u32 {
        let mut pixels = vec![0; SIDE * SIDE];
        renderer.background = background;
        renderer.forget();
        renderer.draw(scene, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        pixels[0]
    }

    #[test]
    fn redrawing_changes_matches_redrawing_everything() -> Result<()> {
        // A window has one buffer, or some that take turns.
        for buffers in 1..=3 {
            let mut renderer = CpuRenderer::default();
            let tile = insert(&renderer, image_key(1), &[40, 90, 200, 255])?;
            #[cfg(gpui_changing_scene)]
            let mut scenes = ChangingScene::new(0x5eed, tile);
            let mut shown = vec![vec![0x1234_5678; SIDE * SIDE]; buffers];
            let mut expected = vec![0; SIDE * SIDE];
            let everything = DamageRegion {
                left: 0,
                top: 0,
                right: SIDE as i32,
                bottom: SIDE as i32,
            };
            for frame in 0..200 {
                #[cfg(gpui_changing_scene)]
                let scene = scenes.next_frame();
                #[cfg(not(gpui_changing_scene))]
                let scene = {
                    let x = ((frame * 17) % SIDE) as f32;
                    let mut primitives = vec![quad(square(x, 4.5, 12.0), gpui::red())];
                    if frame % 5 == 0 {
                        primitives.push(image(tile, square(0.0, x, 20.0)));
                    }
                    scene(primitives)
                };
                let shown = &mut shown[frame % buffers];
                renderer.draw(&scene, Canvas::new(shown, SIDE, SIDE), buffers);
                let mut canvas = Canvas::new(&mut expected, SIDE, SIDE);
                renderer.draw_region(&scene, &mut canvas, everything);
                assert!(
                    *shown == expected,
                    "frame {frame} differs in one of {buffers} buffers"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn only_what_changed_is_drawn_again() {
        let mut renderer = CpuRenderer::default();
        let mut pixels = vec![0; SIDE * SIDE];
        let background = quad(square(0.0, 0.0, SIDE as f32), gpui::white());
        let dot = |x| quad(square(x, 2.0, 2.0), gpui::black());
        let first = scene([background.clone(), dot(2.0)]);
        assert!(!renderer.shows(&first));
        renderer.draw(&first, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert!(renderer.shows(&first));

        // Drawing this pixel again would erase the mark.
        let mark = 0x1234_5678;
        pixels[SIDE * SIDE - 1] = mark;
        let second = scene([background, dot(3.0)]);
        assert!(!renderer.shows(&second));
        let changed = renderer.draw(&second, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert_eq!(changed.len(), 1);
        assert_eq!(
            pixels[2 * SIDE + 2..][..3],
            [0xffff_ffff, 0xff00_0000, 0xff00_0000]
        );
        assert_eq!(pixels[SIDE * SIDE - 1], mark);

        renderer.forget();
        assert!(!renderer.shows(&second));
        renderer.draw(&second, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert_eq!(pixels[SIDE * SIDE - 1], 0xffff_ffff);
    }

    #[test]
    fn sprites_are_redrawn_when_their_atlas_tile_is_replaced() -> Result<()> {
        let mut renderer = CpuRenderer::default();
        let mut pixels = vec![0; SIDE * SIDE];
        let red = insert(&renderer, image_key(1), &[0, 0, 255, 255])?;
        let sprite = scene([image(red, square(0.0, 0.0, 4.0))]);
        renderer.draw(&sprite, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert_eq!(pixels[0], 0xffff_0000);

        renderer.sprite_atlas().remove(&image_key(1));
        let blue = insert(&renderer, image_key(2), &[255, 0, 0, 255])?;
        assert_eq!(red.bounds, blue.bounds, "the atlas should reuse the tile");
        assert!(!renderer.shows(&sprite));
        renderer.draw(&sprite, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert_eq!(pixels[0], 0xff00_00ff);
        Ok(())
    }

    #[test]
    fn sprites_of_a_layer_keep_their_order() -> Result<()> {
        let mut renderer = CpuRenderer::default();
        let red = insert(&renderer, image_key(1), &[0, 0, 255, 255])?;
        let blue = insert(&renderer, image_key(2), &[255, 0, 0, 255])?;
        let bounds = square(0.0, 0.0, 4.0);
        for (tiles, top) in [
            ([red, blue, red], 0xffff_0000),
            ([blue, red, blue], 0xff00_00ff),
        ] {
            let mut scene = Scene::default();
            scene.push_layer();
            for tile in tiles {
                scene.insert_primitive(image(tile, bounds));
            }
            scene.pop_layer();
            scene.finish();
            assert_eq!(corner_over(0, &mut renderer, &scene), top);
        }
        Ok(())
    }

    #[test]
    fn transparent_windows_get_premultiplied_pixels() -> Result<()> {
        let mut renderer = CpuRenderer::default();
        let bounds = square(0.0, 0.0, 4.0);
        let half_red = quad(bounds, gpui::red().opacity(0.5));
        let photo = insert(&renderer, image_key(1), &[255, 0, 0, 51])?;
        for (primitive, over_nothing, over_half_white) in [
            (half_red, 0x8080_0000, 0xc0c0_4040),
            (image(photo, bounds), 0x3300_0033, 0x9966_6699),
        ] {
            let scene = scene([primitive]);
            for (background, expected) in [(0, over_nothing), (0x8080_8080, over_half_white)] {
                let pixel = corner_over(background, &mut renderer, &scene);
                assert_eq!(pixel, expected, "{pixel:#x} instead of {expected:#x}");
            }
        }
        Ok(())
    }

    #[test]
    fn glyphs_follow_the_order_of_the_subpixels() -> Result<()> {
        let mut renderer = CpuRenderer::default();
        let params = RenderGlyphParams {
            font_id: FontId(0),
            glyph_id: GlyphId(1),
            font_size: Pixels::from(16.0),
            subpixel_variant: Point::default(),
            scale_factor: 1.0,
            is_emoji: false,
            subpixel_rendering: true,
            dilation: 0,
        };
        let bounds = square(0.0, 0.0, 4.0);
        // Covers the blue subpixel and nothing else.
        let glyph = scene([Primitive::from(SubpixelSprite {
            order: 0,
            pad: 0,
            tile: insert(&renderer, AtlasKey::Glyph(params), &[255, 0, 0, 0])?,
            bounds,
            content_mask: ContentMask { bounds },
            color: gpui::white(),
            transformation: TransformationMatrix::unit(),
        })]);
        for (is_bgr, expected) in [(false, 0xff00_00ff), (true, 0xffff_0000)] {
            renderer.set_subpixel_layout(is_bgr);
            assert_eq!(corner_over(0xff00_0000, &mut renderer, &glyph), expected);
        }
        Ok(())
    }

    #[test]
    #[cfg(gpui_custom_passes)]
    fn what_needs_a_gpu_is_left_out() -> Result<()> {
        let mut renderer = CpuRenderer::default();
        let bounds = square(0.0, 0.0, 16.0);
        let mask = ContentMask { bounds };
        let effect = test_effects::inversion([0.0, 0.0, 16.0, 16.0], [SIDE as u32; 2]);
        let svg = AtlasKey::Svg(RenderSvgParams {
            path: "icon.svg".into(),
            size: size(DevicePixels(4), DevicePixels(4)),
        });
        let icon = MonochromeSprite {
            order: 0,
            animation: Default::default(),
            tile: insert(&renderer, svg, &[255])?,
            bounds: square(0.0, 0.0, 4.0),
            content_mask: mask,
            color: gpui::blue(),
            transformation: TransformationMatrix::unit(),
        };
        let custom = PaintCustom {
            order: 0,
            bounds,
            content_mask: mask,
            reads_target: false,
            data: Rc::new(()),
        };
        let scene = scene([
            quad(bounds, gpui::red()),
            PaintCustom::backdrop_effect(Rc::new(effect), mask).into(),
            custom.into(),
            icon.into(),
        ]);
        let mut pixels = vec![0; SIDE * SIDE];
        renderer.draw(&scene, Canvas::new(&mut pixels, SIDE, SIDE), 1);
        assert_eq!(pixels[0], 0xff00_00ff);
        assert_eq!(pixels[5], 0xffff_0000);
        Ok(())
    }

    /// An app that zooms in on a circle can make it much larger than the window.
    #[test]
    fn a_huge_circle_does_not_hold_up_the_frame() {
        let (send, frame) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            // The edge of the circle runs through the window from corner to corner.
            let (radius, middle) = (100_000.0, SIDE as f32 / 2.0);
            let origin = middle - radius * (1.0 - std::f32::consts::FRAC_1_SQRT_2);
            let bounds = square(origin, origin, 2.0 * radius);
            let circle = scene([Primitive::from(Quad {
                bounds,
                content_mask: ContentMask { bounds },
                background: gpui::white().into(),
                corner_radii: gpui::Corners::all(radius.into()),
                ..Quad::default()
            })]);
            let mut pixels = vec![0; SIDE * SIDE];
            CpuRenderer::default().draw(&circle, Canvas::new(&mut pixels, SIDE, SIDE), 1);
            send.send(pixels)
        });
        let time = std::time::Duration::from_secs(30);
        let pixels = frame.recv_timeout(time).expect("the frame takes too long");
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[SIDE * SIDE - 1], 0xffff_ffff);
        let inside = pixels.iter().filter(|pixel| **pixel != 0).count();
        assert!(inside.abs_diff(SIDE * SIDE / 2) < 3 * SIDE, "{inside}");
    }

    #[test]
    fn edges_at_the_same_place_leave_no_gap() {
        let whole = DamageRegion {
            left: 0,
            top: 0,
            right: SIDE as i32,
            bottom: SIDE as i32,
        };
        for step in 0..1024 {
            let position = step as f32 / 256.0;
            // Computed in another way, the same edge is a little off.
            let nearly = f32::from_bits((position + 1.0).to_bits() + 3) - 1.0;
            let mask = ContentMask {
                bounds: square(0.0, 0.0, SIDE as f32),
            };
            let before = covered(&square(position - 8.0, 0.0, 8.0), &mask, whole);
            let after = covered(&square(nearly, 0.0, 8.0), &mask, whole);
            assert_eq!(before.right.max(0), after.left, "at {position}");
        }
    }

    #[test]
    fn opaque_occluders_skip_covered_layers_and_match_full_redraw() {
        let full = square(0.0, 0.0, SIDE as f32);
        let panel = square(16.0, 16.0, 96.0);
        let inner = square(32.0, 32.0, 32.0);

        let make = |inner_color| {
            scene([
                quad(full, gpui::red()),
                quad(panel, gpui::blue()),
                quad(inner, inner_color),
            ])
        };

        let first = make(gpui::green());
        let second = make(gpui::white());
        let mut renderer = CpuRenderer::default();
        let mut incremental = vec![0xdead_beef; SIDE * SIDE];
        renderer.draw(&first, Canvas::new(&mut incremental, SIDE, SIDE), 1);
        renderer.draw(&second, Canvas::new(&mut incremental, SIDE, SIDE), 1);

        let mut fresh = vec![0; SIDE * SIDE];
        let mut fresh_renderer = CpuRenderer::default();
        fresh_renderer.draw(&second, Canvas::new(&mut fresh, SIDE, SIDE), 1);
        assert_eq!(incremental, fresh);

        let region = DamageRegion {
            left: 32,
            top: 32,
            right: 64,
            bottom: 64,
        };
        assert_eq!(renderer.last_opaque_cover(&second, region), Some((0, 2)));
    }
}
