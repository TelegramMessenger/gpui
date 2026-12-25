use super::{
    CompositeGroup, DrawOrder, MonochromeSprite, PaintCustom, PaintedPath, PolychromeSprite, Quad,
    Scene, Shadow, SubpixelSprite, Underline,
};
use crate::effect::EffectImages;

/// What a scene painted, kept to tell whether a later scene looks the same.
#[derive(Default)]
pub struct PaintedFrame {
    shadows: Vec<Shadow>,
    quads: Vec<Quad>,
    paths: Vec<PaintedPath>,
    underlines: Vec<Underline>,
    monochrome_sprites: GapSprites,
    subpixel_sprites: Vec<SubpixelSprite>,
    polychrome_sprites: Vec<PolychromeSprite>,
    effects: Vec<(DrawOrder, u64)>,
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
        if has_outside_content(scene) {
            self.recorded = false;
            return false;
        }
        record_slice(&mut self.shadows, &scene.shadows);
        record_slice(&mut self.quads, &scene.quads);
        record_slice(&mut self.paths, &scene.paths);
        record_slice(&mut self.underlines, &scene.underlines);
        self.monochrome_sprites.record(&scene.monochrome_sprites);
        record_slice(&mut self.subpixel_sprites, &scene.subpixel_sprites);
        record_slice(&mut self.polychrome_sprites, &scene.polychrome_sprites);
        self.effects.clear();
        self.effects.extend(effects(scene));
        self.effect_images.keep(scene);
        record_slice(&mut self.groups, &scene.composite.groups);
        self.root_opacity = scene.composite.root_opacity;
        self.recorded = true;
        true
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
            // An animated effect is often the only difference.
            && self.effects.iter().copied().eq(effects(scene))
            && self.groups == scene.composite.groups
            && self.quads == scene.quads
            // A spinner or a progress ring changes only paths, and there are far fewer of
            // them than glyphs.
            && self.paths == scene.paths
            && self.monochrome_sprites.matches(&scene.monochrome_sprites)
            && self.subpixel_sprites == scene.subpixel_sprites
            && self.polychrome_sprites == scene.polychrome_sprites
            && self.shadows == scene.shadows
            && self.underlines == scene.underlines
    }
}

fn effects(scene: &Scene) -> impl Iterator<Item = (DrawOrder, u64)> {
    scene
        .customs
        .iter()
        .filter_map(|custom| Some((custom.order, custom.effect()?.content_key())))
}

#[derive(Default)]
struct GapSprites {
    data: Vec<MonochromeSprite>,
    gap_start: usize,
    gap_len: usize,
}

#[inline(always)]
fn pair_u32(a: u32, b: u32) -> u64 {
    u64::from(a) | (u64::from(b) << 32)
}

#[inline(always)]
fn pair_f32(a: f32, b: f32) -> u64 {
    pair_u32(a.to_bits(), b.to_bits())
}

#[inline(always)]
fn same_sprite_bits(a: &MonochromeSprite, b: &MonochromeSprite) -> bool {
    let diff = (pair_u32(a.order, a.animation.raw()) ^ pair_u32(b.order, b.animation.raw()))
        | (pair_u32(a.tile.texture_id.index, a.tile.texture_id.kind as u32)
            ^ pair_u32(b.tile.texture_id.index, b.tile.texture_id.kind as u32))
        | (pair_u32(a.tile.tile_id.0, a.tile.padding) ^ pair_u32(b.tile.tile_id.0, b.tile.padding))
        | (pair_u32(
            a.tile.bounds.origin.x.0 as u32,
            a.tile.bounds.origin.y.0 as u32,
        ) ^ pair_u32(
            b.tile.bounds.origin.x.0 as u32,
            b.tile.bounds.origin.y.0 as u32,
        ))
        | (pair_u32(
            a.tile.bounds.size.width.0 as u32,
            a.tile.bounds.size.height.0 as u32,
        ) ^ pair_u32(
            b.tile.bounds.size.width.0 as u32,
            b.tile.bounds.size.height.0 as u32,
        ))
        | (pair_f32(a.bounds.origin.x.0, a.bounds.origin.y.0)
            ^ pair_f32(b.bounds.origin.x.0, b.bounds.origin.y.0))
        | (pair_f32(a.bounds.size.width.0, a.bounds.size.height.0)
            ^ pair_f32(b.bounds.size.width.0, b.bounds.size.height.0))
        | (pair_f32(
            a.content_mask.bounds.origin.x.0,
            a.content_mask.bounds.origin.y.0,
        ) ^ pair_f32(
            b.content_mask.bounds.origin.x.0,
            b.content_mask.bounds.origin.y.0,
        ))
        | (pair_f32(
            a.content_mask.bounds.size.width.0,
            a.content_mask.bounds.size.height.0,
        ) ^ pair_f32(
            b.content_mask.bounds.size.width.0,
            b.content_mask.bounds.size.height.0,
        ))
        | (pair_f32(a.color.h, a.color.s) ^ pair_f32(b.color.h, b.color.s))
        | (pair_f32(a.color.l, a.color.a) ^ pair_f32(b.color.l, b.color.a))
        | (pair_f32(
            a.transformation.rotation_scale[0][0],
            a.transformation.rotation_scale[0][1],
        ) ^ pair_f32(
            b.transformation.rotation_scale[0][0],
            b.transformation.rotation_scale[0][1],
        ))
        | (pair_f32(
            a.transformation.rotation_scale[1][0],
            a.transformation.rotation_scale[1][1],
        ) ^ pair_f32(
            b.transformation.rotation_scale[1][0],
            b.transformation.rotation_scale[1][1],
        ))
        | (pair_f32(
            a.transformation.translation[0],
            a.transformation.translation[1],
        ) ^ pair_f32(
            b.transformation.translation[0],
            b.transformation.translation[1],
        ));
    diff == 0
}

