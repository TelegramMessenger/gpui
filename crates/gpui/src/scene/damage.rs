use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
};

use gpui_util::collections::FxHasher;
use smallvec::SmallVec;

use super::painted_frame::has_outside_content;
use crate::{
    AtlasChanges, AtlasTile, Bounds, ContentMask, DevicePixels, Hsla, MonochromeSprite,
    PaintCustom, PolychromeSprite, PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow,
    SpriteAnimationId, SubpixelSprite, TransformationMatrix, Underline, effect::EffectImages,
    point,
};

/// A rectangle of the render target, in whole device pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRegion {
    /// The first damaged column.
    pub left: i32,
    /// The first damaged row.
    pub top: i32,
    /// The column after the last damaged one.
    pub right: i32,
    /// The row after the last damaged one.
    pub bottom: i32,
}

impl DamageRegion {
    /// The pixels a primitive can touch, with a pixel to spare for antialiased edges.
    #[inline]
    fn painted(bounds: &Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>) -> Self {
        let mut left = bounds.origin.x.0;
        let mut top = bounds.origin.y.0;
        let mut right = left + bounds.size.width.0;
        let mut bottom = top + bounds.size.height.0;
        let clip_left = mask.bounds.origin.x.0;
        let clip_top = mask.bounds.origin.y.0;
        let clip_right = clip_left + mask.bounds.size.width.0;
        let clip_bottom = clip_top + mask.bounds.size.height.0;
        let is_whole = left >= clip_left
            && top >= clip_top
            && right <= clip_right
            && bottom <= clip_bottom
            && bounds.size.width.0 > 0.0
            && bounds.size.height.0 > 0.0;
        if !is_whole {
            let clipped = bounds.intersect(&mask.bounds);
            if clipped.is_empty() {
                return Self::default();
            }
            left = clipped.origin.x.0;
            top = clipped.origin.y.0;
            right = left + clipped.size.width.0;
            bottom = top + clipped.size.height.0;
        }
        Self {
            left: floor(left).saturating_sub(1),
            top: floor(top).saturating_sub(1),
            right: ceil(right).saturating_add(1),
            bottom: ceil(bottom).saturating_add(1),
        }
    }

    /// Whether the region covers no pixels.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    #[inline(always)]
    fn contains(self, other: Self) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }

    #[inline(always)]
    fn union_non_empty(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    #[inline(always)]
    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        self.union_non_empty(other)
    }

    /// The pixels in both regions, which is an empty region if there are none.
    #[inline(always)]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    /// How many pixels a region covers that isn't empty and was clipped to the target.
    #[inline(always)]
    pub fn area(self) -> i64 {
        (i64::from(self.right) - i64::from(self.left))
            * (i64::from(self.bottom) - i64::from(self.top))
    }
}

/// Like `value.floor() as i32`, without a call into the math library.
#[inline(always)]
fn floor(value: f32) -> i32 {
    let whole = value as i32;
    whole.saturating_sub(i32::from(whole as f32 > value))
}

/// Like `value.ceil() as i32`, without a call into the math library.
#[inline(always)]
fn ceil(value: f32) -> i32 {
    let whole = value as i32;
    whole.saturating_add(i32::from((whole as f32) < value))
}

impl From<DamageRegion> for Bounds<DevicePixels> {
    fn from(region: DamageRegion) -> Self {
        Self::from_corners(
            point(DevicePixels(region.left), DevicePixels(region.top)),
            point(DevicePixels(region.right), DevicePixels(region.bottom)),
        )
    }
}

/// Limits both the search per changed primitive and the number of rectangles drawn.
pub const MAX_DAMAGE_REGIONS: usize = 8;

/// The part of a frame to redraw.
#[derive(Clone, Debug, Default)]
pub struct Damage {
    /// The smallest rectangle that covers everything to redraw.
    pub bounds: DamageRegion,
    regions: [DamageRegion; MAX_DAMAGE_REGIONS],
    areas: [i64; MAX_DAMAGE_REGIONS],
    /// Zero means to use `bounds` alone.
    count: usize,
    /// How often no slot was free. The more often, the more pixels a change may add to a region,
    /// so that frames that change everywhere take few searches for the closest regions.
    overflows: i64,
}

impl Damage {
    fn add(&mut self, region: DamageRegion) {
        if region.is_empty() {
            return;
        }
        if self.count == 0 {
            self.bounds = region;
            self.regions[0] = region;
            self.areas[0] = region.area();
            self.count = 1;
            return;
        }
        if self.regions[0].contains(region) {
            return;
        }
        self.bounds = self.bounds.union_non_empty(region);
        let region_area = region.area();
        let tolerance = region_area * (1 + self.overflows);
        for index in 0..self.count {
            let prior = self.regions[index];
            let prior_area = self.areas[index];
            let joined = prior.union_non_empty(region);
            let joined_area = joined.area();
            if joined_area <= prior_area + tolerance {
                self.regions[index] = joined;
                self.areas[index] = joined_area;
                if index != 0 {
                    self.regions.swap(0, index);
                    self.areas.swap(0, index);
                }
                return;
            }
        }
        if self.count < MAX_DAMAGE_REGIONS {
            self.regions[self.count] = region;
            self.areas[self.count] = region_area;
            self.count += 1;
            return;
        }
        self.overflows += 1;
        self.join_closest(region, region_area);
        self.join_dense();
    }

    /// Joins the regions if there were too many of them and they fill at least half of `bounds`.
    /// Drawing it whole then costs less than drawing them one after another.
    fn join_dense(&mut self) {
        let area = if self.count == 0 {
            self.bounds.area()
        } else {
            self.areas[..self.count].iter().sum::<i64>()
        };
        if self.overflows > 0 && area >= self.bounds.area() / 2 {
            self.regions[0] = self.bounds;
            self.areas[0] = self.bounds.area();
            self.count = 1;
        }
    }

    /// Adds a region when every slot is taken, by joining the two regions, the new one
    /// included, whose joined rectangle covers the fewest pixels outside of them.
    fn join_closest(&mut self, region: DamageRegion, region_area: i64) {
        let mut least = i64::MAX;
        let mut closest = (0, MAX_DAMAGE_REGIONS);
        for index in 0..MAX_DAMAGE_REGIONS {
            let first = self.regions[index];
            let first_area = self.areas[index];
            for other in index + 1..=MAX_DAMAGE_REGIONS {
                let (second, second_area) = if other < MAX_DAMAGE_REGIONS {
                    (self.regions[other], self.areas[other])
                } else {
                    (region, region_area)
                };
                let extra = first.union_non_empty(second).area() - first_area - second_area;
                if extra < least {
                    least = extra;
                    closest = (index, other);
                }
            }
        }
        let (index, other) = closest;
        let second = if other < MAX_DAMAGE_REGIONS {
            self.areas[other] = region_area;
            std::mem::replace(&mut self.regions[other], region)
        } else {
            region
        };
        let joined = self.regions[index].union_non_empty(second);
        self.regions[index] = joined;
        self.areas[index] = joined.area();
    }

    fn regions(&self) -> &[DamageRegion] {
        if self.count == 0 {
            std::slice::from_ref(&self.bounds)
        } else {
            &self.regions[..self.count]
        }
    }

    /// The regions, which may overlap, if drawing them alone saves at least half the pixels
    /// of `bounds`.
    pub fn sparse_regions(&self) -> Option<&[DamageRegion]> {
        let regions = self.regions();
        (regions.len() > 1
            && regions.iter().map(|r| r.area()).sum::<i64>() <= self.bounds.area() / 2)
            .then_some(regions)
    }

    /// The regions without overlaps, so that a renderer can draw them one after another
    /// without blending a pixel twice. Empty if there is nothing to redraw.
    pub fn separate_regions(&self) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        let mut separate = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
        for &region in self.regions() {
            let mut region = region;
            // A joined region can reach one that was checked before.
            while let Some(at) = separate
                .iter()
                .position(|other| !region.intersect(*other).is_empty())
            {
                region = region.union(separate.swap_remove(at));
            }
            if !region.is_empty() {
                separate.push(region);
            }
        }
        separate
    }
}

/// What every pixel of a frame depends on besides its scene.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FrameTarget {
    /// The width in device pixels.
    pub width: u32,
    /// The height in device pixels.
    pub height: u32,
    /// The color under the scene.
    pub clear_color: [f32; 4],
}

/// Finds the part of the render target that differs from what it already holds.
///
/// Meant for renderers that draw on the processor. With a GPU, finding the changes takes more
/// processor time than it saves.
#[derive(Default)]
pub struct FrameDamage {
    target: Option<FrameTarget>,
    keys: Vec<u64>,
    regions: Vec<DamageRegion>,
    next_keys: Vec<u64>,
    next_regions: Vec<DamageRegion>,
    batches: Vec<PrimitiveBatch>,
    scratch: MatchScratch,
    effect_images: EffectImages,
    /// What changed in each of the latest frames, one per buffer of the swap chain.
    /// The buffer about to be drawn into was last drawn that many frames ago.
    recent: VecDeque<Damage>,
}

impl FrameDamage {
    /// Makes the next frames redraw everything, because the buffers' contents are unknown.
    pub fn reset(&mut self) {
        self.target = None;
        self.keys = Vec::new();
        self.regions = Vec::new();
        self.next_keys = Vec::new();
        self.next_regions = Vec::new();
        self.batches = Vec::new();
        self.scratch = MatchScratch::default();
        self.effect_images = EffectImages::default();
    }

