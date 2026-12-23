//! A scroll is a proposed copy, never evidence that two pixels match. Compare the
//! paint order again inside the copy, this time in the destination's coordinates.
use gpui::{
    AtlasChanges, AtlasTile, Bounds, CornerCurve, Corners, DevicePixels, Edges, FrameTarget, Hsla,
    MAX_DAMAGE_REGIONS, Point, PrimitiveBatch, ScaledPixels, Scene, point,
};
use smallvec::SmallVec;

type Rect = Bounds<DevicePixels>;
type Offset = Point<DevicePixels>;
type Regions = SmallVec<[Rect; MAX_DAMAGE_REGIONS]>;

pub(super) struct History {
    target: FrameTarget,
    draws: Vec<Draw>,
}

#[derive(Clone, Copy, PartialEq)]
struct Draw {
    bounds: Rect,
    visible: Rect,
    paint: Paint,
}

// Only paints whose samples translate with the primitive. In particular gradients
// dither in screen coordinates, and a scaled image can round to a different texel.
#[derive(Clone, Copy, PartialEq)]
enum Paint {
    Solid(Hsla, Corners<ScaledPixels>, CornerCurve),
    Glyph(AtlasTile, Hsla),
    Subpixel(AtlasTile, Hsla),
    Redraw,
}

impl History {
    fn record(scene: &Scene, target: FrameTarget) -> Option<Self> {
        if !scene.composite_groups().is_empty() {
            return None;
        }
        let mut draws = Vec::with_capacity(scene.len());
        let mut push = |bounds: Bounds<ScaledPixels>, mask: Bounds<ScaledPixels>, mut paint| {
            // Bound the arithmetic below as well as the conversion to device pixels.
            let edges =
                |r: Bounds<ScaledPixels>| [r.left().0, r.top().0, r.right().0, r.bottom().0];
            if edges(bounds)
                .into_iter()
                .chain(edges(mask))
                .any(|v| !v.is_finite() || v.abs() > 65_536.)
            {
                return None;
            }
            let clipped = bounds.intersect(&mask);
            // Window::insert_quad cuts a rounded panel into five quads with
            // fractional masks. clip_to_mask cuts their vertices, so only the
            // pixel centers inside each mask are shaded. Stay at least 1/8 px
            // away from a center to allow for rounding in the vertex shader.
            let tolerance = if matches!(paint, Paint::Solid(_, _, _)) {
                0.375
            } else {
                0.
            };
            if [
                bounds.origin.x,
                bounds.origin.y,
                bounds.size.width,
                bounds.size.height,
            ]
            .iter()
            .any(|v| v.0.fract() != 0.)
                || edges(clipped)
                    .iter()
                    .any(|v| (v - v.round()).abs() > tolerance)
            {
                paint = Paint::Redraw;
            }
            let visible = if paint == Paint::Redraw {
                Rect::from_corners(
                    clipped.origin.map(|v| DevicePixels(v.0.floor() as i32)),
                    clipped
                        .bottom_right()
                        .map(|v| DevicePixels(v.0.ceil() as i32)),
                )
                .dilate(DevicePixels(1))
            } else {
                let snap = |v: ScaledPixels| DevicePixels(v.0.round() as i32);
                Rect::from_corners(clipped.origin.map(snap), clipped.bottom_right().map(snap))
            };
            draws.push(Draw {
                bounds: bounds.map(|v| DevicePixels(v.0 as i32)),
                visible,
                paint,
            });
            Some(())
        };
        for batch in scene.batches() {
            match batch {
                PrimitiveBatch::Quads(range) => {
                    for q in &scene.quads[range] {
                        let paint = match q.background.as_solid() {
                            Some(color)
                                if q.border_widths == Edges::default()
                                    && q.border_color.a == 0. =>
                            {
                                Paint::Solid(color, q.corner_radii, q.corner_curve)
                            }
                            _ => Paint::Redraw,
                        };
                        push(q.bounds, q.content_mask.bounds, paint)?;
                    }
                }
                PrimitiveBatch::MonochromeSprites { range, .. } => {
                    for s in &scene.monochrome_sprites[range] {
                        let (bounds, paint) = glyph(
                            s.bounds,
                            s.transformation,
                            s.tile,
                            Paint::Glyph(s.tile, s.color),
                        );
                        push(bounds, s.content_mask.bounds, paint)?;
                    }
                }
                PrimitiveBatch::SubpixelSprites { range, .. } => {
                    for s in &scene.subpixel_sprites[range] {
                        let (bounds, paint) = glyph(
                            s.bounds,
                            s.transformation,
                            s.tile,
                            Paint::Subpixel(s.tile, s.color),
                        );
                        push(bounds, s.content_mask.bounds, paint)?;
                    }
                }
                PrimitiveBatch::PolychromeSprites { range, .. } => {
                    for s in &scene.polychrome_sprites[range] {
                        push(s.bounds, s.content_mask.bounds, Paint::Redraw)?;
                    }
                }
                PrimitiveBatch::Shadows(range) => {
                    for s in &scene.shadows[range] {
                        push(s.bounds, s.content_mask.bounds, Paint::Redraw)?;
                    }
                }
                PrimitiveBatch::Underlines(range) => {
                    for u in &scene.underlines[range] {
                        push(u.bounds, u.content_mask.bounds, Paint::Redraw)?;
                    }
                }
                PrimitiveBatch::Paths(range) => {
                    for p in &scene.paths[range] {
                        push(p.bounds(), p.content_mask().bounds, Paint::Redraw)?;
                    }
                }
                PrimitiveBatch::Customs(_)
                | PrimitiveBatch::NativeViews(_)
                | PrimitiveBatch::Surfaces(_) => return None,
            }
        }
        Some(Self { target, draws })
    }

