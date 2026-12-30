use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use super::{
    BatchIterator, CompositeGroup, ContentMask, DrawOrder, MonochromeSprite, PaintCustom,
    PaintedPath, PathPaint, PolychromeSprite, PrimitiveBatch, Quad, Scene, Shadow, SubpixelSprite,
    Underline,
};
use crate::{
    AtlasTile, BackdropEffect, Bounds, Corners, Edges, Hsla, ScaledPixels, TransformationMatrix,
    effect::{CanonicalKeptImages, EffectImages},
};

struct SavedEffect {
    order: DrawOrder,
    content_key: u64,
    effect: Weak<BackdropEffect>,
    clip: ContentMask<ScaledPixels>,
    uses_kept: Cell<Option<bool>>,
}

impl SavedEffect {
    fn from_custom(order: DrawOrder, content_key: u64, custom: &PaintCustom) -> Option<Self> {
        let placed = custom.effect()?;
        Some(Self {
            order,
            content_key,
            effect: Rc::downgrade(&placed.effect),
            clip: placed.clip,
            uses_kept: Cell::new(None),
        })
    }

    #[inline(always)]
    fn matches_placed_ptr(&self, placed: &crate::PlacedEffect) -> bool {
        self.effect.strong_count() > 0
            && std::ptr::addr_eq(self.effect.as_ptr(), Rc::as_ptr(&placed.effect))
            && self.clip == placed.clip
    }

    #[inline(always)]
    fn uses_kept_for(&self, placed: &crate::PlacedEffect) -> bool {
        if let Some(uses_kept) = self.uses_kept.get() {
            return uses_kept;
        }
        let uses_kept = placed.effect.uses_kept_images();
        self.uses_kept.set(Some(uses_kept));
        uses_kept
    }
}

/// What a scene painted, kept to tell whether a later scene looks the same.
#[derive(Default)]
pub struct PaintedFrame {
    shadows: Vec<Shadow>,
    quads: Vec<Quad>,
    paths: Vec<PaintedPath>,
    underlines: Vec<Underline>,
    monochrome_sprites: Vec<MonochromeSprite>,
    subpixel_sprites: Vec<SubpixelSprite>,
    polychrome_sprites: Vec<PolychromeSprite>,
    effects: Vec<SavedEffect>,
    kept_images: RefCell<CanonicalKeptImages>,
    effect_images: EffectImages,
    groups: Vec<CompositeGroup>,
    root_opacity: f32,
    recorded: bool,
}

impl PaintedFrame {
    /// Replaces the record with what `scene` paints, reusing its memory.
    ///
    /// Returns `false` and invalidates the previous record if the scene has outside content
    /// that can change independently, such as custom passes, surfaces or native views.
    pub fn record(&mut self, scene: &Scene) -> bool {
        self.record_inner(scene, None)
    }

    #[doc = "Records this frame, reusing content keys for unchanged backdrop effects."]
    pub fn record_with_damage(&mut self, scene: &Scene, damage: &super::FrameDamage) -> bool {
        self.record_inner(scene, Some(damage))
    }

    fn record_inner(&mut self, scene: &Scene, damage: Option<&super::FrameDamage>) -> bool {
        if has_outside_content(scene) {
            self.recorded = false;
            return false;
        }
        record_slice(&mut self.shadows, &scene.shadows);
        record_slice(&mut self.quads, &scene.quads);
        record_slice(&mut self.paths, &scene.paths);
        record_slice(&mut self.underlines, &scene.underlines);
        record_slice(&mut self.monochrome_sprites, &scene.monochrome_sprites);
        record_slice(&mut self.subpixel_sprites, &scene.subpixel_sprites);
        record_slice(&mut self.polychrome_sprites, &scene.polychrome_sprites);
        let prev_effects = self.effects.len();
        self.effects.clear();
        if let Some(precomputed) = damage.and_then(|damage| damage.recorded_effects(scene)) {
            self.effects.extend(
                precomputed
                    .zip(&scene.customs)
                    .filter_map(|((order, key), custom)| {
                        SavedEffect::from_custom(order, key, custom)
                    }),
            );
        } else {
            let kept = self.kept_images.get_mut();
            kept.populate(scene);
            self.effects.extend(
                scene
                    .customs
                    .iter()
                    .enumerate()
                    .filter_map(|(index, custom)| {
                        let placed = custom.effect()?;
                        let key = kept.content_key_for_index(index, placed);
                        SavedEffect::from_custom(custom.order, key, custom)
                    }),
            );
            kept.clear_and_trim();
        }
        let recent_effects = prev_effects.max(self.effects.len());
        if self.effects.capacity() > 256.max(recent_effects * 4) {
            self.effects.shrink_to(recent_effects * 2);
        }
        self.effect_images.keep(scene);
        record_slice(&mut self.groups, &scene.composite.groups);
        self.root_opacity = scene.composite.root_opacity;
        self.recorded = true;
        true
    }

    /// The shadows of the last recorded scene.
    pub fn shadows(&self) -> &[Shadow] {
        &self.shadows
    }

    /// The quads of the last recorded scene.
    pub fn quads(&self) -> &[Quad] {
        &self.quads
    }

    /// The paths of the last recorded scene.
    pub fn paths(&self) -> &[PaintedPath] {
        &self.paths
    }

    /// The underlines of the last recorded scene.
    pub fn underlines(&self) -> &[Underline] {
        &self.underlines
    }

    /// The monochrome sprites of the last recorded scene.
    pub fn monochrome_sprites(&self) -> &[MonochromeSprite] {
        &self.monochrome_sprites
    }

    /// The subpixel sprites of the last recorded scene.
    pub fn subpixel_sprites(&self) -> &[SubpixelSprite] {
        &self.subpixel_sprites
    }