    /// Records `scene` as the next frame and returns the regions to redraw in a buffer
    /// that was last drawn `buffer_count` frames ago.
    ///
    /// What custom passes, surfaces and native views show isn't part of the scene. A frame
    /// with them is redrawn in full, and so is the one after it.
    ///
    /// A changed pixel below a backdrop effect can change everything that the effect draws.
    /// The regions don't include that. A renderer that draws effects has to add it.
    pub fn advance(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let whole = DamageRegion {
            left: 0,
            top: 0,
            right: target.width as i32,
            bottom: target.height as i32,
        };
        let has_outside_content = has_outside_content(scene);
        self.batches.clear();
        if !has_outside_content {
            self.batches.extend(scene.batches());
        }
        painted_in_order(scene, &self.batches, &mut self.next_keys);
        let measure = regions_in_order(scene, &self.batches);
        if has_outside_content || self.target != Some(target) || buffer_count > self.recent.len() {
            measure_primitives(
                &self.keys,
                &self.regions,
                &self.next_keys,
                &mut self.next_regions,
                measure,
            );
            self.target = (!has_outside_content).then_some(target);
            self.recent.clear();
            self.recent.resize(
                buffer_count,
                Damage {
                    bounds: whole,
                    ..Damage::default()
                },
            );
        } else {
            let mut changed = Damage::default();
            match atlas {
                AtlasChanges::Tiles(_) => {
                    let mut add = |region: DamageRegion| changed.add(region.intersect(whole));
                    changed_primitives(
                        &self.keys,
                        &self.regions,
                        &self.next_keys,
                        &mut self.next_regions,
                        &mut self.scratch,
                        measure,
                        &mut add,
                    );
                    repainted_tiles(scene, atlas, add);
                }
                AtlasChanges::Everything => {
                    measure_primitives(
                        &self.keys,
                        &self.regions,
                        &self.next_keys,
                        &mut self.next_regions,
                        measure,
                    );
                    changed.add(whole);
                }
            }
            changed.join_dense();
            self.recent.push_back(changed);
            while self.recent.len() > buffer_count {
                self.recent.pop_front();
            }
        }
        std::mem::swap(&mut self.keys, &mut self.next_keys);
        std::mem::swap(&mut self.regions, &mut self.next_regions);
        self.effect_images.keep(scene);
        let mut redraw = Damage::default();
        for frame in &self.recent {
            for &region in frame.regions() {
                redraw.add(region);
            }
        }
        redraw
    }
}

fn painted_in_order(scene: &Scene, batches: &[PrimitiveBatch], keys: &mut Vec<u64>) {
    keys.clear();
    keys.reserve(scene.len());
    for batch in batches {
        match batch {
            PrimitiveBatch::Shadows(range) => {
                keys.extend(scene.shadows[range.clone()].iter().map(shadow_key));
            }
            PrimitiveBatch::Quads(range) => {
                keys.extend(scene.quads[range.clone()].iter().map(quad_key));
            }
            PrimitiveBatch::Paths(range) => {
                keys.extend(
                    scene.paths[range.clone()]
                        .iter()
                        .map(|path| key(2, &(&path.paint, path.tiles.geometry_key()))),
                );
            }
            PrimitiveBatch::Underlines(range) => {
                keys.extend(scene.underlines[range.clone()].iter().map(underline_key));
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                keys.extend(
                    scene.monochrome_sprites[range.clone()]
                        .iter()
                        .map(monochrome_sprite_key),
                );
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                keys.extend(
                    scene.subpixel_sprites[range.clone()]
                        .iter()
                        .map(subpixel_sprite_key),
                );
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                keys.extend(
                    scene.polychrome_sprites[range.clone()]
                        .iter()
                        .map(polychrome_sprite_key),
                );
            }
            PrimitiveBatch::Customs(range) => {
                keys.extend(
                    scene.customs[range.clone()]
                        .iter()
                        .filter_map(PaintCustom::effect)
                        .map(|placed| key(7, &placed.content_key())),
                );
            }
            PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
        }
    }
}

/// Measures primitives by their index in the drawing order, which has to grow with every call.
fn regions_in_order<'a>(
    scene: &'a Scene,
    batches: &'a [PrimitiveBatch],
) -> impl FnMut(usize) -> DamageRegion + 'a {
    let mut rest = batches.iter();
    let mut batch = None;
    let mut start = 0;
    let mut end = 0;
    move |index| {
        while index >= end {
            let Some(next) = rest.next() else {
                return DamageRegion::default();
            };
            start = end;
            end += batch_len(next);
            batch = Some(next);
        }
        batch.map_or_else(DamageRegion::default, |batch| {
            primitive_region(scene, batch, index - start)
        })
    }
}

fn batch_len(batch: &PrimitiveBatch) -> usize {
    match batch {
        PrimitiveBatch::Shadows(range)
        | PrimitiveBatch::Quads(range)
        | PrimitiveBatch::Paths(range)
        | PrimitiveBatch::Underlines(range)
        | PrimitiveBatch::MonochromeSprites { range, .. }
        | PrimitiveBatch::SubpixelSprites { range, .. }
        | PrimitiveBatch::PolychromeSprites { range, .. }
        | PrimitiveBatch::Customs(range)
        | PrimitiveBatch::Surfaces(range)
        | PrimitiveBatch::NativeViews(range) => range.len(),
    }
}

fn primitive_region(scene: &Scene, batch: &PrimitiveBatch, offset: usize) -> DamageRegion {
    match batch {
        PrimitiveBatch::Shadows(range) => {
            let shadow = &scene.shadows[range.start + offset];
            DamageRegion::painted(&shadow.bounds, &shadow.content_mask)
        }
        PrimitiveBatch::Quads(range) => {
            let quad = &scene.quads[range.start + offset];
            DamageRegion::painted(&quad.bounds, &quad.content_mask)
        }
        PrimitiveBatch::Paths(range) => {
            let path = &scene.paths[range.start + offset];
            DamageRegion::painted(&path.bounds(), path.content_mask())
        }
        PrimitiveBatch::Underlines(range) => {
            let underline = &scene.underlines[range.start + offset];
            DamageRegion::painted(&underline.bounds, &underline.content_mask)
        }
        PrimitiveBatch::MonochromeSprites { range, .. } => {
            let sprite = &scene.monochrome_sprites[range.start + offset];
            sprite_region(&sprite.bounds, &sprite.content_mask, &sprite.transformation)
        }
        PrimitiveBatch::SubpixelSprites { range, .. } => {
            let sprite = &scene.subpixel_sprites[range.start + offset];
            sprite_region(&sprite.bounds, &sprite.content_mask, &sprite.transformation)
        }
        PrimitiveBatch::PolychromeSprites { range, .. } => {
            let sprite = &scene.polychrome_sprites[range.start + offset];
            DamageRegion::painted(&sprite.bounds, &sprite.content_mask)
        }
        PrimitiveBatch::Customs(range) => scene.customs[range.start + offset]
            .effect()
            .map_or_else(DamageRegion::default, |placed| {
                DamageRegion::painted(&placed.effect.bounds, &placed.clip)
            }),
        PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => DamageRegion::default(),
    }
}

#[inline]
fn sprite_region(
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
) -> DamageRegion {
    if transformation.is_unit() {
        DamageRegion::painted(bounds, mask)
    } else {
        DamageRegion::painted(&transformation.transform_bounds(*bounds), mask)
    }
}

#[inline(always)]
fn is_unit_exact(transformation: &TransformationMatrix) -> bool {
    const ONE: u32 = 1.0f32.to_bits();
    let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
    let [x, y] = transformation.translation;
    ((xx.to_bits() ^ ONE)
        | xy.to_bits()
        | yx.to_bits()
        | (yy.to_bits() ^ ONE)
        | x.to_bits()
        | y.to_bits())
        == 0
}

fn shadow_key(shadow: &Shadow) -> u64 {
    let Shadow {
        order: _,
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
    } = shadow;
    Key::new(0)
        .fields([
            blur_radius.0.to_bits(),
            inset.as_bool() as u32,
            *corner_curve as u32,
            u32::from(*pad),
        ])
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .bounds(shape_bounds)
        .color(color)
        .floats([
            corner_radii.top_left.0,
            corner_radii.top_right.0,
            corner_radii.bottom_right.0,
            corner_radii.bottom_left.0,
        ])
        .floats([
            shape_corner_radii.top_left.0,
            shape_corner_radii.top_right.0,
            shape_corner_radii.bottom_right.0,
            shape_corner_radii.bottom_left.0,
        ])
        .0
}

fn underline_key(underline: &Underline) -> u64 {
    let Underline {
        order: _,
        wave_thickness,
        bounds,
        content_mask,
        color,
        thickness,
        wavy,
    } = underline;
    Key::new(3)
        .fields([
            wave_thickness.0.to_bits(),
            thickness.0.to_bits(),
            wavy.as_bool() as u32,
            0,
        ])
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .color(color)
        .0
}

fn polychrome_sprite_key(sprite: &PolychromeSprite) -> u64 {
    let PolychromeSprite {
        order: _,
        corner_curve,
        pad,
        tile,
        grayscale,
        opacity,
        bounds,
        content_mask,
        corner_radii,
    } = sprite;
    Key::new(6)
        .fields([
            *corner_curve as u32,
            u32::from(*pad),
            grayscale.as_bool() as u32,
            opacity.to_bits(),
        ])
        .tile(tile)
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .floats([
            corner_radii.top_left.0,
            corner_radii.top_right.0,
            corner_radii.bottom_right.0,
            corner_radii.bottom_left.0,
        ])
        .0
}

fn key(seed: u64, primitive: &impl Hash) -> u64 {
    let mut hasher = FxHasher::default();
    seed.hash(&mut hasher);
    primitive.hash(&mut hasher);
    hasher.finish()
}

fn quad_key(quad: &Quad) -> u64 {
    let Quad {
        order: _,
        border_style,
        corner_curve,
        bounds,
        content_mask,
        background,
        border_color,
        corner_radii,
        border_widths,
    } = quad;
    // The other fields of a solid background are unused.
    let (fill, gradient) = match background.as_solid() {
        Some(color) => (color, 0),
        None => (Hsla::default(), key(1, background)),
    };
    Key::new(1)
        .fields([
            *border_style as u32,
            *corner_curve as u32,
            gradient as u32,
            (gradient >> 32) as u32,
        ])
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .color(&fill)
        .color(border_color)
        .floats([
            corner_radii.top_left.0,
            corner_radii.top_right.0,
            corner_radii.bottom_right.0,
            corner_radii.bottom_left.0,
        ])
        .floats([
            border_widths.top.0,
            border_widths.right.0,
            border_widths.bottom.0,
            border_widths.left.0,
        ])
        .0
}

