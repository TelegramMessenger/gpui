use std::rc::Rc;

use crate::{
    AtlasTile, BorderStyle, Bounds, ContentMask, Corners, Edges, EffectImage, Hsla, PaintCustom,
    PolychromeSprite, Primitive, Quad, ScaledPixels, Scene, Shadow, Underline, hsla, point, size,
    test_effects,
};

/// A scene that changes a little in every frame, the same way in every run, to compare drawing
/// only the changes with drawing everything. It fits a target of 128 × 128 pixels.
pub struct ChangingScene {
    random: Random,
    tile: AtlasTile,
    effect_image: Option<Rc<EffectImage>>,
    primitives: Vec<Primitive>,
}

impl ChangingScene {
    /// Creates a scene whose sprites show `tile`.
    pub fn new(seed: u32, tile: AtlasTile) -> Self {
        let mut random = Random::new(seed);
        let primitives = (0..24).map(|_| random.primitive(tile)).collect();
        Self {
            random,
            tile,
            effect_image: None,
            primitives,
        }
    }

    /// Also changes backdrop effects, some of which read the frame.
    pub fn with_effects(mut self) -> Self {
        let image = self.effect_image.insert(test_effects::green_image());
        for at in [6, 12, 18] {
            self.primitives.insert(at, self.random.effect(image));
        }
        self
    }

    /// Adds, removes, replaces or reorders a few primitives and paints them.
    pub fn next_frame(&mut self) -> Scene {
        let Self {
            random,
            tile,
            effect_image,
            primitives,
        } = self;
        let mut new_primitive = |random: &mut Random| match effect_image {
            Some(image) if random.below(6) == 0 => random.effect(image),
            _ => random.primitive(*tile),
        };
        for _ in 0..=random.below(2) {
            let at = random.below(primitives.len() as u32) as usize;
            let other = random.below(primitives.len() as u32) as usize;
            match random.below(4) {
                0 => primitives.swap(at, other),
                1 => primitives[at] = new_primitive(random),
                2 => primitives.insert(at, new_primitive(random)),
                _ => drop(primitives.remove(at)),
            }
            if primitives.len() < 12 {
                primitives.push(new_primitive(random));
            }
        }
        let mut scene = Scene::default();
        for primitive in primitives {
            scene.insert_primitive(primitive.clone());
        }
        scene.finish();
        scene
    }
}

/// Pseudorandom numbers that are the same in every run.
struct Random(u32);

impl Random {
    fn new(seed: u32) -> Self {
        Self(if seed == 0 { 0x9e37_79b9 } else { seed })
    }

    fn below(&mut self, end: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 % end
    }

    fn bounds(&mut self) -> Bounds<ScaledPixels> {
        scaled_bounds(
            self.below(220) as f32 / 2.0 - 10.0,
            self.below(220) as f32 / 2.0 - 10.0,
            self.below(80) as f32 / 2.0,
            self.below(80) as f32 / 2.0,
        )
    }

    fn color(&mut self) -> Hsla {
        let alpha = [0.3, 0.7, 1.0][self.below(3) as usize];
        hsla(self.below(100) as f32 / 100.0, 1.0, 0.5, alpha)
    }

    fn content_mask(&mut self) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: if self.below(3) == 0 {
                self.bounds()
            } else {
                scaled_bounds(0.0, 0.0, 128.0, 128.0)
            },
        }
    }

    fn effect(&mut self, image: &Rc<EffectImage>) -> Primitive {
        const FRAME: [u32; 2] = [128, 128];
        let bounds = self.bounds();
        let area = [
            bounds.origin.x.0,
            bounds.origin.y.0,
            bounds.size.width.0 + 1.0,
            bounds.size.height.0 + 1.0,
        ];
        let effect = match self.below(4) {
            0 => test_effects::inversion(area, FRAME),
            1 => test_effects::channel_rotation(area, FRAME),
            2 => test_effects::image_over(image.clone(), area, FRAME),
            _ => test_effects::mirror(area, FRAME),
        };
        PaintCustom::backdrop_effect(Rc::new(effect), self.content_mask()).into()
    }

    fn primitive(&mut self, tile: AtlasTile) -> Primitive {
        let bounds = self.bounds();
        let content_mask = self.content_mask();
        let color = self.color();
        let corner_radii = Corners::all((self.below(12) as f32).into());
        match self.below(5) {
            0 => Shadow {
                order: 0,
                blur_radius: (self.below(6) as f32).into(),
                bounds,
                corner_radii,
                content_mask,
                color,
                shape_bounds: bounds,
                shape_corner_radii: corner_radii,
                inset: false.into(),
                corner_curve: Default::default(),
                pad: 0,
            }
            .into(),
            1 => Underline {
                order: 0,
                wave_thickness: 1.0.into(),
                bounds,
                content_mask,
                color,
                thickness: 1.0.into(),
                wavy: (self.below(2) == 0).into(),
            }
            .into(),
            2 => PolychromeSprite {
                order: 0,
                corner_curve: Default::default(),
                pad: 0,
                tile,
                grayscale: false.into(),
                opacity: 0.8,
                bounds,
                content_mask,
                corner_radii,
            }
            .into(),
            _ => Quad {
                order: 0,
                border_style: BorderStyle::Solid,
                corner_curve: Default::default(),
                bounds,
                content_mask,
                background: color.into(),
                border_color: self.color(),
                corner_radii,
                border_widths: Edges::all((self.below(3) as f32).into()),
            }
            .into(),
        }
    }
}

fn scaled_bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
    Bounds {
        origin: point(x.into(), y.into()),
        size: size(width.into(), height.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AtlasTextureId, AtlasTextureKind, DevicePixels, TileId};

    #[test]
    fn zero_seed_changes_between_frames() {
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(1),
            padding: 0,
            bounds: Bounds {
                origin: point(DevicePixels(0), DevicePixels(0)),
                size: size(DevicePixels(8), DevicePixels(8)),
            },
        };
        let mut scenes = ChangingScene::new(0, tile).with_effects();
        let first = scenes.next_frame();
        assert!(first.len() > first.customs.len());

        let changed = (0..8).any(|_| {
            let next = scenes.next_frame();
            next.shadows != first.shadows
                || next.quads != first.quads
                || next.underlines != first.underlines
                || next.polychrome_sprites != first.polychrome_sprites
        });
        assert!(changed);

        let repeat = ChangingScene::new(0, tile).with_effects().next_frame();
        assert_eq!(repeat.quads, first.quads);
        assert_eq!(repeat.shadows, first.shadows);

        let seed_one = ChangingScene::new(1, tile).with_effects().next_frame();
        assert_ne!(seed_one.quads, first.quads);
    }
}