    /// The polychrome sprites of the last recorded scene.
    pub fn polychrome_sprites(&self) -> &[PolychromeSprite] {
        &self.polychrome_sprites
    }

    /// Everything that was recorded in the order it was painted, except for effects. The ranges are
    /// those of the slices above.
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        BatchIterator {
            shadows: &self.shadows,
            shadows_start: 0,
            quads: &self.quads,
            quads_start: 0,
            paths: &self.paths,
            paths_start: 0,
            underlines: &self.underlines,
            underlines_start: 0,
            monochrome_sprites: &self.monochrome_sprites,
            monochrome_sprites_start: 0,
            subpixel_sprites: &self.subpixel_sprites,
            subpixel_sprites_start: 0,
            polychrome_sprites: &self.polychrome_sprites,
            polychrome_sprites_start: 0,
            customs: &[],
            customs_start: 0,
            surfaces: &[],
            surfaces_start: 0,
            native_views: &[],
            native_views_start: 0,
        }
    }

    /// Whether `scene` paints exactly what was recorded. The atlas tiles it refers to must
    /// not have been written since.
    pub fn matches(&self, scene: &Scene) -> bool {
        self.recorded
            && !has_outside_content(scene)
            && self.root_opacity == scene.composite.root_opacity
            // A changed count can rule out a match before walking any of the slices.
            && self.shadows.len() == scene.shadows.len()
            && self.quads.len() == scene.quads.len()
            && self.paths.len() == scene.paths.len()
            && self.underlines.len() == scene.underlines.len()
            && self.monochrome_sprites.len() == scene.monochrome_sprites.len()
            && self.subpixel_sprites.len() == scene.subpixel_sprites.len()
            && self.polychrome_sprites.len() == scene.polychrome_sprites.len()
            && self.effects.len() == scene.customs.len()
            && self.groups == scene.composite.groups
            && quads_eq(&self.quads, &scene.quads)
            // A spinner or a progress ring changes only paths, and there are far fewer of
            // them than glyphs.
            && paths_eq(&self.paths, &scene.paths)
            && monochrome_sprites_eq(&self.monochrome_sprites, &scene.monochrome_sprites)
            && subpixel_sprites_eq(&self.subpixel_sprites, &scene.subpixel_sprites)
            && polychrome_sprites_eq(&self.polychrome_sprites, &scene.polychrome_sprites)
            && shadows_eq(&self.shadows, &scene.shadows)
            && underlines_eq(&self.underlines, &scene.underlines)
            && self.effects_match(scene)
    }

    fn effects_match(&self, scene: &Scene) -> bool {
        if self.effects.is_empty() {
            return true;
        }
        let mut all_ptr_match = true;
        for (saved, custom) in self.effects.iter().zip(&scene.customs) {
            if saved.order != custom.order {
                return false;
            }
            let Some(placed) = custom.effect() else {
                return false;
            };
            all_ptr_match &= saved.matches_placed_ptr(placed);
        }
        if all_ptr_match {
            return true;
        }

        let mut kept = self.kept_images.borrow_mut();
        kept.populate(scene);
        let mut matched = true;
        for (index, (saved, custom)) in self.effects.iter().zip(&scene.customs).enumerate() {
            let Some(placed) = custom.effect() else {
                matched = false;
                break;
            };
            if saved.matches_placed_ptr(placed) && !saved.uses_kept_for(placed) {
                continue;
            }
            if saved.content_key != kept.content_key_for_index(index, placed) {
                matched = false;
                break;
            }
        }
        kept.clear_and_trim();
        matched
    }
}

#[inline(always)]
fn bounds_eq(a: Bounds<ScaledPixels>, b: Bounds<ScaledPixels>) -> bool {
    (a.origin.x.0 == b.origin.x.0)
        & (a.origin.y.0 == b.origin.y.0)
        & (a.size.width.0 == b.size.width.0)
        & (a.size.height.0 == b.size.height.0)
}

#[inline(always)]
fn corners_eq(a: Corners<ScaledPixels>, b: Corners<ScaledPixels>) -> bool {
    (a.top_left.0 == b.top_left.0)
        & (a.top_right.0 == b.top_right.0)
        & (a.bottom_right.0 == b.bottom_right.0)
        & (a.bottom_left.0 == b.bottom_left.0)
}

#[inline(always)]
fn edges_eq(a: Edges<ScaledPixels>, b: Edges<ScaledPixels>) -> bool {
    (a.top.0 == b.top.0)
        & (a.right.0 == b.right.0)
        & (a.bottom.0 == b.bottom.0)
        & (a.left.0 == b.left.0)
}

#[inline(always)]
fn hsla_eq(a: Hsla, b: Hsla) -> bool {
    let Hsla { h, s, l, a: alpha } = a;
    (h == b.h) & (s == b.s) & (l == b.l) & (alpha == b.a)
}

#[inline(always)]
fn transform_eq(a: TransformationMatrix, b: TransformationMatrix) -> bool {
    let TransformationMatrix {
        rotation_scale,
        translation,
    } = a;
    (rotation_scale[0][0] == b.rotation_scale[0][0])
        & (rotation_scale[0][1] == b.rotation_scale[0][1])
        & (rotation_scale[1][0] == b.rotation_scale[1][0])
        & (rotation_scale[1][1] == b.rotation_scale[1][1])
        & (translation[0] == b.translation[0])
        & (translation[1] == b.translation[1])
}