#[inline]
fn common_prefix(a: &[MonochromeSprite], b: &[MonochromeSprite]) -> usize {
    let limit = a.len().min(b.len());
    let mut i = 0;
    while i < limit && same_sprite_bits(&a[i], &b[i]) {
        i += 1;
    }
    i
}

#[inline]
fn common_suffix(a: &[MonochromeSprite], b: &[MonochromeSprite], limit: usize) -> usize {
    let mut count = 0;
    while count < limit && same_sprite_bits(&a[a.len() - 1 - count], &b[b.len() - 1 - count]) {
        count += 1;
    }
    count
}

impl GapSprites {
    const SLACK: usize = 256;

    #[inline(always)]
    fn len(&self) -> usize {
        self.data.len() - self.gap_len
    }

    #[inline(always)]
    fn front(&self) -> &[MonochromeSprite] {
        &self.data[..self.gap_start]
    }

    #[inline(always)]
    fn back(&self) -> &[MonochromeSprite] {
        &self.data[self.gap_start + self.gap_len..]
    }

    #[inline]
    fn matches(&self, current: &[MonochromeSprite]) -> bool {
        let front = self.front();
        let back = self.back();
        current.len() == front.len() + back.len()
            && current[..front.len()] == *front
            && current[front.len()..] == *back
    }

    fn record(&mut self, current: &[MonochromeSprite]) {
        let old_len = self.len();
        let new_len = current.len();
        let recent = old_len.max(new_len);
        if self.data.capacity() > 1024.max(recent * 4) {
            self.data = current.to_vec();
            self.gap_start = new_len;
            self.gap_len = 0;
            return;
        }
        if old_len == 0 {
            self.data.clear();
            self.data.extend_from_slice(current);
            self.gap_start = new_len;
            self.gap_len = 0;
            return;
        }
        let front = self.front();
        let back = self.back();
        let common = old_len.min(new_len);
        let front_prefix = common_prefix(front, current);
        let prefix = if front_prefix == front.len() && front_prefix < common {
            front_prefix + common_prefix(back, &current[front_prefix..])
        } else {
            front_prefix
        };
        let max_suffix = common - prefix;
        let back_limit = back.len().min(max_suffix);
        let back_suffix = common_suffix(back, current, back_limit);
        let suffix = if back_suffix == back.len() && back_suffix < max_suffix {
            let rem = max_suffix - back_suffix;
            back_suffix + common_suffix(front, &current[..new_len - back_suffix], rem)
        } else {
            back_suffix
        };
        let old_mid_len = old_len - prefix - suffix;
        let new_mid = &current[prefix..new_len - suffix];
        if old_mid_len == 0 && new_mid.is_empty() {
            return;
        }
        if prefix == 0 && suffix == 0 {
            self.data.clear();
            self.data.extend_from_slice(current);
            self.gap_start = new_len;
            self.gap_len = 0;
            return;
        }
        let target_gap = prefix + old_mid_len;
        if self.gap_start < target_gap {
            let shift = target_gap - self.gap_start;
            self.data.copy_within(
                self.gap_start + self.gap_len..self.gap_start + self.gap_len + shift,
                self.gap_start,
            );
            self.gap_start = target_gap;
        } else if self.gap_start > target_gap {
            self.data
                .copy_within(target_gap..self.gap_start, target_gap + self.gap_len);
            self.gap_start = target_gap;
        }
        if new_mid.len() <= old_mid_len + self.gap_len {
            self.data[prefix..prefix + new_mid.len()].copy_from_slice(new_mid);
            self.gap_len = old_mid_len + self.gap_len - new_mid.len();
            self.gap_start = prefix + new_mid.len();
            return;
        }
        let slack = Self::SLACK;
        let mut next = Vec::with_capacity(new_len + slack);
        next.extend_from_slice(&current[..prefix + new_mid.len()]);
        if !new_mid.is_empty() {
            next.resize(prefix + new_mid.len() + slack, new_mid[0]);
        } else {
            next.resize(prefix + slack, current[0]);
        }
        next.extend_from_slice(&current[new_len - suffix..]);
        self.data = next;
        self.gap_start = prefix + new_mid.len();
        self.gap_len = slack;
    }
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

