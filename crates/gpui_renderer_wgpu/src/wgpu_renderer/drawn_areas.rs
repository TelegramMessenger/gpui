use super::{Scissor, effect::effect_scissor_in};
use gpui::{
    Bounds, ContentMask, DevicePixels, PlacedEffect, PrimitiveBatch, ScaledPixels, Scene, Size,
};

pub(super) const SCENE_PASS: &str = "main_pass";

/// The area that each scene pass of a frame draws in, for devices that load and store all of the
/// render area in every pass.
///
/// It is known only when a pass has ended. That is early enough: wgpu encodes the passes when the
/// encoder is finished.
#[derive(Default)]
pub(super) struct DrawnAreas {
    passes: Vec<Option<[u32; 4]>>,
    open: Option<Drawn>,
}

struct Drawn {
    size: Size<DevicePixels>,
    /// The corners of the redrawn parts of the frame.
    limit: [f32; 4],
    /// The corners of what was drawn.
    drawn: Option<[f32; 4]>,
}

fn union(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}

fn corners((x, y, width, height): Scissor) -> [f32; 4] {
    [x as f32, y as f32, (x + width) as f32, (y + height) as f32]
}

impl DrawnAreas {
    const USED: bool = cfg!(any(test, target_os = "android"));

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Ends the last pass and begins the next. `loads` is false for a pass that clears the frame.
    pub(super) fn begin(
        &mut self,
        loads: bool,
        size: Size<DevicePixels>,
        parts: &[Option<Scissor>],
    ) {
        if !Self::USED {
            return;
        }
        self.end();
        self.passes.push(None);
        let whole = (0, 0, size.width.0 as u32, size.height.0 as u32);
        let parts = parts.iter().map(|part| corners(part.unwrap_or(whole)));
        self.open = parts.reduce(union).filter(|_| loads).map(|limit| Drawn {
            size,
            limit,
            drawn: None,
        });
    }

    fn end(&mut self) {
        let Some(Drawn {
            limit,
            drawn: Some(drawn),
            ..
        }) = self.open.take()
        else {
            return;
        };
        let (left, top) = (
            drawn[0].floor().max(limit[0]),
            drawn[1].floor().max(limit[1]),
        );
        let (right, bottom) = (drawn[2].ceil().min(limit[2]), drawn[3].ceil().min(limit[3]));
        if left < right
            && top < bottom
            && let Some(area) = self.passes.last_mut()
        {
            *area = Some([left, top, right - left, bottom - top].map(|side| side as u32));
        }
    }

    pub(super) fn take(&mut self) -> Vec<Option<[u32; 4]>> {
        self.end();
        std::mem::take(&mut self.passes)
    }

    /// The pass draws in every redrawn part.
    pub(super) fn add_parts(&mut self) {
        if let Some(open) = &mut self.open {
            open.drawn = Some(open.limit);
        }
    }

    fn add(&mut self, bounds: Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>) {
        let Some(open) = &mut self.open else { return };
        let clipped = bounds.intersect(&mask.bounds);
        let sides = [
            clipped.left().0,
            clipped.top().0,
            clipped.right().0,
            clipped.bottom().0,
        ];
        if !sides.iter().all(|side| side.is_finite()) {
            open.drawn = Some(open.limit);
        } else if sides[0] < sides[2] && sides[1] < sides[3] {
            open.drawn = Some(open.drawn.map_or(sides, |drawn| union(drawn, sides)));
        }
    }

    pub(super) fn add_effects(&mut self, effects: &[&PlacedEffect]) {
        let Some(open) = &mut self.open else { return };
        for placed in effects {
            if let Some([x, y, width, height]) = effect_scissor_in(placed, open.size, None) {
                let sides = corners((x, y, width, height));
                open.drawn = Some(open.drawn.map_or(sides, |drawn| union(drawn, sides)));
            }
        }
    }