    // Take a bounded sample. A wrong guess only increases the work of repair().
    fn motion(&self, old: &Self, region: Rect) -> Option<Offset> {
        const SAMPLES: usize = 16;
        let mut votes = SmallVec::<[Offset; SAMPLES]>::new();
        // At fractional scale a line of text can round the other way from
        // its panel. Include large fills even between sampled glyphs.
        let stride = self.draws.len().div_ceil(SAMPLES).max(1);
        let samples = self.draws.iter().enumerate().filter(|(index, d)| {
            d.paint != Paint::Redraw
                && d.visible.intersects(&region)
                && (index % stride == 0 || pixels(d.visible) >= pixels(region) / 32)
        });
        for (_, new) in samples.take(SAMPLES) {
            let nearest = old
                .draws
                .iter()
                .filter(|d| {
                    d.bounds.size == new.bounds.size
                        && d.paint == new.paint
                        && d.visible.intersects(&region)
                })
                .map(|d| new.bounds.origin - d.bounds.origin)
                .filter(|d| d.x.0 == 0 || d.y.0 == 0)
                .min_by_key(|d| d.x.0.abs() + d.y.0.abs());
            if let Some(delta) = nearest
                && delta != Offset::default()
            {
                votes.push(delta);
            }
        }
        votes
            .iter()
            .copied()
            .map(|d| (d, votes.iter().filter(|v| **v == d).count()))
            .max_by_key(|&(_, count)| count)
            .filter(|&(_, count)| count >= 3)
            .map(|(d, _)| d)
    }
}

fn glyph(
    bounds: Bounds<ScaledPixels>,
    transform: gpui::TransformationMatrix,
    tile: AtlasTile,
    paint: Paint,
) -> (Bounds<ScaledPixels>, Paint) {
    if transform.is_unit() && bounds.size == tile.bounds.size.map(|v| ScaledPixels(v.0 as f32)) {
        (bounds, paint)
    } else {
        (transform.transform_bounds(bounds), Paint::Redraw)
    }
}

impl Draw {
    fn inside(mut self, delta: Offset, destination: Rect) -> Option<Self> {
        self.visible = (self.visible + delta).intersect(&destination);
        if self.visible.is_empty() {
            return None;
        }
        // A stationary, uniform background paints the same color anywhere in it.
        self.bounds = match self.paint {
            Paint::Solid(_, corners, _)
                if corners == Corners::default() && self.visible == destination =>
            {
                destination
            }
            _ => self.bounds + delta,
        };
        Some(self)
    }
}

pub(super) struct Scroll {
    region: Rect,
    delta: Offset,
    destination: Rect,
}