fn monochrome_sprite_key(sprite: &MonochromeSprite) -> u64 {
    let MonochromeSprite {
        order: _,
        animation,
        tile,
        bounds,
        content_mask,
        color,
        transformation,
    } = sprite;
    if animation.0 == SpriteAnimationId::NONE.0 && is_unit_exact(transformation) {
        return Key::new(4)
            .tile(tile)
            .bounds(bounds)
            .bounds(&content_mask.bounds)
            .color(color)
            .0;
    }
    Key::new(8)
        .tile(tile)
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .color(color)
        .transformation(transformation, animation.0)
        .0
}

fn subpixel_sprite_key(sprite: &SubpixelSprite) -> u64 {
    let SubpixelSprite {
        order: _,
        pad,
        tile,
        bounds,
        content_mask,
        color,
        transformation,
    } = sprite;
    if *pad == 0 && is_unit_exact(transformation) {
        return Key::new(5)
            .tile(tile)
            .bounds(bounds)
            .bounds(&content_mask.bounds)
            .color(color)
            .0;
    }
    Key::new(9)
        .tile(tile)
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .color(color)
        .transformation(transformation, *pad)
        .0
}

/// Hashes four fields of a primitive at a time, because a frame has thousands of glyphs.
struct Key(u64);

impl Key {
    // The secrets of wyhash. No fields look like them, so neither factor of a product is zero,
    // which would leave the other one out of the key.
    const START: u64 = 0xe703_7ed1_a0b4_28db;
    const SECRET: u64 = 0xa076_1d64_78bd_642f;

    fn new(kind: u64) -> Self {
        Self(Self::START ^ kind)
    }

    /// Multiplies the fields and folds the product like wyhash.
    #[inline(always)]
    fn fields(self, [a, b, c, d]: [u32; 4]) -> Self {
        let first = u64::from(a) | u64::from(b) << 32;
        let second = u64::from(c) | u64::from(d) << 32;
        let product = u128::from(first ^ self.0) * u128::from(second ^ Self::SECRET);
        Self(product as u64 ^ (product >> 64) as u64)
    }

    /// Tells negative zero from zero, which at most redraws a primitive that looks the same.
    #[inline(always)]
    fn floats(self, [a, b, c, d]: [f32; 4]) -> Self {
        self.fields([a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits()])
    }

    #[inline(always)]
    fn bounds(self, bounds: &Bounds<ScaledPixels>) -> Self {
        let Bounds { origin, size } = bounds;
        self.floats([origin.x.0, origin.y.0, size.width.0, size.height.0])
    }

    #[inline(always)]
    fn color(self, color: &Hsla) -> Self {
        self.floats([color.h, color.s, color.l, color.a])
    }

    #[inline(always)]
    fn tile(self, tile: &AtlasTile) -> Self {
        let AtlasTile {
            texture_id,
            tile_id,
            padding,
            bounds: Bounds { origin, size },
        } = tile;
        self.fields([
            texture_id.index,
            texture_id.kind as u32,
            tile_id.0,
            *padding,
        ])
        .fields([
            origin.x.0 as u32,
            origin.y.0 as u32,
            size.width.0 as u32,
            size.height.0 as u32,
        ])
    }

    #[inline(always)]
    fn transformation(self, transformation: &TransformationMatrix, last: u32) -> Self {
        let [[xx, xy], [yx, yy]] = transformation.rotation_scale;
        let [x, y] = transformation.translation;
        self.floats([xx, xy, yx, yy])
            .fields([x.to_bits(), y.to_bits(), last, 0])
    }
}

#[derive(Default)]
struct MatchScratch {
    slots: Vec<u64>,
    epoch: u32,
    next: Vec<u32>,
    pairs: Vec<(usize, usize)>,
    tails: Vec<usize>,
    previous: Vec<usize>,
}

const SLOT_PAIRED: u32 = 1 << 31;
const SLOT_HAS_NEXT: u32 = 1 << 30;
const SLOT_INDEX_MASK: u32 = SLOT_HAS_NEXT - 1;
const NEXT_HAS_MORE: u32 = 1 << 31;

#[inline(always)]
fn slot_index(slots: &[u64], mask: usize, epoch: u32, keys: &[u64], key: u64) -> usize {
    debug_assert!(slots.len() > mask && (mask + 1).is_power_of_two());
    let mut slot = key as usize & mask;
    loop {
        let entry = slots[slot];
        if (entry >> 32) as u32 != epoch {
            return slot;
        }
        let idx = (entry as u32 & SLOT_INDEX_MASK) as usize;
        if keys[idx] == key {
            return slot;
        }
        slot = (slot + 1) & mask;
    }
}

#[inline]
fn measure_primitives(
    before_keys: &[u64],
    before_regions: &[DamageRegion],
    after_keys: &[u64],
    after_regions: &mut Vec<DamageRegion>,
    mut measure: impl FnMut(usize) -> DamageRegion,
) {
    after_regions.clear();
    after_regions.extend(after_keys.iter().enumerate().map(|(index, &key)| {
        if before_keys.get(index) == Some(&key) {
            before_regions[index]
        } else {
            measure(index)
        }
    }));
}

fn changed_primitives(
    before_keys: &[u64],
    before_regions: &[DamageRegion],
    after_keys: &[u64],
    after_regions: &mut Vec<DamageRegion>,
    scratch: &mut MatchScratch,
    mut measure: impl FnMut(usize) -> DamageRegion,
    mut add: impl FnMut(DamageRegion),
) {
    let prefix = before_keys
        .iter()
        .zip(after_keys.iter())
        .take_while(|(old, new)| old == new)
        .count();
    let before_tail = &before_keys[prefix..];
    let after_tail = &after_keys[prefix..];
    let suffix = before_tail
        .iter()
        .rev()
        .zip(after_tail.iter().rev())
        .take_while(|(old, new)| old == new)
        .count();
    let before_mid_len = before_tail.len() - suffix;
    let after_mid_len = after_tail.len() - suffix;
    let before_mid = &before_tail[..before_mid_len];
    let after_mid = &after_tail[..after_mid_len];
    let before_mid_regions = &before_regions[prefix..prefix + before_mid_len];

    after_regions.clear();
    after_regions.reserve(after_keys.len());
    after_regions.extend_from_slice(&before_regions[..prefix]);

    if let Some(changes) = replacements(before_mid, after_mid) {
        let base = after_regions.len();
        after_regions.extend_from_slice(before_mid_regions);
        for &i in &changes {
            add(before_mid_regions[i]);
        }
        for i in changes {
            let region = measure(prefix + i);
            after_regions[base + i] = region;
            add(region);
        }
    } else if before_mid.is_empty()
        || after_mid.is_empty()
        || (before_mid_len == 1 && after_mid_len == 1)
    {
        for &region in before_mid_regions {
            add(region);
        }
        after_regions.extend((0..after_mid_len).map(|index| {
            let region = measure(prefix + index);
            add(region);
            region
        }));
    } else {
        matches(before_mid, after_mid, scratch);
        let kept = if scratch.pairs.is_sorted_by_key(|&(old, _)| old) {
            scratch.pairs.as_slice()
        } else {
            longest_increasing(
                &mut scratch.pairs,
                &mut scratch.tails,
                &mut scratch.previous,
            )
        };
        for index in gaps(before_mid_len, kept.iter().map(|pair| pair.0)) {
            add(before_mid_regions[index]);
        }
        let mut kept_iter = kept.iter().copied();
        let mut next_kept = kept_iter.next();
        after_regions.extend((0..after_mid_len).map(|index| match next_kept {
            Some((old, new)) if new == index => {
                next_kept = kept_iter.next();
                before_mid_regions[old]
            }
            _ => {
                let region = measure(prefix + index);
                add(region);
                region
            }
        }));
    }

    after_regions.extend_from_slice(&before_regions[before_regions.len() - suffix..]);
}

fn replacements(before: &[u64], after: &[u64]) -> Option<SmallVec<[usize; 32]>> {
    if before.len() != after.len() || before.len() < 32 {
        return None;
    }
    let mut changes = SmallVec::<[usize; 32]>::new();
    let limit = changes.capacity().min(before.len() / 16);
    for (i, (&old, &new)) in before.iter().zip(after.iter()).enumerate() {
        if old != new {
            if changes.len() == limit {
                return None;
            }
            changes.push(i);
        }
    }
    for &old in &changes {
        if changes.iter().any(|&new| before[old] == after[new]) {
            return None;
        }
    }
    Some(changes)
}

/// The indices below `count` that aren't in `kept`, which grows.
fn gaps(count: usize, kept: impl Iterator<Item = usize>) -> impl Iterator<Item = usize> {
    let mut start = 0;
    kept.chain(std::iter::once(count)).flat_map(move |index| {
        let gap = start..index;
        start = index + 1;
        gap
    })
}

fn matches(before: &[u64], after: &[u64], scratch: &mut MatchScratch) {
    debug_assert!(before.len() < (1 << 30));
    let capacity = (before.len() * 2).next_power_of_two();
    if scratch.slots.len() < capacity {
        scratch.slots.resize(capacity, 0);
    }
    scratch.epoch = scratch.epoch.wrapping_add(1);
    if scratch.epoch == 0 {
        scratch.epoch = 1;
        scratch.slots.fill(0);
    }
    let epoch = scratch.epoch;
    let epoch_bits = u64::from(epoch) << 32;
    let mask = capacity - 1;
    let slots = &mut scratch.slots[..capacity];

    for (index, &key) in before.iter().enumerate().rev() {
        let slot = slot_index(slots, mask, epoch, before, key);
        let entry = slots[slot];
        if (entry >> 32) as u32 != epoch {
            slots[slot] = epoch_bits | (index as u64);
        } else {
            let prev = entry as u32;
            let prev_index = prev & SLOT_INDEX_MASK;
            let prev_has_next = if prev & SLOT_HAS_NEXT != 0 {
                NEXT_HAS_MORE
            } else {
                0
            };
            if scratch.next.len() <= index {
                scratch.next.resize(index + 1, 0);
            }
            scratch.next[index] = prev_index | prev_has_next;
            slots[slot] = epoch_bits | u64::from(SLOT_HAS_NEXT) | (index as u64);
        }
    }

    scratch.pairs.clear();
    scratch.pairs.reserve(before.len().min(after.len()));
    for (new_index, &key) in after.iter().enumerate() {
        let slot = slot_index(slots, mask, epoch, before, key);
        let entry = slots[slot];
        if (entry >> 32) as u32 == epoch {
            let low = entry as u32;
            if low & SLOT_PAIRED == 0 {
                let old_index = (low & SLOT_INDEX_MASK) as usize;
                scratch.pairs.push((old_index, new_index));
                if low & SLOT_HAS_NEXT != 0 {
                    let link = scratch.next[old_index];
                    let next_idx = link & !NEXT_HAS_MORE;
                    let next_has_next = if link & NEXT_HAS_MORE != 0 {
                        SLOT_HAS_NEXT
                    } else {
                        0
                    };
                    slots[slot] = epoch_bits | u64::from(next_has_next) | u64::from(next_idx);
                } else {
                    slots[slot] = epoch_bits | u64::from(SLOT_PAIRED) | (old_index as u64);
                }
            }
        }
    }
}

