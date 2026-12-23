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
    monochrome_sprites: Vec<MonochromeSprite>,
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
            record_slice(&mut self.shadows, &[]);
            record_slice(&mut self.quads, &[]);
            record_slice(&mut self.paths, &[]);
            record_slice(&mut self.underlines, &[]);
            record_slice(&mut self.monochrome_sprites, &[]);
            record_slice(&mut self.subpixel_sprites, &[]);
            record_slice(&mut self.polychrome_sprites, &[]);
            record_slice(&mut self.groups, &[]);
            record_effects(&mut self.effects, std::iter::empty(), 0);
            self.effect_images = EffectImages::default();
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
        record_effects(&mut self.effects, effects(scene), scene.customs.len());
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
            && self.groups.len() == scene.composite.groups.len()
            && self.effects.len() == scene.customs.len()
            // An animated effect is often the only difference.
            && self.effects.iter().copied().eq(effects(scene))
            && self.groups == scene.composite.groups
            && self.quads == scene.quads
            && self.monochrome_sprites == scene.monochrome_sprites
            && self.subpixel_sprites == scene.subpixel_sprites
            && self.polychrome_sprites == scene.polychrome_sprites
            && self.shadows == scene.shadows
            && self.underlines == scene.underlines
            && self.paths == scene.paths
    }
}

fn effects(scene: &Scene) -> impl Iterator<Item = (DrawOrder, u64)> {
    scene
        .customs
        .iter()
        .filter_map(|custom| Some((custom.order, custom.effect()?.content_key())))
}

fn record_effects(
    previous: &mut Vec<(DrawOrder, u64)>,
    current: impl Iterator<Item = (DrawOrder, u64)>,
    current_len: usize,
) {
    let recent = previous.len().max(current_len);
    if previous.capacity() > 1024.max(recent * 4) {
        *previous = current.collect();
    } else {
        previous.clear();
        previous.extend(current);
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
        BackdropEffect, Bounds, ContentMask, EffectBinding, EffectBlend, EffectImage, EffectStep,
        PaintCustom, ScaledPixels, point, px, size, test_effects,
    };
    use std::rc::Rc;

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
    fn outside_content_clears_state_and_releases_large_buffers_after_two_frames() {
        let image = test_effects::green_image();
        let mut rich = Scene::default();
        rich.set_composite_recording(true);
        rich.push_layer();
        rich.quads.resize(2048, quad(0.));
        rich.insert_primitive(PaintCustom::backdrop_effect(
            Rc::new(test_effects::image_over(
                image.clone(),
                [0., 0., 8., 8.],
                [64, 64],
            )),
            ContentMask { bounds: bounds(0.) },
        ));
        rich.pop_layer();
        rich.finish();

        let mut with_custom = scene(&[]);
        with_custom.customs.push(PaintCustom {
            order: 0,
            bounds: bounds(0.),
            content_mask: ContentMask { bounds: bounds(0.) },
            reads_target: false,
            data: Rc::new(()),
        });

        let mut painted = PaintedFrame::default();
        assert!(painted.record(&rich));
        let peak_quads = painted.quads.capacity();
        assert!(peak_quads >= 2048);
        assert_eq!(Rc::weak_count(&image), 1);

        assert!(!painted.record(&with_custom));
        assert!(painted.quads.is_empty());
        assert!(painted.effects.is_empty());
        assert!(painted.groups.is_empty());
        assert_eq!(Rc::weak_count(&image), 0);
        assert_eq!(painted.quads.capacity(), peak_quads);

        assert!(!painted.record(&with_custom));
        assert!(painted.quads.capacity() < peak_quads);
        assert!(!painted.matches(&rich));
    }

    #[test]
    fn releases_a_large_effects_buffer_after_two_empty_frames() {
        let effect = Rc::new(test_effects::channel_rotation([0., 0., 8., 8.], [64, 64]));
        let mut large = Scene::default();
        large.customs.extend((0..2048).map(|_| {
            PaintCustom::backdrop_effect(effect.clone(), ContentMask { bounds: bounds(0.) })
        }));
        let empty = scene(&[]);

        let mut painted = PaintedFrame::default();
        assert!(painted.record(&large));
        let peak = painted.effects.capacity();
        assert!(peak > 1024);

        assert!(painted.record(&empty));
        assert_eq!(painted.effects.capacity(), peak);
        assert!(painted.record(&empty));
        assert!(painted.effects.capacity() < peak);
        assert!(painted.matches(&empty));
    }

    #[test]
    fn a_scene_with_a_different_group_count_does_not_match() {
        let with_groups = |count| {
            let mut scene = Scene::default();
            scene.set_composite_recording(true);
            for i in 0..count {
                scene.push_layer();
                scene.insert_primitive(quad(i as f32));
                scene.pop_layer();
            }
            scene.finish();
            scene
        };
        let mut painted = PaintedFrame::default();
        assert!(painted.record(&with_groups(1)));
        assert!(painted.matches(&with_groups(1)));
        assert!(!painted.matches(&with_groups(0)));
        assert!(!painted.matches(&with_groups(2)));
    }
}