pub(super) fn advance(
    history: &mut Option<History>,
    scene: &Scene,
    atlas: &AtlasChanges,
    target: FrameTarget,
    region: Rect,
    changed: i64,
) -> Option<(Scroll, Regions)> {
    let old = history.take();
    // Do not record a second description of the scene for a caret or a hover.
    if changed < i64::from(target.width) * i64::from(target.height) / 8 {
        return None;
    }
    *history = History::record(scene, target);
    let new = history.as_ref()?;
    let mut old = old.filter(|o| o.target == target)?;
    if matches!(atlas, AtlasChanges::Everything) {
        return None;
    }
    let delta = new.motion(&old, region)?;
    let destination = region.intersect(&(region + delta));
    if destination.is_empty() {
        return None;
    }
    let scroll = Scroll {
        region,
        delta,
        destination,
    };
    let repair = scroll.repair(&mut old, new, atlas)?;
    // Leave room for the copies and for replaying batches under multiple scissors.
    let area = repair.iter().copied().map(pixels).sum::<i64>();
    (area < changed / 2).then_some((scroll, repair))
}

impl Scroll {
    fn repair(&self, old: &mut History, new: &History, atlas: &AtlasChanges) -> Option<Regions> {
        let mut regions: Regions = margins(self.region, self.destination).collect();
        let mut repair = |mut rect: Rect| {
            // Nearby glyphs with a different subpixel variant should cost one
            // scissor for the line, rather than one for every letter.
            while let Some(i) = regions.iter().position(|other| {
                rect.intersects(other)
                    || (rect.dilate(DevicePixels(16)).intersects(other)
                        && pixels(rect.union(other))
                            <= (pixels(rect) + pixels(*other)) * 3 / 2 + 256)
            }) {
                rect = rect.union(&regions.swap_remove(i));
            }
            if regions.len() == 2 * MAX_DAMAGE_REGIONS {
                return None;
            }
            regions.push(rect);
            Some(())
        };

        // Only reuse a common subsequence in paint order. A repeated rectangle
        // can hide an earlier match in the index, but never makes a match valid.
        old.draws.retain_mut(|d| {
            if let Some(moved) = d.inside(self.delta, self.destination) {
                *d = moved;
                true
            } else {
                false
            }
        });
        let mut positions = gpui_util::collections::FxHashMap::with_capacity_and_hasher(
            old.draws.len(),
            Default::default(),
        );
        for (i, draw) in old.draws.iter().enumerate() {
            positions.entry(draw.bounds).or_insert(i);
        }
        let mut cursor = 0;
        for draw in new
            .draws
            .iter()
            .filter_map(|d| d.inside(Offset::default(), self.destination))
        {
            let reusable = match draw.paint {
                Paint::Glyph(tile, _) | Paint::Subpixel(tile, _) => !atlas.touches(&tile),
                Paint::Solid(_, _, _) => true,
                Paint::Redraw => false,
            };
            // Several consecutive strips of a rounded quad have identical bounds.
            let index = if old
                .draws
                .get(cursor)
                .is_some_and(|d| d.bounds == draw.bounds && d.paint == draw.paint)
            {
                Some(cursor)
            } else {
                positions.get(&draw.bounds).copied()
            };
            if reusable
                && let Some(index) = index
                && index >= cursor
                && old.draws[index].paint == draw.paint
            {
                for removed in &old.draws[cursor..index] {
                    repair(removed.visible)?;
                }
                cursor = index + 1;
                let before = old.draws[index].visible;
                if before != draw.visible {
                    let common = before.intersect(&draw.visible);
                    if common.is_empty() {
                        repair(before)?;
                        repair(draw.visible)?;
                    } else {
                        for rect in margins(before, common).chain(margins(draw.visible, common)) {
                            repair(rect)?;
                        }
                    }
                }
            } else {
                repair(draw.visible)?;
            }
        }
        for removed in &old.draws[cursor..] {
            repair(removed.visible)?;
        }
        Some(regions)
    }

    /// An acquired surface has no valid pixels. Fill the four margins and the
    /// translated overlap from the kept texture. The exposed strip will be drawn.
    pub(super) fn prepare(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        kept: &wgpu::Texture,
        surface: &wgpu::Texture,
    ) {
        let frame = Rect::new(
            Offset::default(),
            gpui::size(
                DevicePixels(surface.width() as i32),
                DevicePixels(surface.height() as i32),
            ),
        );
        for margin in margins(frame, self.region) {
            copy(encoder, kept, surface, margin, Offset::default());
        }
        copy(encoder, kept, surface, self.destination, self.delta);
    }

    pub(super) fn finish(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        surface: &wgpu::Texture,
        kept: &wgpu::Texture,
    ) {
        copy(encoder, surface, kept, self.region, Offset::default());
    }
}