#[inline(always)]
fn atlas_tile_diff(a: AtlasTile, b: AtlasTile) -> u32 {
    let AtlasTile {
        texture_id,
        tile_id,
        padding,
        bounds,
    } = a;
    (texture_id.index ^ b.texture_id.index)
        | ((texture_id.kind as u32) ^ (b.texture_id.kind as u32))
        | (tile_id.0 ^ b.tile_id.0)
        | (padding ^ b.padding)
        | ((bounds.origin.x.0 as u32) ^ (b.bounds.origin.x.0 as u32))
        | ((bounds.origin.y.0 as u32) ^ (b.bounds.origin.y.0 as u32))
        | ((bounds.size.width.0 as u32) ^ (b.bounds.size.width.0 as u32))
        | ((bounds.size.height.0 as u32) ^ (b.bounds.size.height.0 as u32))
}

fn quads_eq(a: &[Quad], b: &[Quad]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let Quad {
            order,
            border_style,
            corner_curve,
            bounds,
            content_mask,
            background,
            border_color,
            corner_radii,
            border_widths,
        } = x;
        (((*order ^ y.order)
            | ((*border_style as u32) ^ (y.border_style as u32))
            | ((*corner_curve as u32) ^ (y.corner_curve as u32)))
            == 0)
            & bounds_eq(*bounds, y.bounds)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & background.branchless_eq(&y.background)
            & hsla_eq(*border_color, y.border_color)
            & corners_eq(*corner_radii, y.corner_radii)
            & edges_eq(*border_widths, y.border_widths)
    })
}

fn monochrome_sprites_eq(a: &[MonochromeSprite], b: &[MonochromeSprite]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let MonochromeSprite {
            order,
            animation,
            tile,
            bounds,
            content_mask,
            color,
            transformation,
        } = x;
        (((*order ^ y.order) | (animation.0 ^ y.animation.0) | atlas_tile_diff(*tile, y.tile)) == 0)
            & bounds_eq(*bounds, y.bounds)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & hsla_eq(*color, y.color)
            & transform_eq(*transformation, y.transformation)
    })
}

fn subpixel_sprites_eq(a: &[SubpixelSprite], b: &[SubpixelSprite]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let SubpixelSprite {
            order,
            pad,
            tile,
            bounds,
            content_mask,
            color,
            transformation,
        } = x;
        (((*order ^ y.order) | (*pad ^ y.pad) | atlas_tile_diff(*tile, y.tile)) == 0)
            & bounds_eq(*bounds, y.bounds)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & hsla_eq(*color, y.color)
            & transform_eq(*transformation, y.transformation)
    })
}

fn polychrome_sprites_eq(a: &[PolychromeSprite], b: &[PolychromeSprite]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let PolychromeSprite {
            order,
            corner_curve,
            pad,
            tile,
            grayscale,
            opacity,
            bounds,
            content_mask,
            corner_radii,
        } = x;
        (((*order ^ y.order)
            | ((*corner_curve as u32) ^ (y.corner_curve as u32))
            | (u32::from(*pad) ^ u32::from(y.pad))
            | atlas_tile_diff(*tile, y.tile)
            | (grayscale.0 ^ y.grayscale.0))
            == 0)
            & (*opacity == y.opacity)
            & bounds_eq(*bounds, y.bounds)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & corners_eq(*corner_radii, y.corner_radii)
    })
}

fn shadows_eq(a: &[Shadow], b: &[Shadow]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let Shadow {
            order,
            blur_radius,
            bounds,
            corner_radii,
            content_mask,
            color,
            shape_bounds,
            shape_corner_radii,
            inset,
            corner_curve,
            pad,
        } = x;
        (((*order ^ y.order)
            | (inset.0 ^ y.inset.0)
            | ((*corner_curve as u32) ^ (y.corner_curve as u32))
            | (u32::from(*pad) ^ u32::from(y.pad)))
            == 0)
            & (blur_radius.0 == y.blur_radius.0)
            & bounds_eq(*bounds, y.bounds)
            & corners_eq(*corner_radii, y.corner_radii)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & hsla_eq(*color, y.color)
            & bounds_eq(*shape_bounds, y.shape_bounds)
            & corners_eq(*shape_corner_radii, y.shape_corner_radii)
    })
}

fn underlines_eq(a: &[Underline], b: &[Underline]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let Underline {
            order,
            wave_thickness,
            bounds,
            content_mask,
            color,
            thickness,
            wavy,
        } = x;
        (((*order ^ y.order) | (wavy.0 ^ y.wavy.0)) == 0)
            & (wave_thickness.0 == y.wave_thickness.0)
            & bounds_eq(*bounds, y.bounds)
            & bounds_eq(content_mask.bounds, y.content_mask.bounds)
            & hsla_eq(*color, y.color)
            & (thickness.0 == y.thickness.0)
    })
}

fn paths_eq(a: &[PaintedPath], b: &[PaintedPath]) -> bool {
    a.iter().zip(b).all(|(x, y)| {
        let PaintedPath {
            order,
            bounds,
            tiles,
            paint,
        } = x;
        let PathPaint {
            bounds: paint_bounds,
            content_mask,
            color,
            even_odd,
            pad,
        } = paint;
        let header_eq =
            (((*order ^ y.order) | (even_odd.0 ^ y.paint.even_odd.0) | (*pad ^ y.paint.pad)) == 0)
                & bounds_eq(*bounds, y.bounds)
                & bounds_eq(*paint_bounds, y.paint.bounds)
                & bounds_eq(content_mask.bounds, y.paint.content_mask.bounds)
                & color.branchless_eq(&y.paint.color);
        header_eq && *tiles == y.tiles
    })
}

fn record_slice<T: Clone>(previous: &mut Vec<T>, current: &[T]) {
    // Keep room for alternating frames, but not for a long-gone peak.
    let recent = previous.len().max(current.len());
    if previous.capacity() > 1024.max(recent * 4) {
        *previous = current.to_vec();
    } else {
        current.clone_into(previous);
    }
}

