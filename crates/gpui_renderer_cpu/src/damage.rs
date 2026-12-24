//! Conservative redraw for GPUI versions without frame damage tracking.
//! Plain quad scenes can be compared exactly. Any other scene requires a
//! full redraw, including when switching back to a plain quad scene.
use gpui::{Bounds, DevicePixels, Quad, Scene, point};
use smallvec::{SmallVec, smallvec};

use crate::renderer::covered;

pub const MAX_DAMAGE_REGIONS: usize = 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRegion {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl DamageRegion {
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn include(&mut self, other: Self) {
        if other.is_empty() {
            return;
        }
        if self.is_empty() {
            *self = other;
        } else {
            self.left = self.left.min(other.left);
            self.top = self.top.min(other.top);
            self.right = self.right.max(other.right);
            self.bottom = self.bottom.max(other.bottom);
        }
    }
}

impl From<DamageRegion> for Bounds<DevicePixels> {
    fn from(region: DamageRegion) -> Self {
        Self::from_corners(
            point(DevicePixels(region.left), DevicePixels(region.top)),
            point(DevicePixels(region.right), DevicePixels(region.bottom)),
        )
    }
}

#[derive(Default)]
pub(crate) struct FrameDamage {
    previous: Option<DamageRegion>,
    quads: Vec<Quad>,
}

impl FrameDamage {
    pub(crate) fn matches(&self, scene: &Scene) -> bool {
        self.previous.is_some()
            && scene.len() == scene.quads.len()
            && scene.quads.len() == self.quads.len()
            && scene
                .quads
                .iter()
                .zip(&self.quads)
                .all(|(a, b)| same_quad(a, b))
    }

    pub(crate) fn advance(
        &mut self,
        scene: &Scene,
        whole: DamageRegion,
        age: usize,
    ) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        if scene.len() != scene.quads.len() {
            self.previous = None;
            self.quads.clear();
            return smallvec![whole];
        }
        let mut changed = whole;
        if age == 1 && self.previous == Some(whole) && scene.quads.len() == self.quads.len() {
            changed = DamageRegion::default();
            for (old, new) in self.quads.iter().zip(&scene.quads) {
                if !same_quad(old, new) {
                    for quad in [old, new] {
                        changed.include(covered(&quad.bounds, &quad.content_mask, whole));
                    }
                }
            }
        }
        self.previous = Some(whole);
        self.quads.clone_from(&scene.quads);
        if changed.is_empty() {
            SmallVec::new()
        } else {
            smallvec![changed]
        }
    }
}

fn same_quad(a: &Quad, b: &Quad) -> bool {
    #[cfg(gpui_corner_curve)]
    if a.corner_curve != b.corner_curve {
        return false;
    }
    a.order == b.order
        && a.border_style == b.border_style
        && a.bounds == b.bounds
        && a.content_mask == b.content_mask
        && a.background == b.background
        && a.border_color == b.border_color
        && a.corner_radii == b.corner_radii
        && a.border_widths == b.border_widths
}