pub(super) fn pixels(rect: Rect) -> i64 {
    i64::from(rect.size.width.0) * i64::from(rect.size.height.0)
}

/// The four disjoint parts of an outer rectangle around an inner one.
fn margins(outer: Rect, inner: Rect) -> impl Iterator<Item = Rect> {
    [
        (outer.origin, point(outer.right(), inner.top())),
        (point(outer.left(), inner.bottom()), outer.bottom_right()),
        (
            point(outer.left(), inner.top()),
            point(inner.left(), inner.bottom()),
        ),
        (
            point(inner.right(), inner.top()),
            point(outer.right(), inner.bottom()),
        ),
    ]
    .into_iter()
    .map(|(a, b)| Rect::from_corners(a, b))
    .filter(|r| !r.is_empty())
}

fn copy(
    encoder: &mut wgpu::CommandEncoder,
    from: &wgpu::Texture,
    to: &wgpu::Texture,
    dest: Rect,
    delta: Offset,
) {
    let origin = |p: Offset| wgpu::Origin3d {
        x: p.x.0 as u32,
        y: p.y.0 as u32,
        z: 0,
    };
    let mut source = from.as_image_copy();
    source.origin = origin(dest.origin - delta);
    let mut target = to.as_image_copy();
    target.origin = origin(dest.origin);
    encoder.copy_texture_to_texture(
        source,
        target,
        wgpu::Extent3d {
            width: dest.size.width.0 as u32,
            height: dest.size.height.0 as u32,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        AtlasTextureId, AtlasTextureKind, ContentMask, MonochromeSprite, Quad, TileId,
        TransformationMatrix, size,
    };

    const TARGET: FrameTarget = FrameTarget {
        width: 240,
        height: 240,
        clear_color: [0.; 4],
    };

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect::new(
            point(DevicePixels(x), DevicePixels(y)),
            size(DevicePixels(w), DevicePixels(h)),
        )
    }

    fn scaled(r: Rect) -> Bounds<ScaledPixels> {
        r.map(|p| ScaledPixels(p.0 as f32))
    }

    fn rows(y: i32) -> Scene {
        let mut scene = Scene::default();
        for row in 0..10 {
            scene.insert_primitive(Quad {
                bounds: scaled(rect(5, row * 24 + y, 230, 20)),
                content_mask: ContentMask {
                    bounds: scaled(rect(0, 0, 240, 240)),
                },
                background: gpui::rgb(0x112233 * row as u32).into(),
                ..Quad::default()
            });
        }
        scene.finish();
        scene
    }

    fn compare(old: &Scene, new: &Scene, atlas: &AtlasChanges) -> Option<Regions> {
        let mut history = History::record(old, TARGET);
        advance(
            &mut history,
            new,
            atlas,
            TARGET,
            rect(0, 0, 240, 240),
            240 * 240,
        )
        .map(|(_, r)| r)
    }

    #[test]
    fn a_scroll_repairs_only_the_strip_and_unmatched_draws() {
        let old = rows(0);
        let mut new = rows(3);
        let changes = AtlasChanges::default();
        let strip = rect(0, 0, 240, 3);
        assert_eq!(compare(&old, &new, &changes).unwrap().as_slice(), &[strip]);
        new.quads[1].background = gpui::red().opacity(0.5).into();
        new.quads[3].corner_radii = Corners::all(4.0.into());
        new.quads[5].content_mask.bounds.origin.x = 15.0.into();
        new.quads[7].bounds.origin.y.0 += 0.25;
        let repair = compare(&old, &new, &changes).unwrap();
        for expected in [
            strip,
            rect(5, 27, 230, 20),
            rect(5, 75, 230, 20),
            rect(5, 123, 10, 20),
            rect(5, 171, 230, 21),
        ] {
            assert!(
                repair.iter().any(|r| r.intersect(&expected) == expected),
                "{expected:?} missing from {repair:?}"
            );
        }
        assert!(!repair.iter().any(|r| r.intersects(&rect(20, 123, 180, 20))));
    }

    #[test]
    fn a_fixed_fill_must_be_uniform_across_the_copy() {
        let mut old = rows(0);
        let mut new = rows(3);
        for scene in [&mut old, &mut new] {
            let background = Quad {
                bounds: scaled(rect(0, 0, 240, 240)),
                content_mask: scene.quads[0].content_mask,
                background: gpui::blue().into(),
                ..Quad::default()
            };
            scene.quads.insert(0, background);
        }
        let changes = AtlasChanges::default();
        assert_eq!(
            compare(&old, &new, &changes).unwrap().as_slice(),
            &[rect(0, 0, 240, 3)]
        );
        for scene in [&mut old, &mut new] {
            scene.quads[0].corner_radii = Corners::all(10.0.into());
        }
        assert!(compare(&old, &new, &changes).is_none());
    }

    #[test]
    fn a_scroll_respects_draw_order_and_both_sides_of_an_overlay() {
        let mut old = rows(0);
        let mut new = rows(3);
        for (scene, y) in [(&mut old, 0), (&mut new, 3)] {
            scene.quads[3].bounds = scaled(rect(30, 80 + y, 60, 32));
            scene.quads[4].bounds = scaled(rect(50, 90 + y, 60, 32));
        }
        new.quads.swap(3, 4);
        old.quads[6].bounds = scaled(rect(0, 155, 8, 22));
        new.quads[6].bounds = scaled(rect(200, 155, 8, 22));
        let repair = compare(&old, &new, &AtlasChanges::default()).unwrap();
        for expected in [
            rect(50, 93, 40, 22),
            rect(0, 158, 8, 22),
            rect(200, 155, 8, 22),
        ] {
            assert!(repair.iter().any(|r| r.intersect(&expected) == expected));
        }
    }

    #[test]
    fn glyph_reuse_requires_the_same_samples() {
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                kind: AtlasTextureKind::Monochrome,
                index: 0,
            },
            tile_id: TileId(3),
            padding: 0,
            bounds: rect(40, 40, 8, 10),
        };
        let with_glyph = |y| {
            let mut s = rows(y);
            s.monochrome_sprites.push(MonochromeSprite {
                order: 10,
                animation: Default::default(),
                tile,
                bounds: scaled(rect(50, 80 + y, 8, 10)),
                content_mask: ContentMask {
                    bounds: scaled(rect(0, 0, 240, 240)),
                },
                color: gpui::black(),
                transformation: TransformationMatrix::unit(),
            });
            s
        };
        let old = with_glyph(0);
        let mut new = with_glyph(1);
        let repaints = |s: &Scene, atlas: &AtlasChanges| {
            compare(&old, s, atlas)
                .unwrap()
                .iter()
                .any(|r| r.intersects(&rect(50, 81, 8, 10)))
        };
        let mut changes = AtlasChanges::default();
        changes.add(tile.texture_id, rect(70, 70, 4, 4));
        assert!(!repaints(&new, &changes));
        changes.add(tile.texture_id, tile.bounds);
        assert!(repaints(&new, &changes));
        changes = AtlasChanges::default();
        new.monochrome_sprites[0].tile.tile_id = TileId(4);
        assert!(repaints(&new, &changes));
        new = with_glyph(1);
        new.monochrome_sprites[0].color = gpui::red();
        assert!(repaints(&new, &changes));
        let mut scene = with_glyph(1);
        let redraw = |s: &Scene| {
            History::record(s, TARGET)
                .unwrap()
                .draws
                .last()
                .unwrap()
                .paint
                == Paint::Redraw
        };
        scene.monochrome_sprites[0].transformation.translation[0] = 1.;
        assert!(redraw(&scene));
        scene.monochrome_sprites[0].transformation = TransformationMatrix::unit();
        scene.monochrome_sprites[0].bounds.size.width.0 += 1.;
        assert!(redraw(&scene));

        let subpixel = |y| {
            let mut scene = with_glyph(y);
            let mono = scene.monochrome_sprites.pop().unwrap();
            let mut tile = mono.tile;
            tile.texture_id.kind = AtlasTextureKind::Subpixel;
            scene.subpixel_sprites.push(gpui::SubpixelSprite {
                order: mono.order,
                pad: 0,
                tile,
                bounds: mono.bounds,
                content_mask: mono.content_mask,
                color: mono.color,
                transformation: mono.transformation,
            });
            scene
        };
        let mut sub = subpixel(1);
        let old = subpixel(0);
        let damaged = |s: &Scene| {
            compare(&old, s, &changes)
                .unwrap()
                .iter()
                .any(|r| r.intersects(&rect(50, 81, 8, 10)))
        };
        assert!(!damaged(&sub));
        sub.subpixel_sprites[0].tile.tile_id = TileId(5);
        assert!(damaged(&sub));
    }

    #[test]
    fn stationary_sparse_incompatible_and_expensive_frames_do_not_copy() {
        let old = rows(0);
        let mut new = rows(4);
        let full = rect(0, 0, 240, 240);
        let changes = AtlasChanges::default();
        assert!(compare(&old, &old, &changes).is_none());
        assert!(compare(&old, &new, &AtlasChanges::Everything).is_none());
        let mut history = History::record(&old, TARGET);
        assert!(advance(&mut history, &new, &changes, TARGET, full, 10).is_none());
        assert!(history.is_none());
        for target in [
            FrameTarget {
                width: 241,
                ..TARGET
            },
            FrameTarget {
                clear_color: [1.; 4],
                ..TARGET
            },
        ] {
            let mut history = History::record(&old, TARGET);
            assert!(advance(&mut history, &new, &changes, target, full, pixels(full)).is_none());
        }
        for q in &mut new.quads[3..] {
            q.background = gpui::red().into();
        }
        assert!(compare(&old, &new, &changes).is_none());
        let mut few = rows(4);
        few.quads.truncate(2);
        assert!(
            History::record(&few, TARGET)
                .unwrap()
                .motion(&History::record(&old, TARGET).unwrap(), full)
                .is_none()
        );
        let mut malformed = rows(4);
        malformed.quads[0].content_mask.bounds.origin.x.0 = f32::NAN;
        assert!(History::record(&malformed, TARGET).is_none());
        malformed.quads[0].content_mask.bounds.origin.x.0 = -100_000.;
        assert!(History::record(&malformed, TARGET).is_none());
    }

    #[test]
    fn gradients_borders_and_fractional_clips_need_fresh_pixels() {
        let mut scene = rows(0);
        scene.quads[0].background = gpui::linear_gradient(
            90.,
            gpui::linear_color_stop(gpui::blue(), 0.),
            gpui::linear_color_stop(gpui::white(), 1.),
        );
        scene.quads[1].border_widths.top = 1.0.into();
        scene.quads[2].content_mask.bounds.origin.y.0 = 48.5;
        scene.quads[3].border_color = gpui::blue();
        let history = History::record(&scene, TARGET).unwrap();
        assert!(history.draws[..4].iter().all(|d| d.paint == Paint::Redraw));
        assert!(history.draws[4].paint != Paint::Redraw);
    }

    #[test]
    fn a_group_or_a_custom_pass_interrupts_scroll_history() {
        let mut group = Scene::default();
        group.set_composite_recording(true);
        group.push_composite_group();
        group.set_open_layer_opacity(0.5);
        group.insert_primitive(rows(0).quads[0]);
        group.pop_composite_group();
        group.finish();
        let mut effect = rows(1);
        effect.insert_primitive(gpui::PaintCustom::backdrop_effect(
            std::rc::Rc::new(gpui::test_effects::inversion(
                [20., 20., 40., 40.],
                [240, 240],
            )),
            ContentMask {
                bounds: scaled(rect(0, 0, 240, 240)),
            },
        ));
        effect.finish();
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        {
            let mut surface = rows(1);
            surface.insert_primitive(gpui::PaintSurface {
                order: 0,
                bounds: surface.quads[0].bounds,
                content_mask: surface.quads[0].content_mask,
            });
            surface.finish();
            assert!(History::record(&surface, TARGET).is_none());
        }
        for scene in [group, effect] {
            let mut history = History::record(&rows(0), TARGET);
            assert!(
                advance(
                    &mut history,
                    &scene,
                    &AtlasChanges::default(),
                    TARGET,
                    rect(0, 0, 240, 240),
                    240 * 240
                )
                .is_none()
            );
            assert!(history.is_none());
        }
    }

    #[test]
    fn differently_rounded_text_lines_share_a_scissor() {
        // A 1.5 px scroll can shift the panels by two pixels and the text
        // by one. The more numerous small draws should not hide the panels.
        let chat = |offset| {
            let mut scene = rows(2 * offset);
            for row in 0..8 {
                for column in 0..10 {
                    scene.quads.push(Quad {
                        bounds: scaled(rect(12 + 19 * column, 9 + 24 * row + offset, 4, 6)),
                        content_mask: ContentMask {
                            bounds: scaled(rect(0, 0, 240, 240)),
                        },
                        background: gpui::white().into(),
                        ..Quad::default()
                    });
                }
            }
            scene
        };
        let repairs = compare(&chat(0), &chat(1), &AtlasChanges::default()).unwrap();
        assert!(repairs.contains(&rect(0, 0, 240, 2)));
        for row in 0..8 {
            let text = rect(12, 10 + row * 24, 175, 7);
            assert!(repairs.iter().any(|r| r.intersect(&text) == text));
        }
    }

    #[test]
    fn separate_motions_repair_the_smaller_list() {
        let mut old = rows(0);
        let mut new = rows(2);
        for (scene, y) in [(&mut old, 0), (&mut new, -3)] {
            for q in &mut scene.quads {
                q.bounds.size.width = 180.0.into();
            }
            for row in 0..4 {
                scene.quads.push(Quad {
                    bounds: scaled(rect(200, 30 * row + 20 + y, 32, 22)),
                    content_mask: ContentMask {
                        bounds: scaled(rect(200, 0, 40, 240)),
                    },
                    background: gpui::green().into(),
                    ..Quad::default()
                });
            }
        }
        let repair = compare(&old, &new, &AtlasChanges::default()).unwrap();
        assert!(repair.iter().all(|r| r.top().0 < 2 || r.left().0 >= 200));
        for row in 0..4 {
            let expected = rect(200, 30 * row + 17, 32, 27);
            assert!(repair.iter().any(|r| r.intersect(&expected) == expected));
        }
    }

    #[test]
    fn incomplete_or_unrelated_motion_falls_back() {
        let before = rows(0);
        let mut diagonal = rows(1);
        for q in &mut diagonal.quads {
            q.bounds.origin.x.0 += 1.;
        }
        assert!(compare(&before, &diagonal, &AtlasChanges::default()).is_none());

        let mut moved = rows(1);
        let mut previous = rows(0);
        previous.quads[4].content_mask.bounds = scaled(rect(10, 96, 10, 20));
        moved.quads[4].content_mask.bounds = scaled(rect(60, 97, 10, 20));
        let repair = compare(&previous, &moved, &AtlasChanges::default()).unwrap();
        for expected in [rect(10, 97, 10, 20), rect(60, 97, 10, 20)] {
            assert!(repair.iter().any(|r| r.intersect(&expected) == expected));
        }
        moved.quads.pop();
        let repair = compare(&previous, &moved, &AtlasChanges::default()).unwrap();
        assert!(repair.iter().any(|r| r.intersects(&rect(20, 217, 40, 20))));

        let mut fragmented = rows(1);
        for i in 0..20 {
            fragmented.quads.push(Quad {
                bounds: scaled(rect(20 + i % 5 * 40, 25 + i / 5 * 40, 3, 3)),
                content_mask: ContentMask {
                    bounds: scaled(rect(0, 0, 240, 240)),
                },
                background: gpui::green().into(),
                ..Quad::default()
            });
        }
        assert!(compare(&before, &fragmented, &AtlasChanges::default()).is_none());
    }

    #[test]
    fn the_five_masks_of_a_rounded_message_move_together() {
        // Window::insert_quad gives the interior and four strips the same
        // bounds. The cuts through the corner arcs are fractional.
        let chat = |offset| {
            let mut scene = Scene::default();
            for row in 0..6 {
                let y = row * 38 + offset;
                let quad = Quad {
                    bounds: scaled(rect(8, y, 224, 34)),
                    background: gpui::rgb(0x77bbaa + row as u32).into(),
                    corner_radii: Corners::all(8.0.into()),
                    ..Quad::default()
                };
                for (i, (x, top, w, h)) in [
                    (16.02, 1.06, 207.96, 31.88),
                    (8., 0., 224., 1.06),
                    (8., 32.94, 224., 1.06),
                    (8., 1.06, 8.02, 31.88),
                    (223.98, 1.06, 8.02, 31.88),
                ]
                .into_iter()
                .enumerate()
                {
                    scene.insert_primitive(Quad {
                        content_mask: ContentMask {
                            bounds: Bounds::new(
                                point(ScaledPixels(x), ScaledPixels(y as f32 + top)),
                                size(ScaledPixels(w), ScaledPixels(h)),
                            ),
                        },
                        corner_radii: if i == 0 {
                            Corners::default()
                        } else {
                            quad.corner_radii
                        },
                        ..quad
                    });
                }
            }
            scene.finish();
            scene
        };
        let repair = compare(&chat(0), &chat(4), &AtlasChanges::default()).unwrap();
        assert_eq!(repair.as_slice(), &[rect(0, 0, 240, 4)]);
    }
}