        let changes: [(&str, fn(&mut BackdropEffect)); 8] = [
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
    fn gap_sprites_matches_vec_across_edits_moves_and_edge_floats() {
        let sprite = |order: u32, x: f32| MonochromeSprite {
            order,
            animation: SpriteAnimationId::NONE,
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: 0,
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(order),
                padding: 0,
                bounds: Bounds {
                    origin: point(crate::DevicePixels(0), crate::DevicePixels(0)),
                    size: size(crate::DevicePixels(8), crate::DevicePixels(8)),
                },
            },
            bounds: bounds(x),
            content_mask: ContentMask { bounds: bounds(0.) },
            color: black(),
            transformation: TransformationMatrix::unit(),
        };

        let mut gap = GapSprites::default();
        let mut state: Vec<MonochromeSprite> = (0..64).map(|i| sprite(i, i as f32)).collect();
        gap.record(&state);
        assert!(gap.matches(&state));

        state.insert(20, sprite(200, 20.5));
        gap.record(&state);
        assert!(gap.matches(&state));
        assert!(gap.gap_len > 0);

        state.drain(40..45);
        gap.record(&state);
        assert!(gap.matches(&state));

        state.splice(5..8, [sprite(301, 5.1), sprite(302, 5.2)]);
        gap.record(&state);
        assert!(gap.matches(&state));

        let orig = state[10];
        let mut neg = orig;
        neg.transformation.translation[0] = -0.0;
        state[10] = neg;
        assert!(gap.matches(&state));
        gap.record(&state);
        assert!(gap.matches(&state));
        state[10] = orig;
        gap.record(&state);
        assert!(gap.matches(&state));

        let mut with_nan = sprite(12, f32::NAN);
        with_nan.order = 12;
        state[12] = with_nan;
        gap.record(&state);
        assert_eq!(gap.matches(&state), state == state);

        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        let mut next_u32 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng as u32
        };
        state = (0..128).map(|i| sprite(i, i as f32)).collect();
        gap.record(&state);
        assert!(gap.matches(&state));
        for step in 0..200u32 {
            let op = next_u32() % 5;
            match op {
                0 if !state.is_empty() => {
                    let at = next_u32() as usize % state.len();
                    state[at] = sprite(step + 1000, step as f32);
                }
                1 => {
                    let at = next_u32() as usize % (state.len() + 1);
                    state.insert(at, sprite(step + 2000, step as f32));
                }
                2 if !state.is_empty() => {
                    let at = next_u32() as usize % state.len();
                    state.remove(at);
                }
                3 => {
                    let mut wrong = state.clone();
                    if !wrong.is_empty() {
                        let at = next_u32() as usize % wrong.len();
                        wrong[at].order ^= 1;
                        assert!(!gap.matches(&wrong));
                    }
                    continue;
                }
                _ => {
                    let len = (next_u32() % 40) as usize;
                    state = (0..len)
                        .map(|i| sprite(step * 100 + i as u32, i as f32))
                        .collect();
                }
            }
            gap.record(&state);
            assert!(gap.matches(&state));
        }

        let large: Vec<MonochromeSprite> = (0..2048).map(|i| sprite(i, i as f32)).collect();
        gap.record(&large);
        let peak = gap.data.capacity();
        let small = [sprite(1, 1.0)];
        gap.record(&small);
        assert!(gap.matches(&small));
        gap.record(&[sprite(2, 2.0)]);
        assert!(gap.data.capacity() < peak);
        assert!(gap.matches(&[sprite(2, 2.0)]));
    }

    #[test]
    fn same_sprite_bits_detects_every_field_change() {
        let base = MonochromeSprite {
            order: 1,
            animation: SpriteAnimationId::NONE,
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: 2,
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(3),
                padding: 4,
                bounds: Bounds {
                    origin: point(crate::DevicePixels(5), crate::DevicePixels(6)),
                    size: size(crate::DevicePixels(7), crate::DevicePixels(8)),
                },
            },
            bounds: bounds(9.0),
            content_mask: ContentMask {
                bounds: bounds(10.0),
            },
            color: black(),
            transformation: TransformationMatrix::unit(),
        };
        assert!(same_sprite_bits(&base, &base));

        let mut changed = base;
        changed.order = 2;
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.tile.texture_id.index = 99;
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.tile.tile_id = TileId(99);
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.tile.padding = 99;
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.tile.texture_id.kind = AtlasTextureKind::Subpixel;
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.tile.bounds.size.height = crate::DevicePixels(9);
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.content_mask.bounds.origin.y = crate::ScaledPixels(1.0);
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.color = white();
        assert!(!same_sprite_bits(&base, &changed));
        changed = base;
        changed.transformation.translation[1] = -0.0;
        assert!(!same_sprite_bits(&base, &changed));
    }
}
