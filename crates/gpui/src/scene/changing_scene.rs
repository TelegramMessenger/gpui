use crate::{
    AtlasTile, BorderStyle, Bounds, ContentMask, Corners, Edges, Hsla, PolychromeSprite, Primitive,
    Quad, ScaledPixels, Scene, Shadow, Underline, hsla, point, size,
};

/// A scene that changes a little in every frame, the same way in every run, to compare drawing
/// only the changes with drawing everything. It fits a target of 128 × 128 pixels.
pub struct ChangingScene {
    random: Random,
    tile: AtlasTile,
    primitives: Vec<Primitive>,
}

impl ChangingScene {
    /// Creates a scene whose sprites show `tile`.
    pub fn new(seed: u32, tile: AtlasTile) -> Self {
        let mut random = Random(seed);
        let primitives = (0..24).map(|_| random.primitive(tile)).collect();
        Self {
            random,
            tile,
            primitives,
        }
    }

    /// Adds, removes, replaces or reorders a few primitives and paints them.
    pub fn next_frame(&mut self) -> Scene {
        let Self {
            random,
            tile,
            primitives,
        } = self;
        for _ in 0..=random.below(2) {
            let at = random.below(primitives.len() as u32) as usize;
            let other = random.below(primitives.len() as u32) as usize;
            match random.below(4) {
                0 => primitives.swap(at, other),
                1 => primitives[at] = random.primitive(*tile),
                2 => primitives.insert(at, random.primitive(*tile)),
                _ => drop(primitives.remove(at)),
            }
            if primitives.len() < 12 {
                primitives.push(random.primitive(*tile));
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

    fn primitive(&mut self, tile: AtlasTile) -> Primitive {
        let bounds = self.bounds();
        let content_mask = ContentMask {
            bounds: if self.below(3) == 0 {
                self.bounds()
            } else {
                scaled_bounds(0.0, 0.0, 128.0, 128.0)
            },
        };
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