fn longest_increasing<'a>(
    pairs: &'a mut [(usize, usize)],
    tails: &mut Vec<usize>,
    previous: &mut Vec<usize>,
) -> &'a [(usize, usize)] {
    tails.clear();
    tails.reserve(pairs.len());
    previous.clear();
    previous.extend(pairs.iter().enumerate().map(|(index, pair)| {
        let length = match tails.last() {
            Some(&tail) if pairs[tail].0 < pair.0 => tails.len(),
            _ => tails.partition_point(|&tail| pairs[tail].0 < pair.0),
        };
        let prev = if length == 0 {
            usize::MAX
        } else {
            tails[length - 1]
        };
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
        prev
    }));
    let mut start = pairs.len();
    let mut index = tails.last().copied().unwrap_or(usize::MAX);
    while index != usize::MAX {
        start -= 1;
        pairs[start] = pairs[index];
        index = previous[index];
    }
    &pairs[start..]
}

/// Covers the sprites whose pixels in the atlas were replaced since the last frame.
fn repainted_tiles(scene: &Scene, atlas: &AtlasChanges, damage: impl FnMut(DamageRegion)) {
    if atlas.is_empty() {
        return;
    }
    let count = scene.monochrome_sprites.len()
        + scene.subpixel_sprites.len()
        + scene.polychrome_sprites.len();
    if let Some(touches) = atlas.tile_filter(count) {
        visit_repainted_tiles(scene, touches, damage);
    } else {
        // New tiles are often next to each other, and away from most of the ones in use.
        let written = atlas.written_area();
        let touches = |tile: &AtlasTile| {
            written.is_none_or(|area| area.intersects(&tile.bounds)) && atlas.touches(tile)
        };
        visit_repainted_tiles(scene, touches, damage);
    }
}