/// Whether the scene shows content that isn't in it and can change without it.
///
/// A backdrop effect doesn't: it can't change once it is painted, and besides that it only
/// depends on the pixels below it.
pub(super) fn has_outside_content(scene: &Scene) -> bool {
    !(scene
        .customs
        .iter()
        .all(|custom| PaintCustom::effect(custom).is_some())
        && scene.surfaces.is_empty()
        && scene.native_views.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AtlasTextureId, AtlasTextureKind, AtlasTile, BackdropEffect, Bounds, ContentMask,
        EffectBinding, EffectBlend, EffectImage, EffectProgram, EffectStep, EffectTarget, Hsla,
        PaintCustom, PathBuilder, ScaledPixels, SpriteAnimationId, TileId, TransformationMatrix,
        black, point, px, size, test_effects, white,
    };
    use std::{rc::Rc, sync::Arc};

    fn bounds(x: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(px(x).scale(1.), px(0.).scale(1.)),
            size: size(px(10.).scale(1.), px(10.).scale(1.)),
        }
    }

    fn quad(x: f32) -> Quad {
        Quad {
            bounds: bounds(x),
            content_mask: ContentMask { bounds: bounds(x) },
            ..Default::default()
        }
    }

    fn scene(quads: &[Quad]) -> Scene {
        let mut scene = Scene::default();
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.finish();
        scene
    }

    #[test]
    fn a_transparent_empty_scene_only_matches_after_recording() {
        let mut empty = Scene::default();
        empty.set_open_layer_opacity(0.);
        empty.finish();

        let mut painted = PaintedFrame::default();
        assert!(!painted.matches(&empty));
        assert!(painted.record(&empty));
        assert!(painted.matches(&empty));
    }

    #[test]
    fn a_rebuilt_scene_matches_until_something_in_it_changes() {
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&scene(&[quad(0.), quad(5.)])));
        assert!(painted.matches(&scene(&[quad(0.), quad(5.)])));

        assert!(!painted.matches(&scene(&[quad(0.), quad(6.)])), "moved");
        assert!(!painted.matches(&scene(&[quad(0.)])), "removed");
        assert!(!painted.matches(&scene(&[quad(5.), quad(0.)])), "reordered");

        assert!(painted.record(&scene(&[quad(0.)])));
        assert!(painted.matches(&scene(&[quad(0.)])));
    }

    #[test]
    fn a_path_or_a_glyph_that_changes_alone_does_not_match() {
        let line = |end: f32, color: Hsla| {
            let mut builder = PathBuilder::stroke(px(2.));
            builder.move_to(point(px(1.), px(1.)));
            builder.line_to(point(px(end), px(8.)));
            let mask = ContentMask {
                bounds: Bounds {
                    origin: point(px(0.), px(0.)),
                    size: size(px(20.), px(20.)),
                },
            };
            PaintedPath::new(builder.build().unwrap(), 1., mask, color.into())
        };
        let glyph = |x| MonochromeSprite {
            order: 0,
            animation: SpriteAnimationId::NONE,
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: 0,
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(0),
                padding: 0,
                bounds: Bounds::default(),
            },
            bounds: bounds(x),
            content_mask: ContentMask { bounds: bounds(0.) },
            color: black(),
            transformation: TransformationMatrix::unit(),
        };
        let with = |glyph: MonochromeSprite, path: PaintedPath| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0.));
            scene.insert_primitive(glyph);
            scene.insert_primitive(path);
            scene.finish();
            scene
        };
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&with(glyph(0.), line(8., black()))));
        assert!(painted.matches(&with(glyph(0.), line(8., black()))));
        assert!(
            !painted.matches(&with(glyph(0.), line(8., white()))),
            "recolored path"
        );
        assert!(
            !painted.matches(&with(glyph(0.), line(9., black()))),
            "reshaped path"
        );
        assert!(
            !painted.matches(&with(glyph(1.), line(8., black()))),
            "moved glyph"
        );
    }

    #[test]
    fn releases_a_large_buffer_after_two_small_frames() {
        let mut painted = PaintedFrame::default();
        let mut large = Scene::default();
        large.quads.resize(2048, quad(0.));
        let small = scene(&[quad(1.)]);
        assert!(painted.record(&large));
        let peak = painted.quads.capacity();

        assert!(painted.record(&small));
        assert_eq!(painted.quads.capacity(), peak);
        assert!(painted.record(&scene(&[quad(2.)])));
        assert!(painted.quads.capacity() < peak);
        assert!(!painted.matches(&small));
        assert!(painted.matches(&scene(&[quad(2.)])));
    }

    #[test]
    fn a_group_with_another_opacity_does_not_match() {
        let faded = |opacity| {
            let mut scene = Scene::default();
            scene.set_composite_recording(true);
            scene.push_layer();
            scene.set_open_layer_opacity(opacity);
            scene.insert_primitive(quad(0.));
            scene.pop_layer();
            scene.finish();
            scene
        };
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&faded(0.5)));
        assert!(painted.matches(&faded(0.5)));
        assert!(!painted.matches(&faded(0.25)));
    }

    #[test]
    fn a_rebuilt_effect_matches_until_something_in_it_changes() {
        let image = test_effects::green_image();
        let with_effect = |image: &Rc<EffectImage>, left, clip| {
            let mut scene = scene(&[]);
            scene.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(test_effects::image_over(
                    image.clone(),
                    [left, 0., 8., 8.],
                    [64, 64],
                )),
                ContentMask {
                    bounds: bounds(clip),
                },
            ));
            scene.finish();
            scene
        };
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&with_effect(&image, 0., 0.)));
        assert!(painted.matches(&with_effect(&image, 0., 0.)));
        assert!(!painted.matches(&with_effect(&image, 1., 0.)), "moved");
        assert!(!painted.matches(&with_effect(&image, 0., 1.)), "clipped");
        assert!(!painted.matches(&scene(&[])), "removed");

        // A dropped image must not lend its address to the next one.
        drop(image);
        for _ in 0..8 {
            let image = test_effects::green_image();
            assert!(!painted.matches(&with_effect(&image, 0., 0.)), "replaced");
        }
    }

    #[test]
    fn an_effect_matches_only_with_the_same_generated_shader() {
        let program = || {
            Arc::new(EffectProgram {
                label: "generated".into(),
                source: "same".into(),
            })
        };
        let with_program = |program: &Arc<EffectProgram>, instances: u32| {
            let area = bounds(0.);
            let step = EffectStep::Program {
                program: program.clone(),
                vertex: "vertex",
                fragment: "fragment",
                bindings: Vec::new(),
                target: EffectTarget::Frame,
                blend: EffectBlend::SourceOver,
                vertices: 0..4,
                instances: 0..instances,
                area: Some(area),
            };
            let mut scene = scene(&[]);
            scene.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(BackdropEffect {
                    bounds: area,
                    textures: Vec::new(),
                    steps: vec![step],
                }),
                ContentMask { bounds: area },
            ));
            scene.finish();
            scene
        };
        let first = program();
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&with_program(&first, 1)));
        assert!(painted.matches(&with_program(&first, 1)));
        assert!(!painted.matches(&with_program(&first, 2)), "instances");
        assert!(!painted.matches(&with_program(&program(), 1)), "another");

        // A dropped program must not lend its address to the next one.
        drop(first);
        for _ in 0..8 {
            assert!(!painted.matches(&with_program(&program(), 1)), "replaced");
        }
    }

    #[test]
    fn an_effect_matches_only_with_the_same_content() {
        let with_effect = |change: fn(&mut BackdropEffect)| {
            let mut effect = test_effects::channel_rotation([0., 0., 8., 8.], [64, 64]);
            change(&mut effect);
            let mut scene = scene(&[]);
            scene.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(effect),
                ContentMask { bounds: bounds(0.) },
            ));
            scene.finish();
            scene
        };
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&with_effect(|_| {})));
        assert!(painted.matches(&with_effect(|_| {})));

        let changes: [(&str, fn(&mut BackdropEffect)); 9] = [
            ("texture", |effect| effect.textures[0].size[0] += 1),
            ("steps", |effect| {
                effect.steps.pop();
            }),
            ("workgroups", |effect| {
                if let EffectStep::Compute { workgroups, .. } = &mut effect.steps[0] {
                    workgroups[0] += 1;
                }
            }),
            ("binding", |effect| {
                if let EffectStep::Compute { bindings, .. } = &mut effect.steps[0] {
                    bindings[0] = EffectBinding::Texture(0);
                }
            }),
            ("uniform", |effect| {
                if let EffectStep::Draw { bindings, .. } = &mut effect.steps[1] {
                    for binding in bindings {
                        if let EffectBinding::Uniform(values) = binding {
                            let mut changed = values.to_vec();
                            changed[0] += 0.5;
                            *values = changed.into();
                        }
                    }
                }
            }),
            ("flipped uniform coordinates", |effect| {
                let EffectStep::Draw { bindings, .. } = &mut effect.steps[1] else {
                    panic!("expected a draw");
                };
                let EffectBinding::Uniform(values) = &mut bindings[0] else {
                    panic!("expected area parameters");
                };
                let values = Rc::make_mut(values);
                values[1] = -values[1];
                values[3] = -values[3];
            }),
            ("shader", |effect| {
                if let EffectStep::Draw { shader, .. } = &mut effect.steps[1] {
                    shader.source = "another";
                }
            }),
            ("blend", |effect| {
                if let EffectStep::Draw { blend, .. } = &mut effect.steps[1] {
                    *blend = match blend {
                        EffectBlend::Replace => EffectBlend::SourceOver,
                        EffectBlend::SourceOver => EffectBlend::Replace,
                    };
                }
            }),
            ("vertices", |effect| {
                if let EffectStep::Draw { vertices, .. } = &mut effect.steps[1] {
                    vertices.end += 1;
                }
            }),
        ];
        for (name, change) in changes {
            assert!(!painted.matches(&with_effect(change)), "{name}");
        }
    }

    #[test]
    fn a_custom_pass_is_never_recorded_or_matched() {
        let plain = scene(&[]);
        let mut with_custom = scene(&[]);
        with_custom.customs.push(PaintCustom {
            order: 0,
            bounds: bounds(0.),
            content_mask: ContentMask { bounds: bounds(0.) },
            reads_target: false,
            data: Rc::new(()),
        });
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&plain));
        assert!(!painted.matches(&with_custom));
        assert!(!painted.record(&with_custom));
        assert!(!painted.matches(&plain));
        assert!(painted.record(&plain));
        assert!(painted.matches(&plain));
    }

    #[test]
    fn recycled_kept_images_match_across_pointer_swaps_and_reject_unsafe_cases() {
        use crate::{EffectContents, EffectFormat, EffectShader, EffectTexture, ScaledPixels};
        const KEPT_SHADER: EffectShader = EffectShader {
            label: "kept_test",
            source: "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.); }
                     @fragment fn fs() -> @location(0) vec4f { return vec4f(1.); }",
            half_source: None,
        };
        let make_kept = |size: [u32; 2]| {
            Rc::new(EffectImage {
                texture: EffectTexture {
                    size,
                    format: EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                contents: EffectContents::Kept,
            })
        };
        let rect = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(w), ScaledPixels(h)),
        };
        let write_step = |image: &Rc<EffectImage>, blend, area| EffectStep::Draw {
            shader: KEPT_SHADER,
            vertex: "vs",
            fragment: "fs",
            bindings: vec![EffectBinding::Frame, EffectBinding::Image(image.clone())],
            target: EffectTarget::Kept,
            blend,
            vertices: 0..3,
            area,
        };
        let read_step = |image: &Rc<EffectImage>, area| EffectStep::Draw {
            shader: KEPT_SHADER,
            vertex: "vs",
            fragment: "fs",
            bindings: vec![EffectBinding::Frame, EffectBinding::Image(image.clone())],
            target: EffectTarget::Frame,
            blend: EffectBlend::Replace,
            vertices: 0..3,
            area: Some(area),
        };
        let group_scene = |img_a: &Rc<EffectImage>, img_b: &Rc<EffectImage>, swap_readers: bool| {
            let mut s = scene(&[]);
            let a = rect(0., 0., 20., 20.);
            let b = rect(30., 0., 20., 20.);
            for (area, img) in [(a, img_a), (b, img_b)] {
                s.insert_primitive(PaintCustom::backdrop_effect(
                    Rc::new(BackdropEffect {
                        bounds: area,
                        textures: Vec::new(),
                        steps: vec![write_step(img, EffectBlend::Replace, None)],
                    }),
                    ContentMask { bounds: area },
                ));
            }
            let (read_a, read_b) = if swap_readers {
                (img_b, img_a)
            } else {
                (img_a, img_b)
            };
            for (area, img) in [(a, read_a), (b, read_b)] {
                s.insert_primitive(PaintCustom::backdrop_effect(
                    Rc::new(BackdropEffect {
                        bounds: area,
                        textures: Vec::new(),
                        steps: vec![read_step(img, area)],
                    }),
                    ContentMask { bounds: area },
                ));
            }
            s.finish();
            s
        };

        let img1 = make_kept([64, 64]);
        let img2 = make_kept([64, 64]);
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&group_scene(&img1, &img2, false)));
        assert!(painted.matches(&group_scene(&img2, &img1, false)));
        assert!(painted.matches(&group_scene(
            &make_kept([64, 64]),
            &make_kept([64, 64]),
            false
        )));
        assert!(!painted.matches(&group_scene(&make_kept([128, 64]), &img2, false)));
        assert!(!painted.matches(&group_scene(&img1, &img2, true)));

        let unsafe_cases: [(&str, Box<dyn Fn(&Rc<EffectImage>) -> Scene>); 4] = [
            (
                "read_before_write",
                Box::new(|img| {
                    let area = rect(0., 0., 20., 20.);
                    let mut s = scene(&[]);
                    s.insert_primitive(PaintCustom::backdrop_effect(
                        Rc::new(BackdropEffect {
                            bounds: area,
                            textures: Vec::new(),
                            steps: vec![read_step(img, area)],
                        }),
                        ContentMask { bounds: area },
                    ));
                    s.finish();
                    s
                }),
            ),
            (
                "blended_first_write",
                Box::new(|img| {
                    let area = rect(0., 0., 20., 20.);
                    let mut s = scene(&[]);
                    s.insert_primitive(PaintCustom::backdrop_effect(
                        Rc::new(BackdropEffect {
                            bounds: area,
                            textures: Vec::new(),
                            steps: vec![write_step(img, EffectBlend::SourceOver, None)],
                        }),
                        ContentMask { bounds: area },
                    ));
                    s.finish();
                    s
                }),
            ),
            (
                "partial_first_write",
                Box::new(|img| {
                    let area = rect(0., 0., 20., 20.);
                    let mut s = scene(&[]);
                    s.insert_primitive(PaintCustom::backdrop_effect(
                        Rc::new(BackdropEffect {
                            bounds: area,
                            textures: Vec::new(),
                            steps: vec![write_step(img, EffectBlend::Replace, Some(area))],
                        }),
                        ContentMask { bounds: area },
                    ));
                    s.finish();
                    s
                }),
            ),
            (
                "reader_outside_writer",
                Box::new(|img| {
                    let writer = rect(0., 0., 20., 20.);
                    let reader = rect(0., 0., 30., 20.);
                    let mut s = scene(&[]);
                    s.insert_primitive(PaintCustom::backdrop_effect(
                        Rc::new(BackdropEffect {
                            bounds: writer,
                            textures: Vec::new(),
                            steps: vec![write_step(img, EffectBlend::Replace, None)],
                        }),
                        ContentMask { bounds: writer },
                    ));
                    s.insert_primitive(PaintCustom::backdrop_effect(
                        Rc::new(BackdropEffect {
                            bounds: reader,
                            textures: Vec::new(),
                            steps: vec![read_step(img, reader)],
                        }),
                        ContentMask { bounds: reader },
                    ));
                    s.finish();
                    s
                }),
            ),
        ];

        for (name, build) in unsafe_cases {
            let a = make_kept([64, 64]);
            let b = make_kept([64, 64]);
            let mut pf = PaintedFrame::default();
            assert!(pf.record(&build(&a)), "{name} record");
            assert!(pf.matches(&build(&a)), "{name} same pointer");
            assert!(
                !pf.matches(&build(&b)),
                "{name} fresh pointer must not match"
            );
        }
    }

    #[test]
    fn record_with_damage_matches_record_and_falls_back_on_mismatch() {
        use crate::{EffectContents, EffectFormat, EffectShader, EffectTexture, ScaledPixels};
        let img_a = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [32, 32],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Kept,
        });
        let img_b = Rc::new(EffectImage {
            texture: EffectTexture {
                size: [32, 32],
                format: EffectFormat::Rgba8Unorm,
                mip_levels: 1,
            },
            contents: EffectContents::Kept,
        });
        let build = |img: &Rc<EffectImage>, x: f32| {
            let area = Bounds {
                origin: point(ScaledPixels(x), ScaledPixels(0.)),
                size: size(ScaledPixels(32.), ScaledPixels(32.)),
            };
            let shader = EffectShader {
                label: "record_with_damage",
                source: "",
                half_source: None,
            };
            let mut s = Scene::default();
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(BackdropEffect {
                    bounds: area,
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader,
                        vertex: "v",
                        fragment: "keep",
                        bindings: vec![EffectBinding::Frame, EffectBinding::Image(img.clone())],
                        target: EffectTarget::Kept,
                        blend: EffectBlend::Replace,
                        vertices: 0..3,
                        area: None,
                    }],
                }),
                ContentMask { bounds: area },
            ));
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(BackdropEffect {
                    bounds: area,
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader,
                        vertex: "v",
                        fragment: "over",
                        bindings: vec![EffectBinding::Image(img.clone())],
                        target: EffectTarget::Frame,
                        blend: EffectBlend::SourceOver,
                        vertices: 0..3,
                        area: Some(area),
                    }],
                }),
                ContentMask { bounds: area },
            ));
            s.finish();
            s
        };

        let mut first = build(&img_a, 0.);
        let equivalent = build(&img_b, 0.);
        let moved = build(&img_b, 16.);

        let mut damage = super::super::FrameDamage::default();
        damage.advance(
            &first,
            &crate::AtlasChanges::default(),
            super::super::FrameTarget {
                width: 128,
                height: 128,
                clear_color: [0.; 4],
            },
            2,
        );

        let mut via_damage = PaintedFrame::default();
        assert!(via_damage.record_with_damage(&first, &damage));
        assert!(via_damage.matches(&first));
        assert!(via_damage.matches(&equivalent));
        assert!(!via_damage.matches(&moved));

        assert!(via_damage.record_with_damage(&moved, &damage));
        assert!(via_damage.matches(&moved));
        assert!(!via_damage.matches(&first));

        let original = std::mem::replace(&mut first.customs, moved.customs.clone());
        assert!(via_damage.record_with_damage(&first, &damage));
        assert!(via_damage.matches(&moved));
        first.customs = original;

        damage.reset();
        assert!(via_damage.record_with_damage(&first, &damage));
        assert!(via_damage.matches(&equivalent));
    }

    #[test]
    fn branchless_primitive_equality_matches_partial_eq_for_nan_signed_zero_and_infinity() {
        let mut neg_zero_scene = Scene::default();
        let neg_zero_bounds = Bounds {
            origin: point(ScaledPixels(-0.0), ScaledPixels(1.0)),
            size: size(ScaledPixels(10.0), ScaledPixels(10.0)),
        };
        let pos_zero_bounds = Bounds {
            origin: point(ScaledPixels(0.0), ScaledPixels(1.0)),
            size: size(ScaledPixels(10.0), ScaledPixels(10.0)),
        };
        let mask = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size: size(ScaledPixels(100.0), ScaledPixels(100.0)),
            },
        };
        neg_zero_scene.quads.push(Quad {
            bounds: neg_zero_bounds,
            content_mask: mask,
            background: crate::Background::from(crate::Hsla {
                h: -0.0,
                s: 0.5,
                l: 0.5,
                a: 1.0,
            }),
            ..Quad::default()
        });
        neg_zero_scene.subpixel_sprites.push(SubpixelSprite {
            order: 1,
            pad: 0,
            tile: AtlasTile {
                texture_id: crate::AtlasTextureId {
                    index: 0,
                    kind: crate::AtlasTextureKind::Subpixel,
                },
                tile_id: crate::TileId(1),
                padding: 0,
                bounds: Bounds::new(
                    point(crate::DevicePixels(0), crate::DevicePixels(0)),
                    size(crate::DevicePixels(4), crate::DevicePixels(4)),
                ),
            },
            bounds: neg_zero_bounds,
            content_mask: mask,
            color: crate::Hsla {
                h: -0.0,
                s: 0.0,
                l: 0.0,
                a: 1.0,
            },
            transformation: TransformationMatrix::unit(),
        });

        let make_pos_zero = || {
            let mut s = Scene::default();
            s.quads.push(Quad {
                bounds: pos_zero_bounds,
                content_mask: mask,
                background: crate::Background::from(crate::Hsla {
                    h: 0.0,
                    s: 0.5,
                    l: 0.5,
                    a: 1.0,
                }),
                ..Quad::default()
            });
            s.subpixel_sprites.push(SubpixelSprite {
                bounds: pos_zero_bounds,
                color: crate::Hsla {
                    h: 0.0,
                    s: 0.0,
                    l: 0.0,
                    a: 1.0,
                },
                ..neg_zero_scene.subpixel_sprites[0]
            });
            s
        };
        let pos_zero_scene = make_pos_zero();

        let mut pf = PaintedFrame::default();
        assert!(pf.record(&neg_zero_scene));
        assert!(pf.matches(&pos_zero_scene));

        // NaN in an IEEE-compared float field must never match, even against itself.
        let mut nan_scene = make_pos_zero();
        nan_scene.quads[0].bounds.origin.x = ScaledPixels(f32::NAN);
        assert!(pf.record(&nan_scene));
        assert!(!pf.matches(&nan_scene));

        let mut nan_sprite_scene = make_pos_zero();
        nan_sprite_scene.subpixel_sprites[0].color.a = f32::NAN;
        assert!(pf.record(&nan_sprite_scene));
        assert!(!pf.matches(&nan_sprite_scene));

        // +Inf == +Inf must match, while +Inf != -Inf must not.
        let mut inf_scene = make_pos_zero();
        inf_scene.quads[0].corner_radii.top_left = ScaledPixels(f32::INFINITY);
        let mut neg_inf_scene = make_pos_zero();
        neg_inf_scene.quads[0].corner_radii.top_left = ScaledPixels(f32::NEG_INFINITY);
        assert!(pf.record(&inf_scene));
        assert!(pf.matches(&inf_scene));
        assert!(!pf.matches(&neg_inf_scene));

        // Background::gradient_angle uses canonical_float_bits, so NaN matches NaN.
        let mut grad_nan_scene = Scene::default();
        grad_nan_scene.quads.push(Quad {
            bounds: pos_zero_bounds,
            content_mask: mask,
            background: crate::linear_gradient(
                f32::NAN,
                crate::linear_color_stop(crate::black(), 0.0),
                crate::linear_color_stop(crate::white(), 1.0),
            ),
            ..Quad::default()
        });
        assert!(pf.record(&grad_nan_scene));
        assert!(pf.matches(&grad_nan_scene));
    }

    #[test]
    fn reused_effects_fast_paths_match_and_detect_clip_order_and_rebuilt_changes() {
        use crate::{
            BackdropEffect, EffectBinding, EffectBlend, EffectContents, EffectFormat, EffectImage,
            EffectShader, EffectStep, EffectTarget, EffectTexture,
        };
        let shader = EffectShader {
            label: "reused_effects",
            source: "",
            half_source: None,
        };
        let area = Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(64.), ScaledPixels(64.)),
        };
        let clip_a = ContentMask { bounds: area };
        let clip_b = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(4.), ScaledPixels(4.)),
                size: size(ScaledPixels(40.), ScaledPixels(40.)),
            },
        };
        let glass = Rc::new(BackdropEffect {
            bounds: area,
            textures: Vec::new(),
            steps: vec![EffectStep::Draw {
                shader,
                vertex: "v",
                fragment: "glass",
                bindings: vec![EffectBinding::Frame],
                target: EffectTarget::Frame,
                blend: EffectBlend::SourceOver,
                vertices: 0..3,
                area: None,
            }],
        });

        // 1. All-reused effects hit the pointer fast path and detect clip / order changes.
        let mut s1 = Scene::default();
        s1.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip_a));
        s1.finish();

        let mut s1_same = Scene::default();
        s1_same.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip_a));
        s1_same.finish();

        let mut s1_clip = Scene::default();
        s1_clip.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip_b));
        s1_clip.finish();

        let mut s1_order = Scene::default();
        s1_order.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip_a));
        s1_order.finish();
        s1_order.customs[0].order += 1;

        let mut pf = PaintedFrame::default();
        assert!(pf.record(&s1));
        assert!(pf.matches(&s1_same));
        assert!(!pf.matches(&s1_clip));
        assert!(!pf.matches(&s1_order));

        // 2. Mixed scene: reused non-kept effect + rebuilt 2-step kept writer + rebuilt reader.
        let kept_tex = EffectTexture {
            size: [64, 64],
            format: EffectFormat::Rgba8Unorm,
            mip_levels: 1,
        };
        let build_mixed = |clip: ContentMask<ScaledPixels>, x: f32| {
            let img = Rc::new(EffectImage {
                texture: kept_tex,
                contents: EffectContents::Kept,
            });
            let group_area = Bounds {
                origin: point(ScaledPixels(x), ScaledPixels(0.)),
                size: size(ScaledPixels(64.), ScaledPixels(64.)),
            };
            let mut s = Scene::default();
            s.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip));
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(BackdropEffect {
                    bounds: group_area,
                    textures: Vec::new(),
                    steps: vec![
                        EffectStep::Draw {
                            shader,
                            vertex: "v",
                            fragment: "keep",
                            bindings: vec![
                                EffectBinding::FramePixel,
                                EffectBinding::Image(img.clone()),
                            ],
                            target: EffectTarget::Kept,
                            blend: EffectBlend::Replace,
                            vertices: 0..3,
                            area: None,
                        },
                        EffectStep::Draw {
                            shader,
                            vertex: "v",
                            fragment: "clear",
                            bindings: Vec::new(),
                            target: EffectTarget::Frame,
                            blend: EffectBlend::Replace,
                            vertices: 0..3,
                            area: None,
                        },
                    ],
                }),
                ContentMask { bounds: group_area },
            ));
            s.insert_primitive(PaintCustom::backdrop_effect(
                Rc::new(BackdropEffect {
                    bounds: group_area,
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader,
                        vertex: "v",
                        fragment: "over",
                        bindings: vec![EffectBinding::Image(img)],
                        target: EffectTarget::Frame,
                        blend: EffectBlend::SourceOver,
                        vertices: 0..3,
                        area: None,
                    }],
                }),
                ContentMask { bounds: group_area },
            ));
            s.finish();
            s
        };

        let mixed_a = build_mixed(clip_a, 0.);
        let mixed_same = build_mixed(clip_a, 0.);
        let mixed_glass_clip = build_mixed(clip_b, 0.);
        let mixed_group_moved = build_mixed(clip_a, 8.);

        assert!(pf.record(&mixed_a));
        assert!(pf.matches(&mixed_same));
        // Second call exercises cached `uses_kept` on the reused non-kept effect.
        assert!(pf.matches(&mixed_same));
        assert!(!pf.matches(&mixed_glass_clip));
        assert!(!pf.matches(&mixed_group_moved));

        // 3. Large effect list capacity shrinks after recording small frames.
        let mut big = Scene::default();
        for _ in 0..300 {
            big.insert_primitive(PaintCustom::backdrop_effect(glass.clone(), clip_a));
        }
        big.finish();
        assert!(pf.record(&big));
        assert!(pf.effects.capacity() >= 300);
        assert!(pf.record(&s1));
        assert!(pf.record(&s1));
        assert!(pf.effects.capacity() <= 256);
    }
}