    pub(super) fn add_quads(&mut self, quads: &[gpui::Quad]) {
        if self.open.is_some() {
            for quad in quads {
                self.add(quad.bounds, &quad.content_mask);
            }
        }
    }

    pub(super) fn add_customs(&mut self, customs: &[gpui::PaintCustom]) {
        for custom in customs {
            self.add(custom.bounds, &custom.content_mask);
        }
    }

    /// Adds a batch by the same bounds that decide whether an item is in a redrawn part.
    pub(super) fn add_batch(&mut self, scene: &Scene, batch: &PrimitiveBatch) {
        if self.open.is_none() {
            return;
        }
        match batch {
            PrimitiveBatch::Quads(range) => self.add_quads(&scene.quads[range.clone()]),
            PrimitiveBatch::Customs(range) => self.add_customs(&scene.customs[range.clone()]),
            PrimitiveBatch::Shadows(range) => {
                for shadow in &scene.shadows[range.clone()] {
                    self.add(shadow.bounds, &shadow.content_mask);
                }
            }
            PrimitiveBatch::Paths(range) => {
                for path in &scene.paths[range.clone()] {
                    self.add(path.bounds(), path.content_mask());
                }
            }
            PrimitiveBatch::Underlines(range) => {
                for line in &scene.underlines[range.clone()] {
                    self.add(line.bounds, &line.content_mask);
                }
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                for sprite in &scene.monochrome_sprites[range.clone()] {
                    let bounds = sprite.transformation.transform_bounds(sprite.bounds);
                    self.add(bounds, &sprite.content_mask);
                }
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                for sprite in &scene.subpixel_sprites[range.clone()] {
                    let bounds = sprite.transformation.transform_bounds(sprite.bounds);
                    self.add(bounds, &sprite.content_mask);
                }
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                for sprite in &scene.polychrome_sprites[range.clone()] {
                    self.add(sprite.bounds, &sprite.content_mask);
                }
            }
            PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{DevicePixels, Quad, ScaledPixels, point, size};

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds::new(
            point(ScaledPixels(x), ScaledPixels(y)),
            size(ScaledPixels(width), ScaledPixels(height)),
        )
    }

    fn quad(at: Bounds<ScaledPixels>, mask: Bounds<ScaledPixels>) -> Quad {
        Quad {
            bounds: at,
            content_mask: ContentMask { bounds: mask },
            ..Default::default()
        }
    }

    #[test]
    fn a_pass_takes_the_pixels_it_draws_and_no_others() {
        let frame = size(DevicePixels(100), DevicePixels(200));
        let all = bounds(0., 0., 100., 200.);
        let mut areas = DrawnAreas::default();
        areas.begin(false, frame, &[None]);
        areas.add_quads(&[quad(all, all)]);
        areas.begin(true, frame, &[None]);
        areas.add_quads(&[
            quad(bounds(10.5, 20.2, 5., 5.), all),
            quad(bounds(30., 40., 500., 10.), bounds(0., 0., 60., 200.)),
            quad(bounds(0., 0., 10., 10.), bounds(50., 50., 5., 5.)),
        ]);
        areas.begin(true, frame, &[None]);
        areas.begin(true, frame, &[Some((5, 5, 10, 10)), Some((40, 50, 20, 20))]);
        areas.add_quads(&[quad(all, all)]);
        areas.begin(true, frame, &[Some((5, 5, 10, 10))]);
        areas.add_parts();
        areas.begin(true, frame, &[None]);
        areas.add_quads(&[quad(bounds(f32::NAN, 0., 1., 1.), bounds(f32::NAN, 0., 1., 1.))]);
        assert_eq!(
            areas.take(),
            [
                None,
                Some([10, 20, 50, 30]),
                None,
                Some([5, 5, 55, 65]),
                Some([5, 5, 10, 10]),
                Some([0, 0, 100, 200]),
            ]
        );
        assert!(areas.take().is_empty());
    }
}