fn visit_repainted_tiles(
    scene: &Scene,
    touches: impl Fn(&AtlasTile) -> bool,
    mut damage: impl FnMut(DamageRegion),
) {
    for sprite in &scene.monochrome_sprites {
        if touches(&sprite.tile) {
            damage(sprite_region(
                &sprite.bounds,
                &sprite.content_mask,
                &sprite.transformation,
            ));
        }
    }
    for sprite in &scene.subpixel_sprites {
        if touches(&sprite.tile) {
            damage(sprite_region(
                &sprite.bounds,
                &sprite.content_mask,
                &sprite.transformation,
            ));
        }
    }
    for sprite in &scene.polychrome_sprites {
        if touches(&sprite.tile) {
            damage(DamageRegion::painted(&sprite.bounds, &sprite.content_mask));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackdropEffect, EffectImage, test_effects};
    use gpui_util::collections::FxHashMap;
    use std::rc::Rc;

    const TARGET: FrameTarget = FrameTarget {
        width: 100,
        height: 100,
        clear_color: [0.0; 4],
    };

    #[test]
    fn tile_filter_matches_individual_queries() {
        use crate::{AtlasTextureId, AtlasTextureKind, TileId, size};

        let texture = AtlasTextureId {
            kind: AtlasTextureKind::Monochrome,
            index: 0,
        };
        let other = AtlasTextureId {
            kind: AtlasTextureKind::Subpixel,
            index: 0,
        };
        let bounds = |x, y, width| {
            Bounds::new(
                point(DevicePixels(x), DevicePixels(y)),
                size(DevicePixels(width), DevicePixels(8)),
            )
        };
        let mut changes = AtlasChanges::default();
        // Фрагменты внутри широкой записи не должны скрыть её правый край.
        changes.add(texture, bounds(10, 0, 80));
        for x in (1..=15).rev() {
            changes.add(other, bounds(4 * x, 12, 3));
        }
        let check = |changes: &AtlasChanges| {
            let touches = changes.tile_filter(512).expect("индекс записей атласа");
            for texture_id in [texture, other] {
                for x in 0..=96 {
                    for y in [0, 8, 12, 20, 32, 63, 64, 72] {
                        let tile = AtlasTile {
                            texture_id,
                            tile_id: TileId(0),
                            padding: 0,
                            bounds: bounds(x, y, 2),
                        };
                        assert_eq!(touches(&tile), changes.touches(&tile), "{tile:?}");
                    }
                }
            }
        };
        check(&changes);
        let mut column = AtlasChanges::default();
        for y in (1..=8).rev() {
            column.add(texture, bounds(12, y * 8, 4));
        }
        check(&column);
        let mut scattered = AtlasChanges::default();
        for index in 0..300 {
            scattered.add(texture, bounds(4 * (index % 25), 100 + 11 * index, 2));
            scattered.add(texture, bounds(4 * (index % 25), 11 * (index % 7), 2));
        }
        check(&scattered);
        assert!(changes.tile_filter(1).is_none());
        changes.add_texture(other);
        check(&changes);
        let mut pages = AtlasChanges::default();
        for index in [0, 1, 2, 63, 64, 65, 130, u32::MAX] {
            let id = AtlasTextureId {
                kind: AtlasTextureKind::Polychrome,
                index,
            };
            if index < 64 {
                pages.add_texture(id);
            } else {
                pages.add(id, bounds(10, 0, 8));
            }
        }
        let touches = pages.tile_filter(512).unwrap();
        for index in [0, 1, 2, 3, 63, 64, 65, 66, 127, 128, 130, u32::MAX] {
            for kind in [
                AtlasTextureKind::Monochrome,
                AtlasTextureKind::Polychrome,
                AtlasTextureKind::Subpixel,
            ] {
                for x in [0, 10, 16, 18, 30] {
                    let tile = AtlasTile {
                        texture_id: AtlasTextureId { index, kind },
                        tile_id: TileId(0),
                        padding: 0,
                        bounds: bounds(x, 0, 2),
                    };
                    assert_eq!(touches(&tile), pages.touches(&tile), "{tile:?}");
                }
            }
        }
    }

    #[test]
    fn path_damage_tracks_paint_and_geometry_with_equal_bounds() {
        use crate::{PaintedPath, PathBuilder, black, px, size, white};

        let triangle = |tip| {
            let mut builder = PathBuilder::fill();
            builder.move_to(point(px(10.), px(10.)));
            builder.line_to(point(px(70.), px(10.)));
            builder.line_to(point(px(tip), px(70.)));
            builder.close();
            builder.build().expect("замкнутый треугольник")
        };
        let mask = |width| ContentMask {
            bounds: Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(width), px(100.)),
            },
        };
        let path = triangle(20.);
        let first = PaintedPath::new(path.clone(), 1., mask(100.), black().into());
        let equal = PaintedPath::new(triangle(20.), 1., mask(100.), black().into());
        let recolored = PaintedPath::new(path.clone(), 1., mask(100.), white().into());
        let resized = PaintedPath::new(path, 1., mask(90.), white().into());
        let reshaped = PaintedPath::new(triangle(60.), 1., mask(90.), white().into());
        assert!(std::sync::Arc::ptr_eq(&first.tiles, &resized.tiles));
        assert_eq!(resized.bounds(), reshaped.bounds());

        let mut history = FrameDamage::default();
        let mut changed = |path| {
            let mut scene = Scene::default();
            scene.insert_primitive(path);
            scene.finish();
            !history
                .advance(&scene, &AtlasChanges::default(), TARGET, 1)
                .separate_regions()
                .is_empty()
        };
        assert!(changed(first.clone()));
        assert_eq!(first, equal);
        assert!(!changed(equal));
        assert!(changed(recolored));
        assert!(changed(resized));
        assert!(changed(reshaped.clone()));
        assert!(!changed(reshaped));
    }

    fn quad(x: f32, y: f32) -> Quad {
        let bounds = Bounds {
            origin: crate::point(x.into(), y.into()),
            size: crate::size(10.0.into(), 10.0.into()),
        };
        Quad {
            bounds,
            content_mask: ContentMask { bounds },
            ..Quad::default()
        }
    }

    fn region(left: i32, top: i32, right: i32, bottom: i32) -> DamageRegion {
        DamageRegion {
            left,
            top,
            right,
            bottom,
        }
    }

    fn advance(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> DamageRegion {
        redraw(damage, quads, target, buffer_count).bounds
    }

    fn redraw(
        damage: &mut FrameDamage,
        quads: &[Quad],
        target: FrameTarget,
        buffer_count: usize,
    ) -> Damage {
        let mut scene = Scene::default();
        for quad in quads {
            scene.insert_primitive(*quad);
        }
        scene.finish();
        damage.advance(&scene, &AtlasChanges::default(), target, buffer_count)
    }

    #[test]
    fn damage_survives_origins_below_i32_min() {
        let bounds = Bounds::from_corners(
            point(ScaledPixels(-3e9), ScaledPixels(-3e9)),
            point(ScaledPixels(256.), ScaledPixels(256.)),
        );
        let quad = Quad {
            bounds,
            content_mask: ContentMask { bounds },
            ..Quad::default()
        };
        let target = FrameTarget {
            width: 21,
            height: 16,
            ..TARGET
        };
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], target, 1);
        assert_eq!(
            advance(&mut damage, &[quad], target, 1),
            region(0, 0, 21, 16)
        );
    }

    #[test]
    fn area_handles_widths_above_i32_max() {
        assert_eq!(
            region(-10, 0, i32::MAX, 2).area(),
            (i64::from(i32::MAX) + 10) * 2
        );
    }

    #[test]
    fn sprite_damage_clips_the_transformed_edges_and_keeps_antialiasing() {
        let bounds = quad(5., 10.).bounds;
        let mask = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(16.), ScaledPixels(18.)),
                crate::size(ScaledPixels(24.), ScaledPixels(32.)),
            ),
        };
        let turned = TransformationMatrix {
            rotation_scale: [[0., -2.], [2., 0.]],
            translation: [52.25, 1.5],
        };
        assert_eq!(
            sprite_region(&bounds, &mask, &turned),
            region(15, 17, 34, 33)
        );
        let reflected = TransformationMatrix {
            rotation_scale: [[-1., 0.], [0., 1.]],
            translation: [47.5, 28.75],
        };
        assert_eq!(
            sprite_region(&bounds, &mask, &reflected),
            region(31, 37, 41, 50)
        );
        let outside = TransformationMatrix {
            translation: [120., 0.],
            ..turned
        };
        assert!(sprite_region(&bounds, &mask, &outside).is_empty());
    }

    #[test]
    fn changing_a_glyph_replaces_the_previous_region_even_at_the_same_index() {
        use crate::{AtlasTextureId, AtlasTextureKind, TileId, size};

        let glyph = |index, cell, x| {
            let bounds = quad(x, 10.).bounds;
            MonochromeSprite {
                order: 0,
                animation: Default::default(),
                tile: AtlasTile {
                    texture_id: AtlasTextureId {
                        index,
                        kind: AtlasTextureKind::Monochrome,
                    },
                    tile_id: TileId(cell),
                    bounds: Bounds::new(
                        point(DevicePixels(cell as i32 * 16), DevicePixels(0)),
                        size(DevicePixels(16), DevicePixels(16)),
                    ),
                    padding: 0,
                },
                bounds,
                content_mask: ContentMask { bounds },
                color: crate::black(),
                transformation: TransformationMatrix::unit(),
            }
        };
        let mut changed = glyph(1, 1, 40.);
        changed.content_mask.bounds = Bounds::new(
            point(ScaledPixels(36.), ScaledPixels(4.)),
            size(ScaledPixels(24.), ScaledPixels(32.)),
        );
        changed.transformation =
            TransformationMatrix::unit().translate(point(ScaledPixels(2.), ScaledPixels(0.)));
        let frame = |sprite: MonochromeSprite| {
            let mut scene = Scene::default();
            for entry in [glyph(0, 0, 2.), sprite, glyph(1, 2, 70.)] {
                scene.insert_primitive(entry);
            }
            scene.finish();
            scene
        };
        let original = frame(glyph(1, 1, 20.));
        let shifted = frame(changed);
        let mut history = FrameDamage::default();
        let mut writes = AtlasChanges::default();
        history.advance(&original, &writes, TARGET, 1);
        assert!(
            history
                .advance(&original, &writes, TARGET, 1)
                .bounds
                .is_empty()
        );
        assert_eq!(
            history.advance(&shifted, &writes, TARGET, 1).bounds,
            region(19, 9, 53, 21)
        );
        assert!(
            history
                .advance(&shifted, &writes, TARGET, 1)
                .bounds
                .is_empty()
        );
        writes.add(changed.tile.texture_id, changed.tile.bounds);
        assert_eq!(
            history.advance(&shifted, &writes, TARGET, 1).bounds,
            region(41, 9, 53, 21)
        );
        assert_eq!(
            history
                .advance(&original, &AtlasChanges::default(), TARGET, 1)
                .bounds,
            region(19, 9, 53, 21)
        );
    }

    #[test]
    fn regions_round_like_the_math_library() {
        let edges = [
            0.,
            0.4,
            0.5,
            1.,
            7.999_999_5,
            8_388_607.5,
            16_777_216.,
            2e9,
            2147483648.,
            3e9,
            f32::INFINITY,
        ];
        for value in edges
            .into_iter()
            .flat_map(|edge| [edge, -edge])
            .chain([f32::NAN])
        {
            assert_eq!(floor(value), value.floor() as i32, "{value}");
            assert_eq!(ceil(value), value.ceil() as i32, "{value}");
        }
    }

    #[test]
    fn regions_of_clipped_and_whole_primitives_are_measured_alike() {
        let spans = [
            (0., 10.),
            (2.25, 5.5),
            (-3.5, 40.),
            (9.75, 0.),
            (4., -1.),
            (10., 0.1),
            (0.1, 9.9),
            (f32::NAN, 3.),
            (1e9, 1e9),
        ];
        let bounds = |(x, width): (f32, f32), (y, height): (f32, f32)| {
            Bounds::new(
                point(ScaledPixels(x), ScaledPixels(y)),
                crate::size(ScaledPixels(width), ScaledPixels(height)),
            )
        };
        for (x, y, mask_x, mask_y) in itertools::iproduct!(spans, spans, spans, spans) {
            let (bounds, mask) = (bounds(x, y), bounds(mask_x, mask_y));
            let clipped = bounds.intersect(&mask);
            let expected = if clipped.is_empty() {
                DamageRegion::default()
            } else {
                region(
                    (clipped.left().0.floor() as i32).saturating_sub(1),
                    (clipped.top().0.floor() as i32).saturating_sub(1),
                    (clipped.right().0.ceil() as i32).saturating_add(1),
                    (clipped.bottom().0.ceil() as i32).saturating_add(1),
                )
            };
            assert_eq!(
                DamageRegion::painted(&bounds, &ContentMask { bounds: mask }),
                expected,
                "{bounds:?} in {mask:?}"
            );
        }
    }

    fn sprite_tile(kind: crate::AtlasTextureKind) -> AtlasTile {
        AtlasTile {
            texture_id: crate::AtlasTextureId { index: 0, kind },
            tile_id: crate::TileId(0),
            padding: 0,
            bounds: Bounds::default(),
        }
    }

    fn monochrome_sprite(x: f32, y: f32) -> MonochromeSprite {
        MonochromeSprite {
            order: 0,
            animation: Default::default(),
            tile: sprite_tile(crate::AtlasTextureKind::Monochrome),
            bounds: quad(x, y).bounds,
            content_mask: quad(x, y).content_mask,
            color: crate::black(),
            transformation: TransformationMatrix::unit(),
        }
    }

    fn subpixel_sprite(x: f32, y: f32) -> SubpixelSprite {
        SubpixelSprite {
            order: 0,
            pad: 0,
            tile: sprite_tile(crate::AtlasTextureKind::Subpixel),
            bounds: quad(x, y).bounds,
            content_mask: quad(x, y).content_mask,
            color: crate::black(),
            transformation: TransformationMatrix::unit(),
        }
    }

    /// Checks that the keys of a primitive and of all its variants differ.
    fn assert_distinct<T: Copy + std::fmt::Debug>(
        base: T,
        key: impl Fn(&T) -> u64,
        changes: &[fn(&mut T)],
    ) {
        let mut keys = FxHashMap::default();
        keys.insert(key(&base), base);
        for change in changes {
            let mut variant = base;
            change(&mut variant);
            let same = keys.insert(key(&variant), variant);
            assert!(same.is_none(), "{variant:?} has the key of {same:?}");
        }
    }

    #[test]
    fn quad_keys_depend_on_all_that_is_drawn() {
        use crate::{
            BorderStyle, CornerCurve, checkerboard, linear_color_stop, linear_gradient, red, white,
        };

        let gradient = |angle, end| {
            linear_gradient(
                angle,
                linear_color_stop(red(), 0.),
                linear_color_stop(end, 1.),
            )
        };
        let plain = quad(3., 5.);
        let moved = Quad { order: 7, ..plain };
        assert_eq!(quad_key(&plain), quad_key(&moved));
        for background in [red().into(), gradient(0., white()), checkerboard(red(), 4.)] {
            for border_style in [BorderStyle::Solid, BorderStyle::Dashed] {
                for corner_curve in [CornerCurve::Circular, CornerCurve::Continuous] {
                    assert_distinct(
                        Quad {
                            background,
                            border_style,
                            corner_curve,
                            ..plain
                        },
                        quad_key,
                        &[
                            |quad| {
                                quad.border_style = match quad.border_style {
                                    BorderStyle::Solid => BorderStyle::Dashed,
                                    BorderStyle::Dashed => BorderStyle::Solid,
                                }
                            },
                            |quad| {
                                quad.corner_curve = match quad.corner_curve {
                                    CornerCurve::Circular => CornerCurve::Continuous,
                                    CornerCurve::Continuous => CornerCurve::Circular,
                                }
                            },
                            |quad| quad.bounds.origin.x.0 += 1.,
                            |quad| quad.bounds.origin.y.0 += 1.,
                            |quad| quad.bounds.size.width.0 += 1.,
                            |quad| quad.bounds.size.height.0 += 1.,
                            |quad| quad.content_mask.bounds.origin.x.0 += 1.,
                            |quad| quad.content_mask.bounds.origin.y.0 += 1.,
                            |quad| quad.content_mask.bounds.size.width.0 += 1.,
                            |quad| quad.content_mask.bounds.size.height.0 += 1.,
                            |quad| quad.background = white().into(),
                            |quad| quad.background = checkerboard(white(), 4.),
                            |quad| quad.background = checkerboard(white(), 5.),
                            |quad| {
                                quad.background = linear_gradient(
                                    1.,
                                    linear_color_stop(red(), 0.),
                                    linear_color_stop(red(), 1.),
                                )
                            },
                            |quad| {
                                quad.background = linear_gradient(
                                    1.,
                                    linear_color_stop(red(), 0.),
                                    linear_color_stop(red(), 0.5),
                                )
                            },
                            |quad| quad.border_color = red(),
                            |quad| quad.corner_radii.top_left.0 = 1.,
                            |quad| quad.corner_radii.top_right.0 = 1.,
                            |quad| quad.corner_radii.bottom_right.0 = 1.,
                            |quad| quad.corner_radii.bottom_left.0 = 1.,
                            |quad| quad.border_widths.top.0 = 1.,
                            |quad| quad.border_widths.right.0 = 1.,
                            |quad| quad.border_widths.bottom.0 = 1.,
                            |quad| quad.border_widths.left.0 = 1.,
                        ],
                    );
                }
            }
        }
    }

    macro_rules! sprite_changes {
        ($sprite:ty, $extra:expr) => {
            &[
                $extra,
                |sprite: &mut $sprite| sprite.tile.texture_id.index += 1,
                |sprite| sprite.tile.texture_id.kind = crate::AtlasTextureKind::Polychrome,
                |sprite| sprite.tile.tile_id.0 += 1,
                |sprite| sprite.tile.padding += 1,
                |sprite| sprite.tile.bounds.origin.x.0 += 1,
                |sprite| sprite.tile.bounds.origin.y.0 += 1,
                |sprite| sprite.tile.bounds.size.width.0 += 1,
                |sprite| sprite.tile.bounds.size.height.0 += 1,
                |sprite| sprite.bounds.origin.x.0 += 1.,
                |sprite| sprite.bounds.origin.y.0 += 1.,
                |sprite| sprite.bounds.size.width.0 += 1.,
                |sprite| sprite.bounds.size.height.0 += 1.,
                |sprite| sprite.content_mask.bounds.origin.x.0 += 1.,
                |sprite| sprite.content_mask.bounds.origin.y.0 += 1.,
                |sprite| sprite.content_mask.bounds.size.width.0 += 1.,
                |sprite| sprite.content_mask.bounds.size.height.0 += 1.,
                |sprite| sprite.color.h += 0.5,
                |sprite| sprite.color.s += 0.5,
                |sprite| sprite.color.l += 0.5,
                |sprite| sprite.color.a -= 0.5,
                |sprite| sprite.transformation.rotation_scale[0][0] += 0.5,
                |sprite| sprite.transformation.rotation_scale[0][1] += 0.5,
                |sprite| sprite.transformation.rotation_scale[1][0] += 0.5,
                |sprite| sprite.transformation.rotation_scale[1][1] += 0.5,
                |sprite| sprite.transformation.translation[0] += 0.5,
                |sprite| sprite.transformation.translation[1] += 0.5,
            ]
        };
    }

    #[test]
    fn sprite_keys_depend_on_all_that_is_drawn() {
        let monochrome = monochrome_sprite(3., 5.);
        let subpixel = subpixel_sprite(3., 5.);
        assert_eq!(
            monochrome_sprite_key(&monochrome),
            monochrome_sprite_key(&MonochromeSprite {
                order: 7,
                ..monochrome
            })
        );
        assert_eq!(
            subpixel_sprite_key(&subpixel),
            subpixel_sprite_key(&SubpixelSprite {
                order: 7,
                ..subpixel
            })
        );
        // The kinds of primitives are small numbers as well, and must not cancel an index out.
        for index in 0..9 {
            let mut monochrome = monochrome;
            monochrome.tile.texture_id.index = index;
            assert_distinct(
                monochrome,
                monochrome_sprite_key,
                sprite_changes!(MonochromeSprite, |sprite| sprite.animation.0 = 0),
            );
            let mut subpixel = subpixel;
            subpixel.tile.texture_id.index = index;
            assert_distinct(
                subpixel,
                subpixel_sprite_key,
                sprite_changes!(SubpixelSprite, |sprite| sprite.pad += 1),
            );
        }
    }

    #[test]
    fn a_primitive_of_any_kind_is_damaged_where_it_is_after_others_come_before_it() {
        use crate::{PaintedPath, PathBuilder, Primitive, px, size};

        const CELL: f32 = 20.;
        let target = FrameTarget {
            width: 200,
            ..TARGET
        };
        let effect_image = test_effects::green_image();
        let primitive = |kind: usize, column: usize| -> Primitive {
            let x = column as f32 * CELL;
            let quad = quad(x, 10.);
            let Quad {
                bounds,
                content_mask,
                ..
            } = quad;
            match kind {
                0 => quad.into(),
                1 => Shadow {
                    order: 0,
                    blur_radius: ScaledPixels(0.),
                    bounds,
                    corner_radii: Default::default(),
                    content_mask,
                    color: crate::black(),
                    shape_bounds: bounds,
                    shape_corner_radii: Default::default(),
                    inset: false.into(),
                    corner_curve: Default::default(),
                    pad: 0,
                }
                .into(),
                2 => Underline {
                    order: 0,
                    wave_thickness: ScaledPixels(1.),
                    bounds,
                    content_mask,
                    color: crate::black(),
                    thickness: ScaledPixels(1.),
                    wavy: false.into(),
                }
                .into(),
                3 => monochrome_sprite(x, 10.).into(),
                4 => subpixel_sprite(x, 10.).into(),
                5 => PolychromeSprite {
                    order: 0,
                    corner_curve: Default::default(),
                    pad: 0,
                    tile: sprite_tile(crate::AtlasTextureKind::Polychrome),
                    grayscale: false.into(),
                    opacity: 1.,
                    bounds,
                    content_mask,
                    corner_radii: Default::default(),
                }
                .into(),
                6 => {
                    let mut builder = PathBuilder::fill();
                    builder.move_to(point(px(x), px(10.)));
                    builder.line_to(point(px(x + 10.), px(10.)));
                    builder.line_to(point(px(x), px(20.)));
                    builder.close();
                    let mask = ContentMask {
                        bounds: Bounds::new(point(px(x), px(10.)), size(px(10.), px(10.))),
                    };
                    let path = builder.build().expect("a closed triangle");
                    PaintedPath::new(path, 1., mask, crate::black().into()).into()
                }
                _ => {
                    let effect = test_effects::image_over(
                        effect_image.clone(),
                        [x, 10., 10., 10.],
                        [200, 100],
                    );
                    PaintCustom::backdrop_effect(Rc::new(effect), content_mask).into()
                }
            }
        };
        let region_of = |column: usize| {
            let left = (column as f32 * CELL) as i32;
            region((left - 1).max(0), 9, left + 11, 21)
        };
        let count = 8;
        let frame = |kinds: &[(usize, usize)]| {
            let mut scene = Scene::default();
            for &(kind, column) in kinds {
                scene.insert_primitive(primitive(kind, column));
            }
            scene.finish();
            scene
        };
        let atlas = AtlasChanges::default();
        let all = (0..count).map(|kind| (kind, kind)).collect::<Vec<_>>();
        for kind in 0..count {
            let mut damage = FrameDamage::default();
            damage.advance(&frame(&all), &atlas, target, 1);
            assert!(
                damage
                    .advance(&frame(&all), &atlas, target, 1)
                    .bounds
                    .is_empty()
            );

            // Another one of each kind moves all the others in the drawing order.
            let mut more = vec![(0, 9), (3, 9), (6, 9)];
            more.extend(&all);
            assert_eq!(
                damage.advance(&frame(&more), &atlas, target, 1).bounds,
                region_of(9)
            );

            let mut fewer = more.clone();
            fewer.retain(|&item| item != (kind, kind));
            assert_eq!(
                damage.advance(&frame(&fewer), &atlas, target, 1).bounds,
                region_of(kind),
                "kind {kind}"
            );
            assert_eq!(
                damage.advance(&frame(&more), &atlas, target, 1).bounds,
                region_of(kind),
                "kind {kind}"
            );

            // A frame that is drawn in full knows its regions as well.
            damage.advance(&frame(&more), &AtlasChanges::Everything, target, 1);
            damage.advance(&frame(&all), &AtlasChanges::Everything, target, 1);
            damage.advance(&frame(&more), &atlas, TARGET, 1);
            damage.advance(&frame(&all), &atlas, target, 1);
            fewer = all.clone();
            fewer.remove(kind);
            assert_eq!(
                damage.advance(&frame(&fewer), &atlas, target, 1).bounds,
                region_of(kind),
                "kind {kind}"
            );
        }
    }

    #[test]
    fn keys_that_want_the_same_slot_are_told_apart() {
        let mut scratch = MatchScratch::default();
        for shift in [0, 3, 32, 60] {
            let key = |k: u64| k << shift | k >> 60;
            let before = [5, 1, 9, 13, 5, 2, 1, 5, 7, 3].map(key);
            let after = [1, 6, 5, 5, 13, 9, 5, 5, 1, 1, 8, 3, 7].map(key);
            let mut free = before.iter().copied().map(Some).collect::<Vec<_>>();
            let expected = after.iter().enumerate().filter_map(|(new, &item)| {
                let old = free.iter().position(|k| *k == Some(item))?;
                free[old] = None;
                Some((old, new))
            });
            matches(&before, &after, &mut scratch);
            assert_eq!(scratch.pairs, expected.collect::<Vec<_>>());
        }
    }

    #[test]
    fn reordered_duplicates_emit_old_gaps_before_new_gaps() {
        let reg = |key: u64| region(key as i32, 0, key as i32 + 1, 1);
        let before = [0, 1, 2, 1, 3, 4, 5, 6, 9];
        let before_regions = before.map(reg);
        let after = [0, 7, 2, 1, 1, 4, 8, 6, 9];
        let expected_regions = after.map(reg);
        let mut changed = Vec::new();
        let mut measured = Vec::new();
        let mut scratch = MatchScratch::default();
        changed_primitives(
            &before,
            &before_regions,
            &after,
            &mut measured,
            &mut scratch,
            |index| expected_regions[index],
            |area| changed.push(area.left),
        );
        assert_eq!(changed, [2, 3, 5, 7, 2, 8]);
        assert_eq!(measured, expected_regions);
    }

    #[test]
    fn equal_primitives_are_paired_in_paint_order() {
        let before = [7, 9, 7, 7, 4, 9, 1];
        let after = [9, 7, 9, 9, 1, 7, 1, 4];
        let mut scratch = MatchScratch::default();
        matches(&before, &after, &mut scratch);
        assert_eq!(
            scratch.pairs,
            [(1, 0), (0, 1), (5, 2), (6, 4), (2, 5), (4, 7)]
        );
    }

    #[test]
    fn changing_a_clip_replaces_the_cached_region_between_unchanged_neighbors() {
        let mut damage = FrameDamage::default();
        let mut items = [quad(1., 1.), quad(30., 10.), quad(80., 1.)];
        items[1].content_mask.bounds.size.width = ScaledPixels(2.);
        advance(&mut damage, &items, TARGET, 2);
        advance(&mut damage, &items, TARGET, 2);
        assert!(advance(&mut damage, &items, TARGET, 2).is_empty());
        items[1].content_mask.bounds.origin.x = ScaledPixels(38.);
        let changed = region(29, 9, 41, 21);
        assert_eq!(advance(&mut damage, &items, TARGET, 2), changed);
        assert_eq!(advance(&mut damage, &items, TARGET, 2), changed);
        assert!(advance(&mut damage, &items, TARGET, 2).is_empty());
        assert_eq!(
            advance(&mut damage, &[items[0], items[2]], TARGET, 1),
            region(37, 9, 41, 21)
        );
    }

    #[test]
    fn damage_covers_where_a_primitive_was_and_is() {
        let mut damage = FrameDamage::default();
        let still = quad(80.0, 80.0);
        advance(&mut damage, &[quad(10.0, 10.0), still], TARGET, 1);
        assert_eq!(
            advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1),
            region(9, 9, 41, 21)
        );
        assert!(advance(&mut damage, &[quad(30.0, 10.0), still], TARGET, 1).is_empty());
    }

    #[test]
    fn distant_changes_expire_separately_for_each_buffer() {
        let mut damage = FrameDamage::default();
        let first = quad(-4.5, 0.0);
        let second = quad(95.0, 90.0);
        for _ in 0..3 {
            advance(&mut damage, &[], TARGET, 3);
        }
        advance(&mut damage, &[first], TARGET, 3);
        for _ in 0..2 {
            let changes = redraw(&mut damage, &[first, second], TARGET, 3);
            assert_eq!(
                changes.sparse_regions().unwrap(),
                &[region(0, 0, 7, 11), region(94, 89, 100, 100)]
            );
        }
        assert_eq!(
            advance(&mut damage, &[first, second], TARGET, 3),
            region(94, 89, 100, 100)
        );
        assert!(advance(&mut damage, &[first, second], TARGET, 3).is_empty());
    }

    #[test]
    fn dense_and_scattered_changes_use_few_rectangles() {
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], TARGET, 1);
        let dense = redraw(&mut damage, &[quad(1.0, 0.0), quad(15.0, 0.0)], TARGET, 1);
        assert_eq!(dense.bounds, region(0, 0, 26, 11));
        assert!(dense.sparse_regions().is_none());

        let scattered = (0..16)
            .map(|i| quad((i % 4) as f32 * 30.0, (i / 4) as f32 * 30.0))
            .collect::<Vec<_>>();
        let scattered = redraw(&mut damage, &scattered, TARGET, 1);
        assert_eq!(scattered.bounds, region(0, 0, 100, 100));
        assert_eq!(
            scattered.sparse_regions().map(<[_]>::len),
            Some(MAX_DAMAGE_REGIONS)
        );
    }

    #[test]
    fn many_changes_in_one_place_leave_the_rest_of_the_frame() {
        let target = FrameTarget {
            width: 1000,
            height: 1000,
            ..TARGET
        };
        let status = quad(980.0, 980.0);
        // The words of a menu, then a label in the opposite corner.
        let words = |shift: f32| {
            (0..40)
                .map(|i| quad((i % 5) as f32 * 30.0 + shift, (i / 5) as f32 * 20.0))
                .chain([status])
                .collect::<Vec<_>>()
        };
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], target, 1);
        advance(&mut damage, &words(0.0)[..40], target, 1);
        let changes = redraw(&mut damage, &words(7.0), target, 1);

        assert_eq!(changes.bounds, region(0, 0, 991, 991));
        let regions = changes.separate_regions();
        for quad in words(0.0)[..40].iter().chain(&words(7.0)) {
            let painted = DamageRegion::painted(&quad.bounds, &quad.content_mask)
                .intersect(region(0, 0, 1000, 1000));
            assert!(
                regions
                    .iter()
                    .any(|region| region.intersect(painted) == painted),
                "{painted:?} is in none of {regions:?}"
            );
        }
        let area = regions.iter().map(|region| region.area()).sum::<i64>();
        assert!(area <= 160 * 160 + 12 * 12, "{regions:?}");
        assert!(changes.sparse_regions().is_some());
    }

    #[test]
    fn separate_regions_cover_every_region_without_overlaps() {
        let mut damage = Damage::default();
        assert!(damage.separate_regions().is_empty());
        for region in [
            region(0, 0, 30, 10),
            region(60, 60, 70, 70),
            region(20, 0, 30, 40),
            region(0, 35, 25, 45),
        ] {
            damage.add(region);
        }
        assert_eq!(
            damage.separate_regions().as_slice(),
            &[region(60, 60, 70, 70), region(0, 0, 30, 45)]
        );
    }

    #[test]
    fn each_buffer_gets_the_changes_of_the_frames_it_missed() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        for _ in 0..3 {
            assert_eq!(advance(&mut damage, &[], TARGET, 3), whole);
        }
        assert!(advance(&mut damage, &[], TARGET, 3).is_empty());
        for _ in 0..3 {
            assert_eq!(
                advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3),
                region(9, 9, 21, 21)
            );
        }
        assert!(advance(&mut damage, &[quad(10.0, 10.0)], TARGET, 3).is_empty());
    }

    #[test]
    fn growing_the_buffer_count_redraws_each_buffer_once() {
        let whole = region(0, 0, 100, 100);
        for (history, buffers) in [
            (&[2, 2, 2][..], 3),
            (&[0], 2),
            (&[1], 3),
            (&[3, 3, 3, 2], 3),
        ] {
            let mut damage = FrameDamage::default();
            for &count in history {
                advance(&mut damage, &[], TARGET, count);
            }
            for _ in 0..buffers {
                assert_eq!(advance(&mut damage, &[], TARGET, buffers), whole);
            }
            assert_eq!(
                advance(&mut damage, &[quad(10.0, 10.0)], TARGET, buffers),
                region(9, 9, 21, 21)
            );
        }
    }

    #[test]
    fn another_target_or_a_reset_redraws_everything() {
        let mut damage = FrameDamage::default();
        let whole = region(0, 0, 100, 100);
        advance(&mut damage, &[], TARGET, 1);
        let clear_color = [1.0; 4];
        let target = FrameTarget {
            clear_color,
            ..TARGET
        };
        let quads = [quad(5.0, 10.0)];
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
        assert!(advance(&mut damage, &quads, target, 1).is_empty());
        assert_eq!(damage.keys.len(), 1);
        damage.reset();
        assert_eq!(damage.keys.capacity(), 0);
        assert_eq!(damage.regions.capacity(), 0);
        assert_eq!(damage.next_keys.capacity(), 0);
        assert_eq!(damage.next_regions.capacity(), 0);
        assert_eq!(damage.scratch.slots.capacity(), 0);
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
    }

    #[test]
    fn outside_content_redraws_its_frame_and_the_next_one() {
        let whole = region(0, 0, 100, 100);
        let mut with_custom = Scene::default();
        with_custom.insert_primitive(PaintCustom {
            order: 0,
            bounds: quad(10.0, 10.0).bounds,
            content_mask: quad(10.0, 10.0).content_mask,
            reads_target: false,
            data: Rc::new(()),
        });
        with_custom.finish();
        let mut damage = FrameDamage::default();
        advance(&mut damage, &[], TARGET, 1);
        assert!(advance(&mut damage, &[], TARGET, 1).is_empty());
        for _ in 0..2 {
            let changes = damage.advance(&with_custom, &AtlasChanges::default(), TARGET, 1);
            assert_eq!(changes.bounds, whole);
        }
        assert_eq!(advance(&mut damage, &[], TARGET, 1), whole);
        assert!(advance(&mut damage, &[], TARGET, 1).is_empty());
    }

    #[test]
    fn a_backdrop_effect_is_damaged_where_it_draws_when_it_changes() {
        let image = test_effects::green_image();
        let with_effect = |effect: Option<BackdropEffect>| {
            let mut scene = Scene::default();
            scene.insert_primitive(quad(0.0, 10.0));
            if let Some(effect) = effect {
                let mut clip = quad(0.0, 0.0).content_mask;
                clip.bounds.size = crate::size(50.0.into(), 50.0.into());
                scene.insert_primitive(PaintCustom::backdrop_effect(Rc::new(effect), clip));
            }
            scene.finish();
            scene
        };
        let over = |image: &Rc<EffectImage>, left| {
            let area = [left, 20.0, 40.0, 8.0];
            Some(test_effects::image_over(image.clone(), area, [100, 100]))
        };
        let mut damage = FrameDamage::default();
        let mut advance = |effect| {
            damage
                .advance(&with_effect(effect), &AtlasChanges::default(), TARGET, 1)
                .bounds
        };
        advance(None);
        assert_eq!(advance(over(&image, 30.0)), region(29, 19, 51, 29), "added");
        assert!(advance(over(&image, 30.0)).is_empty(), "painted again");
        assert_eq!(advance(over(&image, 32.0)), region(29, 19, 51, 29), "moved");
        let other_image = test_effects::green_image();
        assert_eq!(
            advance(over(&other_image, 32.0)),
            region(31, 19, 51, 29),
            "another image"
        );
        assert_eq!(advance(None), region(31, 19, 51, 29), "removed");

        // A dropped image must not lend its address to the next one.
        for _ in 0..8 {
            let image = test_effects::green_image();
            assert!(!advance(over(&image, 32.0)).is_empty(), "replaced");
        }
    }

    #[test]
    fn distant_replacements_keep_the_intervening_regions() {
        let reg = |key: u64| region(key as i32, 0, key as i32 + 1, 1);
        let before = (0..256u64).collect::<Vec<_>>();
        let before_regions = before.iter().copied().map(reg).collect::<Vec<_>>();
        let mut after = before.clone();
        after[6] = 300;
        after[81] = 300;
        after[221] = 301;
        let expected_regions = after.iter().copied().map(reg).collect::<Vec<_>>();
        let mut measured = Vec::new();
        let mut scratch = MatchScratch::default();
        let mut changed = Vec::new();
        let mut looked_up = Vec::new();
        changed_primitives(
            &before,
            &before_regions,
            &after,
            &mut measured,
            &mut scratch,
            |i| {
                looked_up.push(i);
                expected_regions[i]
            },
            |area| changed.push(area.left),
        );
        assert_eq!(changed, [6, 81, 221, 300, 300, 301]);
        assert_eq!(looked_up, [6, 81, 221]);
        assert_eq!(measured, expected_regions);
        assert_eq!(
            replacements(&before, &after).as_deref(),
            Some([6, 81, 221].as_slice())
        );
        assert!(replacements(&before[..255], &after).is_none());
        after[6] = before[221];
        assert!(replacements(&before, &after).is_none());
        assert!(replacements(&before, &after[1..]).is_none());
        after.reverse();
        assert!(replacements(&before, &after).is_none());
    }

    #[test]
    fn only_primitives_that_changed_places_are_damaged() {
        let reg = |key: u64| region(key as i32, 0, key as i32 + 1, 1);
        let changed = |before: &[u64], after: &[u64]| {
            let mut damage = Damage::default();
            let before_regions = before.iter().copied().map(reg).collect::<Vec<_>>();
            let expected_regions = after.iter().copied().map(reg).collect::<Vec<_>>();
            let mut measured = Vec::new();
            let mut scratch = MatchScratch::default();
            changed_primitives(
                before,
                &before_regions,
                after,
                &mut measured,
                &mut scratch,
                |index| expected_regions[index],
                |rect| damage.add(rect),
            );
            assert_eq!(measured, expected_regions);
            damage.bounds
        };
        assert_eq!(
            changed(&[1, 2, 3, 4, 5], &[1, 5, 2, 3, 4]),
            region(5, 0, 6, 1)
        );
        assert_eq!(changed(&[1, 2, 3, 4], &[1, 3, 4]), region(2, 0, 3, 1));
        assert_eq!(changed(&[7, 7, 1], &[7, 1]), region(7, 0, 8, 1));
        assert!(changed(&[1, 2, 2, 3], &[1, 2, 2, 3]).is_empty());
    }

    #[test]
    fn match_scratch_reuses_slots_across_shrinking_and_epoch_wrap() {
        let mut scratch = MatchScratch::default();
        let before_large: Vec<u64> = (0..128).map(|i| i % 17).collect();
        let after_large: Vec<u64> = (0..96).rev().map(|i| i % 17).collect();
        let check = |scratch: &mut MatchScratch, before: &[u64], after: &[u64]| {
            let mut free = before.iter().copied().map(Some).collect::<Vec<_>>();
            let expected: Vec<_> = after
                .iter()
                .enumerate()
                .filter_map(|(new, &item)| {
                    let old = free.iter().position(|k| *k == Some(item))?;
                    free[old] = None;
                    Some((old, new))
                })
                .collect();
            matches(before, after, scratch);
            assert_eq!(scratch.pairs, expected);
        };
        check(&mut scratch, &before_large, &after_large);
        let cap = scratch.slots.len();
        check(&mut scratch, &[3, 3, 3, 9, 3], &[9, 3, 3, 1, 3, 3]);
        assert_eq!(scratch.slots.len(), cap);
        scratch.epoch = u32::MAX;
        check(&mut scratch, &[1, 2, 1, 3, 1], &[3, 1, 1, 1, 2, 1]);
        assert_eq!(scratch.epoch, 1);
    }

    #[test]
    fn direct_keys_for_shadows_underlines_and_polychrome_sprites_track_fields() {
        use crate::{
            AtlasTextureId, AtlasTextureKind, CornerCurve, Corners, PaddedBool32, TileId, black,
            size, white,
        };

        let bounds = Bounds::new(
            point(1.0.into(), 2.0.into()),
            size(10.0.into(), 12.0.into()),
        );
        let mask = ContentMask { bounds };
        let base_shadow = Shadow {
            order: 0,
            blur_radius: 4.0.into(),
            bounds,
            corner_radii: Corners::all(2.0.into()),
            content_mask: mask,
            color: black(),
            shape_bounds: bounds,
            shape_corner_radii: Corners::all(1.0.into()),
            inset: PaddedBool32::from(false),
            corner_curve: CornerCurve::Circular,
            pad: 0,
        };
        let sk = shadow_key(&base_shadow);
        assert_eq!(
            sk,
            shadow_key(&Shadow {
                order: 99,
                ..base_shadow
            })
        );
        assert_ne!(
            sk,
            shadow_key(&Shadow {
                blur_radius: 5.0.into(),
                ..base_shadow
            })
        );
        assert_ne!(
            sk,
            shadow_key(&Shadow {
                inset: PaddedBool32::from(true),
                ..base_shadow
            })
        );
        assert_ne!(
            sk,
            shadow_key(&Shadow {
                corner_curve: CornerCurve::Continuous,
                ..base_shadow
            })
        );
        assert_ne!(
            sk,
            shadow_key(&Shadow {
                color: white(),
                ..base_shadow
            })
        );
        assert_ne!(
            sk,
            shadow_key(&Shadow {
                pad: 1,
                ..base_shadow
            })
        );

        let base_underline = Underline {
            order: 0,
            wave_thickness: 1.5.into(),
            bounds,
            content_mask: mask,
            color: black(),
            thickness: 2.0.into(),
            wavy: PaddedBool32::from(false),
        };
        let uk = underline_key(&base_underline);
        assert_eq!(
            uk,
            underline_key(&Underline {
                order: 7,
                ..base_underline
            })
        );
        assert_ne!(
            uk,
            underline_key(&Underline {
                wave_thickness: 2.5.into(),
                ..base_underline
            })
        );
        assert_ne!(
            uk,
            underline_key(&Underline {
                thickness: 3.0.into(),
                ..base_underline
            })
        );
        assert_ne!(
            uk,
            underline_key(&Underline {
                wavy: PaddedBool32::from(true),
                ..base_underline
            })
        );
        assert_ne!(
            uk,
            underline_key(&Underline {
                color: white(),
                ..base_underline
            })
        );

        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(1),
            padding: 0,
            bounds: Bounds::new(
                point(DevicePixels(0), DevicePixels(0)),
                size(DevicePixels(8), DevicePixels(8)),
            ),
        };
        let base_sprite = PolychromeSprite {
            order: 0,
            corner_curve: CornerCurve::Circular,
            pad: 0,
            tile,
            grayscale: PaddedBool32::from(false),
            opacity: 1.0,
            bounds,
            content_mask: mask,
            corner_radii: Corners::all(0.0.into()),
        };
        let pk = polychrome_sprite_key(&base_sprite);
        assert_eq!(
            pk,
            polychrome_sprite_key(&PolychromeSprite {
                order: 42,
                ..base_sprite
            })
        );
        assert_ne!(
            pk,
            polychrome_sprite_key(&PolychromeSprite {
                pad: 1,
                ..base_sprite
            })
        );
        assert_ne!(
            pk,
            polychrome_sprite_key(&PolychromeSprite {
                grayscale: PaddedBool32::from(true),
                ..base_sprite
            })
        );
        assert_ne!(
            pk,
            polychrome_sprite_key(&PolychromeSprite {
                opacity: 0.5,
                ..base_sprite
            })
        );
        assert_ne!(
            pk,
            polychrome_sprite_key(&PolychromeSprite {
                corner_curve: CornerCurve::Continuous,
                ..base_sprite
            })
        );
    }

    #[test]
    fn unit_sprite_key_shortcuts_stay_distinct_from_non_unit_and_negative_zero() {
        use crate::{AtlasTextureId, AtlasTextureKind, TileId, black, size};

        let bounds = Bounds::new(
            point(1.0.into(), 2.0.into()),
            size(10.0.into(), 12.0.into()),
        );
        let mask = ContentMask { bounds };
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: AtlasTextureKind::Monochrome,
            },
            tile_id: TileId(1),
            padding: 0,
            bounds: Bounds::new(
                point(DevicePixels(0), DevicePixels(0)),
                size(DevicePixels(8), DevicePixels(8)),
            ),
        };
        let mut neg_zero = TransformationMatrix::unit();
        neg_zero.translation[0] = -0.0;
        let scaled = TransformationMatrix::unit().scale(size(2.0, 1.0));
        let mono = MonochromeSprite {
            order: 0,
            animation: SpriteAnimationId::NONE,
            tile,
            bounds,
            content_mask: mask,
            color: black(),
            transformation: TransformationMatrix::unit(),
        };
        assert_ne!(
            monochrome_sprite_key(&mono),
            monochrome_sprite_key(&MonochromeSprite {
                transformation: neg_zero,
                ..mono
            })
        );
        assert_ne!(
            monochrome_sprite_key(&mono),
            monochrome_sprite_key(&MonochromeSprite {
                transformation: scaled,
                ..mono
            })
        );

        let sub = SubpixelSprite {
            order: 0,
            pad: 0,
            tile,
            bounds,
            content_mask: mask,
            color: black(),
            transformation: TransformationMatrix::unit(),
        };
        assert_ne!(
            subpixel_sprite_key(&sub),
            subpixel_sprite_key(&SubpixelSprite {
                transformation: neg_zero,
                ..sub
            })
        );
        assert_ne!(
            subpixel_sprite_key(&sub),
            subpixel_sprite_key(&SubpixelSprite {
                transformation: scaled,
                ..sub
            })
        );
        assert_ne!(
            subpixel_sprite_key(&sub),
            subpixel_sprite_key(&SubpixelSprite { pad: 1, ..sub })
        );
    }

    #[test]
    fn damage_cached_areas_match_region_areas_after_merges_and_overflows() {
        let mut damage = Damage::default();
        for index in 0..40 {
            let x = (index % 8) * 30;
            let y = (index / 8) * 30;
            damage.add(region(x, y, x + 6, y + 6));
            for slot in 0..damage.count {
                assert_eq!(damage.areas[slot], damage.regions[slot].area());
            }
        }
        damage.join_dense();
        for slot in 0..damage.count {
            assert_eq!(damage.areas[slot], damage.regions[slot].area());
        }
    }
}
