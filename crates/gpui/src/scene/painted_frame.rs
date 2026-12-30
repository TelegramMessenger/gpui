use std::cell::RefCell;

use super::{
    BatchIterator, CompositeGroup, DrawOrder, MonochromeSprite, PaintCustom, PaintedPath,
    PolychromeSprite, PrimitiveBatch, Quad, Scene, Shadow, SubpixelSprite, Underline,
};
use crate::effect::{CanonicalKeptImages, EffectImages};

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
    effects: Vec<(DrawOrder, u64)>,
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

    /// Like [`Self::record`], reusing effect content keys that `damage` already computed for
    /// this finished `scene`.
    pub fn record_with_damage(&mut self, scene: &Scene, damage: &super::FrameDamage) -> bool {
        self.record_inner(scene, damage.recorded_effects(scene))
    }

    fn record_inner(
        &mut self,
        scene: &Scene,
        precomputed_effects: Option<&[(DrawOrder, u64)]>,
    ) -> bool {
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
        self.effects.clear();
        if let Some(precomputed) = precomputed_effects {
            self.effects.extend_from_slice(precomputed);
        } else {
            let kept = self.kept_images.get_mut();
            kept.populate(scene);
            self.effects.extend(effects(scene, kept));
            kept.clear_and_trim();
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
            && self.quads == scene.quads
            // A spinner or a progress ring changes only paths, and there are far fewer of
            // them than glyphs.
            && self.paths == scene.paths
            && self.monochrome_sprites == scene.monochrome_sprites
            && self.subpixel_sprites == scene.subpixel_sprites
            && self.polychrome_sprites == scene.polychrome_sprites
            && self.shadows == scene.shadows
            && self.underlines == scene.underlines
            && {
                let mut kept = self.kept_images.borrow_mut();
                kept.populate(scene);
                let matched = self.effects.iter().copied().eq(effects(scene, &kept));
                kept.clear_and_trim();
                matched
            }
    }
}

fn effects<'a>(
    scene: &'a Scene,
    kept: &'a CanonicalKeptImages,
) -> impl Iterator<Item = (DrawOrder, u64)> + 'a {
    scene
        .customs
        .iter()
        .filter_map(|custom| Some((custom.order, custom.effect()?.content_key_with(kept))))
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

        let first = build(&img_a, 0.);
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

        // Recording a different scene whose finish_id does not match `damage` falls back cleanly.
        assert!(via_damage.record_with_damage(&moved, &damage));
        assert!(via_damage.matches(&moved));
        assert!(!via_damage.matches(&first));

        // After `damage.reset()`, `record_with_damage` falls back cleanly as well.
        damage.reset();
        assert!(via_damage.record_with_damage(&first, &damage));
        assert!(via_damage.matches(&equivalent));
    }
}
