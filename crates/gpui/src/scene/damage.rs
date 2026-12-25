use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
    ops::Range,
};

use gpui_util::collections::FxHasher;
use smallvec::SmallVec;

use super::painted_frame::has_outside_content;
use crate::{
    AtlasChanges, AtlasTile, Bounds, ContentMask, DevicePixels, Hsla, MonochromeSprite,
    PaintCustom, PolychromeSprite, PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow, Size,
    SubpixelSprite, TransformationMatrix, Underline, effect::EffectImages, point, size,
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
    fn painted(bounds: &Bounds<ScaledPixels>, mask: &ContentMask<ScaledPixels>) -> Self {
        let edges = |bounds: &Bounds<ScaledPixels>| {
            let Bounds { origin, size } = bounds;
            let [left, top] = [origin.x.0, origin.y.0];
            [left, top, left + size.width.0, top + size.height.0]
        };
        let [mut left, mut top, mut right, mut bottom] = edges(bounds);
        let clip = edges(&mask.bounds);
        // Most primitives aren't clipped.
        let is_whole = left >= clip[0]
            && top >= clip[1]
            && right <= clip[2]
            && bottom <= clip[3]
            && bounds.size.width.0 > 0.0
            && bounds.size.height.0 > 0.0;
        if !is_whole {
            let clipped = bounds.intersect(&mask.bounds);
            if clipped.is_empty() {
                return Self::default();
            }
            [left, top, right, bottom] = edges(&clipped);
        }
        Self {
            left: floor(left).saturating_sub(1),
            top: floor(top).saturating_sub(1),
            right: ceil(right).saturating_add(1),
            bottom: ceil(bottom).saturating_add(1),
        }
    }

    /// Whether the region covers no pixels.
    pub fn is_empty(&self) -> bool {
        self.left >= self.right || self.top >= self.bottom
    }

    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    /// The pixels in both regions, which is an empty region if there are none.
    pub fn intersect(self, other: Self) -> Self {
        Self {
            left: self.left.max(other.left),
            top: self.top.max(other.top),
            right: self.right.min(other.right),
            bottom: self.bottom.min(other.bottom),
        }
    }

    /// How many pixels a region covers that isn't empty and was clipped to the target.
    pub fn area(self) -> i64 {
        (i64::from(self.right) - i64::from(self.left))
            * (i64::from(self.bottom) - i64::from(self.top))
    }
}

/// Like `value.floor() as i32`, without a call into the math library.
fn floor(value: f32) -> i32 {
    let whole = value as i32;
    whole.saturating_sub(i32::from(whole as f32 > value))
}

/// Like `value.ceil() as i32`, without a call into the math library.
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
        // A shortcut for the first turn of the loop below.
        if self.count > 0 && self.regions[0].intersect(region) == region {
            return;
        }
        self.bounds = self.bounds.union(region);
        for index in 0..self.count {
            let prior = self.regions[index];
            let joined = prior.union(region);
            if joined.area() <= prior.area() + region.area() * (1 + self.overflows) {
                self.regions[index] = joined;
                // The next change is often next to this one.
                self.regions.swap(0, index);
                return;
            }
        }
        if let Some(next) = self.regions.get_mut(self.count) {
            *next = region;
            self.count += 1;
            return;
        }
        self.overflows += 1;
        self.join_closest(region);
        self.join_dense();
    }

    /// Joins the regions if there were too many of them and they fill at least half of `bounds`.
    /// Drawing it whole then costs less than drawing them one after another.
    fn join_dense(&mut self) {
        let area = self.regions().iter().map(|r| r.area()).sum::<i64>();
        if self.overflows > 0 && area >= self.bounds.area() / 2 {
            self.regions[0] = self.bounds;
            self.count = 1;
        }
    }

    /// Adds a region when every slot is taken, by joining the two regions, the new one
    /// included, whose joined rectangle covers the fewest pixels outside of them.
    fn join_closest(&mut self, region: DamageRegion) {
        let mut least = i64::MAX;
        let mut closest = (0, MAX_DAMAGE_REGIONS);
        for (index, first) in self.regions.iter().enumerate() {
            for other in index + 1..=MAX_DAMAGE_REGIONS {
                let second = *self.regions.get(other).unwrap_or(&region);
                let extra = first.union(second).area() - first.area() - second.area();
                if extra < least {
                    least = extra;
                    closest = (index, other);
                }
            }
        }
        let (index, other) = closest;
        let second = match self.regions.get_mut(other) {
            Some(slot) => std::mem::replace(slot, region),
            None => region,
        };
        self.regions[index] = self.regions[index].union(second);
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

/// A primitive as it was painted, identified by everything but its draw order.
#[derive(Clone, Copy, Debug)]
struct Painted {
    key: u64,
    region: DamageRegion,
}

/// Finds the part of the render target that differs from what it already holds.
///
/// Meant for renderers that draw on the processor. With a GPU, finding the changes takes more
/// processor time than it saves.
#[derive(Default)]
pub struct FrameDamage {
    target: Option<FrameTarget>,
    painted: Vec<Painted>,
    effect_images: EffectImages,
    /// What changed in each of the latest frames, one per buffer of the swap chain.
    /// The buffer about to be drawn into was last drawn that many frames ago.
    recent: VecDeque<Damage>,
}

impl FrameDamage {
    /// Makes the next frames redraw everything, because the buffers' contents are unknown.
    pub fn reset(&mut self) {
        self.target = None;
        self.painted = Vec::new();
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
        let (batches, mut painted) = if has_outside_content {
            (Vec::new(), Vec::new())
        } else {
            let batches = scene.batches().collect::<Vec<_>>();
            let painted = painted_in_order(scene, &batches);
            (batches, painted)
        };
        let measure = regions_in_order(scene, &batches);
        if has_outside_content || self.target != Some(target) || buffer_count > self.recent.len() {
            measure_primitives(&self.painted, &mut painted, measure);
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
                    changed_primitives(&self.painted, &mut painted, measure, &mut add);
                    repainted_tiles(scene, atlas, add);
                }
                AtlasChanges::Everything => {
                    measure_primitives(&self.painted, &mut painted, measure);
                    changed.add(whole);
                }
            }
            changed.join_dense();
            self.recent.push_back(changed);
            while self.recent.len() > buffer_count {
                self.recent.pop_front();
            }
        }
        self.painted = painted;
        // Until here the last ones were kept, so that a new image could not have the address of one of them.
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

/// Identifies the primitives of `batches`, whose regions are still empty.
fn painted_in_order(scene: &Scene, batches: &[PrimitiveBatch]) -> Vec<Painted> {
    let mut painted = Vec::with_capacity(scene.len());
    let unmeasured = |key| Painted {
        key,
        region: DamageRegion::default(),
    };
    for batch in batches {
        match batch {
            PrimitiveBatch::Shadows(range) => {
                let shadows = scene.shadows[range.clone()].iter();
                painted.extend(shadows.map(|shadow| {
                    unmeasured(key(
                        0,
                        &Shadow {
                            order: 0,
                            ..*shadow
                        },
                    ))
                }));
            }
            PrimitiveBatch::Quads(range) => {
                let quads = scene.quads[range.clone()].iter();
                painted.extend(quads.map(|quad| unmeasured(quad_key(quad))));
            }
            PrimitiveBatch::Paths(range) => {
                // При общей геометрии у каждой отрисовки свои цвет, маска и правило заливки.
                let paths = scene.paths[range.clone()].iter();
                painted.extend(
                    paths.map(|path| unmeasured(key(2, &(&path.paint, path.tiles.geometry_key())))),
                );
            }
            PrimitiveBatch::Underlines(range) => {
                let underlines = scene.underlines[range.clone()].iter();
                painted.extend(underlines.map(|underline| {
                    unmeasured(key(
                        3,
                        &Underline {
                            order: 0,
                            ..*underline
                        },
                    ))
                }));
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                let sprites = scene.monochrome_sprites[range.clone()].iter();
                painted.extend(sprites.map(|sprite| unmeasured(monochrome_sprite_key(sprite))));
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                let sprites = scene.subpixel_sprites[range.clone()].iter();
                painted.extend(sprites.map(|sprite| unmeasured(subpixel_sprite_key(sprite))));
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                let sprites = scene.polychrome_sprites[range.clone()].iter();
                painted.extend(sprites.map(|sprite| {
                    unmeasured(key(
                        6,
                        &PolychromeSprite {
                            order: 0,
                            ..*sprite
                        },
                    ))
                }));
            }
            PrimitiveBatch::Customs(range) => {
                let effects = scene.customs[range.clone()]
                    .iter()
                    .filter_map(PaintCustom::effect);
                painted.extend(effects.map(|placed| unmeasured(key(7, &placed.content_key()))));
            }
            // Their content can change while the scene stays the same.
            PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => {}
        }
    }
    painted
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

fn sprite_region(
    bounds: &Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
) -> DamageRegion {
    DamageRegion::painted(&transformation.transform_bounds(*bounds), mask)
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
    Key::new(4)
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
    Key::new(5)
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

/// Fills in the regions of `after` without comparing it with all of `before`.
fn measure_primitives(
    before: &[Painted],
    after: &mut [Painted],
    mut measure: impl FnMut(usize) -> DamageRegion,
) {
    for (index, item) in after.iter_mut().enumerate() {
        item.region = match before.get(index) {
            Some(last) if last.key == item.key => last.region,
            _ => measure(index),
        };
    }
}

/// Covers every primitive that was added, removed or moved in the drawing order, and fills in the
/// regions of `after`. Only what is new there gets measured.
///
/// Outside these regions, both frames paint the same primitives in the same order.
fn changed_primitives(
    before: &[Painted],
    after: &mut [Painted],
    mut measure: impl FnMut(usize) -> DamageRegion,
    mut add: impl FnMut(DamageRegion),
) {
    let mut prefix = 0;
    for (old, new) in before.iter().zip(after.iter_mut()) {
        if old.key != new.key {
            break;
        }
        new.region = old.region;
        prefix += 1;
    }
    let (before, after) = (&before[prefix..], &mut after[prefix..]);
    let mut suffix = 0;
    for (old, new) in before.iter().rev().zip(after.iter_mut().rev()) {
        if old.key != new.key {
            break;
        }
        new.region = old.region;
        suffix += 1;
    }
    let before = &before[..before.len() - suffix];
    let end = after.len() - suffix;
    let after = &mut after[..end];

    if let Some(changes) = replacements(before, after) {
        for &i in &changes {
            add(before[i].region);
        }
        for i in changes {
            let region = measure(prefix + i);
            after[i].region = region;
            add(region);
        }
        return;
    }

    if let Some((removed, inserted)) = few_edits(before, after) {
        for i in removed {
            add(before[i].region);
        }
        for i in inserted {
            let region = measure(prefix + i);
            after[i].region = region;
            add(region);
        }
        return;
    }

    // После отсечения одинаковых краёв два одиночных элемента заведомо различаются.
    let mut pairs =
        if before.is_empty() || after.is_empty() || (before.len() == 1 && after.len() == 1) {
            Vec::new()
        } else {
            matches(before, after)
        };
    let kept = if pairs.is_sorted_by_key(|&(old, _)| old) {
        pairs.as_slice()
    } else {
        longest_increasing(&mut pairs)
    };
    for &(old, new) in kept {
        after[new].region = before[old].region;
    }
    for index in gaps(before.len(), kept.iter().map(|pair| pair.0)) {
        add(before[index].region);
    }
    for index in gaps(after.len(), kept.iter().map(|pair| pair.1)) {
        let region = measure(prefix + index);
        after[index].region = region;
        add(region);
    }
}

fn replacements(before: &[Painted], after: &mut [Painted]) -> Option<SmallVec<[usize; 32]>> {
    if before.len() != after.len() || before.len() < 32 {
        return None;
    }
    let mut changes = SmallVec::<[usize; 32]>::new();
    let limit = changes.capacity().min(before.len() / 16);
    for (i, (old, new)) in before.iter().zip(after.iter_mut()).enumerate() {
        if old.key == new.key {
            new.region = old.region;
        } else if changes.len() == limit {
            return None;
        } else {
            changes.push(i);
        }
    }
    for &old in &changes {
        if changes.iter().any(|&new| before[old].key == after[new].key) {
            return None;
        }
    }
    Some(changes)
}

type Edits = SmallVec<[usize; 32]>;

/// Finds which primitives of `before` are gone and which of `after` are new, if they are few. After
/// each difference, it looks for the nearest place where both go on with the same primitive.
fn few_edits(before: &[Painted], after: &mut [Painted]) -> Option<(Edits, Edits)> {
    let mut removed = Edits::new();
    let mut inserted = Edits::new();
    let mut budget = removed
        .inline_size()
        .min(before.len().min(after.len()) / 16);
    let (mut old, mut new) = (0, 0);
    while old < before.len() || new < after.len() {
        if let (Some(last), Some(item)) = (before.get(old), after.get_mut(new))
            && last.key == item.key
        {
            item.region = last.region;
            old += 1;
            new += 1;
            continue;
        }
        let meet = |&(gone, added): &(usize, usize)| {
            let last = before.get(old + gone).map(|last| last.key);
            let item = after.get(new + added).map(|item| item.key);
            // Both can only be over if everything in between belongs to this difference.
            let is_over = old + gone == before.len() && new + added == after.len();
            is_over || last.is_some() && last == item
        };
        let (gone, added) = (1..=budget).find_map(|edits| {
            let replaced = (0..=edits).rev().map(|added| (edits, added));
            let longer = (0..edits).rev().map(|gone| (gone, edits));
            replaced.chain(longer).find(meet)
        })?;
        removed.extend(old..old + gone);
        inserted.extend(new..new + added);
        old += gone;
        new += added;
        budget -= gone.max(added);
    }
    // Moved primitives are left to the table, which finds more of them.
    for &i in &removed {
        if inserted.iter().any(|&j| before[i].key == after[j].key) {
            return None;
        }
    }
    Some((removed, inserted))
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

/// Pairs equal primitives by their indices, ordered by the index in `after`.
fn matches(before: &[Painted], after: &[Painted]) -> Vec<(usize, usize)> {
    // Одинаковые ключи сопоставляем в порядке рисования. Обход с конца
    // оставляет в таблице первое вхождение, остальные образуют цепочку.
    let mut first = KeyTable::new(before);
    let mut next = Vec::new();
    for (index, item) in before.iter().enumerate().rev() {
        let slot = first.slot(item.key);
        let later = std::mem::replace(&mut first.slots[slot], index as u32);
        if later != KeyTable::FREE {
            // Ссылки нужны только для повторов. Все следующие индексы меньше.
            if next.is_empty() {
                next.resize(index + 1, KeyTable::FREE);
            }
            next[index] = later;
        }
    }

    let mut pairs = Vec::with_capacity(before.len().min(after.len()));
    for (new_index, item) in after.iter().enumerate() {
        let slot = first.slot(item.key);
        let old_index = first.slots[slot];
        if old_index & KeyTable::PAIRED == 0 {
            pairs.push((old_index as usize, new_index));
            first.slots[slot] = match next.get(old_index as usize) {
                Some(&later) if later != KeyTable::FREE => later,
                _ => old_index | KeyTable::PAIRED,
            };
        }
    }
    pairs
}

/// Finds the first of the equal primitives that has no pair yet.
///
/// Keys are hashes already, so their lowest bits choose a slot. If another key has it, the next
/// slot is tried. At least half of the slots stay free.
struct KeyTable<'a> {
    items: &'a [Painted],
    /// Indices of `items`.
    slots: Vec<u32>,
}

impl<'a> KeyTable<'a> {
    /// Set in the slot of a key whose primitives all have a pair.
    const PAIRED: u32 = 1 << 31;
    const FREE: u32 = u32::MAX;

    fn new(items: &'a [Painted]) -> Self {
        Self {
            items,
            slots: vec![Self::FREE; (items.len() * 2).next_power_of_two()],
        }
    }

    /// The slot with `key`, or the free one where it belongs.
    fn slot(&self, key: u64) -> usize {
        let mask = self.slots.len() - 1;
        let mut slot = key as usize & mask;
        while let Some(item) = self.items.get((self.slots[slot] & !Self::PAIRED) as usize)
            && item.key != key
        {
            slot = (slot + 1) & mask;
        }
        slot
    }
}

/// The longest subsequence of `pairs` whose first indices increase.
fn longest_increasing(pairs: &mut [(usize, usize)]) -> &[(usize, usize)] {
    // `tails[n]` is the pair that ends the best subsequence of `n + 1` pairs so far.
    let mut tails: Vec<usize> = Vec::with_capacity(pairs.len());
    let mut previous = Vec::with_capacity(pairs.len());
    for (index, pair) in pairs.iter().enumerate() {
        // Most pairs come after all the ones before them.
        let length = match tails.last() {
            Some(&tail) if pairs[tail].0 < pair.0 => tails.len(),
            _ => tails.partition_point(|&tail| pairs[tail].0 < pair.0),
        };
        previous.push(if length == 0 {
            usize::MAX
        } else {
            tails[length - 1]
        });
        if length == tails.len() {
            tails.push(index);
        } else {
            tails[length] = index;
        }
    }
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

/// A damage rectangle inflated by one pixel on every side for antialiased primitive culling.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct DamageRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl DamageRect {
    /// Builds a damage rectangle from device-pixel bounds, expanded by one pixel on every edge.
    pub fn from_device_bounds(bounds: Bounds<DevicePixels>) -> Self {
        Self {
            left: bounds.origin.x.0 as f32 - 1.0,
            top: bounds.origin.y.0 as f32 - 1.0,
            right: bounds.origin.x.0.saturating_add(bounds.size.width.0) as f32 + 1.0,
            bottom: bounds.origin.y.0.saturating_add(bounds.size.height.0) as f32 + 1.0,
        }
    }

    /// Builds a damage rectangle from a `(x, y, width, height)` scissor tuple, expanded by one
    /// pixel on every edge.
    pub fn from_scissor((x, y, w, h): (u32, u32, u32, u32)) -> Self {
        Self {
            left: x as f32 - 1.0,
            top: y as f32 - 1.0,
            right: x.saturating_add(w) as f32 + 1.0,
            bottom: y.saturating_add(h) as f32 + 1.0,
        }
    }

    /// Returns whether `bounds`, clipped to `content_mask`, overlaps this damage rectangle.
    #[inline]
    pub fn intersects_clipped(
        self,
        bounds: Bounds<ScaledPixels>,
        content_mask: &ContentMask<ScaledPixels>,
    ) -> bool {
        if bounds.origin.y.0 >= self.bottom
            || bounds.origin.y.0 + bounds.size.height.0 <= self.top
            || bounds.origin.x.0 >= self.right
            || bounds.origin.x.0 + bounds.size.width.0 <= self.left
        {
            return false;
        }
        let left = bounds.origin.x.0.max(content_mask.bounds.origin.x.0);
        let top = bounds.origin.y.0.max(content_mask.bounds.origin.y.0);
        let right = (bounds.origin.x.0 + bounds.size.width.0)
            .min(content_mask.bounds.origin.x.0 + content_mask.bounds.size.width.0);
        let bottom = (bounds.origin.y.0 + bounds.size.height.0)
            .min(content_mask.bounds.origin.y.0 + content_mask.bounds.size.height.0);
        right > left
            && bottom > top
            && right > self.left
            && left < self.right
            && bottom > self.top
            && top < self.bottom
    }
}

/// Returns whether `bounds`, clipped to `content_mask`, overlaps `damage` (always `true` when
/// `damage` is `None`).
#[inline]
pub fn damage_intersects_clipped(
    damage: Option<DamageRect>,
    bounds: Bounds<ScaledPixels>,
    content_mask: &ContentMask<ScaledPixels>,
) -> bool {
    match damage {
        Some(rect) => rect.intersects_clipped(bounds, content_mask),
        None => true,
    }
}

/// Splits `range` of `items` into contiguous visible runs under `damage` and invokes `draw` on
/// each non-empty run. When `damage` is `None`, invokes `draw(range)` without calling `is_visible`.
pub fn for_each_visible_run<T>(
    items: &[T],
    range: Range<usize>,
    damage: Option<DamageRect>,
    mut is_visible: impl FnMut(&T) -> bool,
    mut draw: impl FnMut(Range<usize>),
) {
    if range.is_empty() {
        return;
    }
    if damage.is_none() {
        draw(range);
        return;
    }
    let mut run_start: Option<usize> = None;
    for index in range.clone() {
        if is_visible(&items[index]) {
            run_start.get_or_insert(index);
        } else if let Some(start) = run_start.take() {
            draw(start..index);
        }
    }
    if let Some(start) = run_start {
        draw(start..range.end);
    }
}

/// Clamps device-pixel `bounds` to `[0, viewport_size]`, returning `None` if the clamped region
/// is empty.
pub fn clamp_scissor_bounds(
    bounds: Bounds<DevicePixels>,
    viewport_size: Size<DevicePixels>,
) -> Option<Bounds<DevicePixels>> {
    let left = bounds.origin.x.0.max(0).min(viewport_size.width.0);
    let top = bounds.origin.y.0.max(0).min(viewport_size.height.0);
    let right = bounds
        .origin
        .x
        .0
        .saturating_add(bounds.size.width.0)
        .max(0)
        .min(viewport_size.width.0);
    let bottom = bounds
        .origin
        .y
        .0
        .saturating_add(bounds.size.height.0)
        .max(0)
        .min(viewport_size.height.0);
    let width = right - left;
    let height = bottom - top;
    if width <= 0 || height <= 0 {
        return None;
    }
    Some(Bounds {
        origin: point(DevicePixels(left), DevicePixels(top)),
        size: size(DevicePixels(width), DevicePixels(height)),
    })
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
        for shift in [0, 3, 32, 60] {
            let painted = |key: u64| Painted {
                key: key << shift | key >> 60,
                region: DamageRegion::default(),
            };
            let before = [5, 1, 9, 13, 5, 2, 1, 5, 7, 3].map(painted);
            let after = [1, 6, 5, 5, 13, 9, 5, 5, 1, 1, 8, 3, 7].map(painted);
            let mut free = before.iter().map(|item| Some(item.key)).collect::<Vec<_>>();
            let expected = after.iter().enumerate().filter_map(|(new, item)| {
                let old = free.iter().position(|key| *key == Some(item.key))?;
                free[old] = None;
                Some((old, new))
            });
            assert_eq!(matches(&before, &after), expected.collect::<Vec<_>>());
        }
    }

    #[test]
    fn reordered_duplicates_emit_old_gaps_before_new_gaps() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let before = [0, 1, 2, 1, 3, 4, 5, 6, 9].map(painted);
        let after = [0, 7, 2, 1, 1, 4, 8, 6, 9].map(painted);
        let mut changed = Vec::new();
        let mut measured = after.map(|item| Painted {
            region: DamageRegion::default(),
            ..item
        });
        changed_primitives(
            &before,
            &mut measured,
            |index| after[index].region,
            |area| changed.push(area.left),
        );
        assert_eq!(changed, [2, 3, 5, 7, 2, 8]);
        assert_eq!(
            measured.map(|item| item.region),
            after.map(|item| item.region)
        );
    }

    #[test]
    fn equal_primitives_are_paired_in_paint_order() {
        let painted = |key| Painted {
            key,
            region: DamageRegion::default(),
        };
        let before = [7, 9, 7, 7, 4, 9, 1].map(painted);
        let after = [9, 7, 9, 9, 1, 7, 1, 4].map(painted);
        assert_eq!(
            matches(&before, &after),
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
        assert_eq!(damage.painted.len(), 1);
        damage.reset();
        assert_eq!(damage.painted.capacity(), 0);
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
    }

    #[test]
    fn outside_content_redraws_its_frame_and_the_next_one() {
        let whole = region(0, 0, 100, 100);
        let quads: Vec<_> = (0..64)
            .map(|index| quad((index % 8) as f32 * 10.0, (index / 8) as f32 * 10.0))
            .collect();
        let mut with_custom = Scene::default();
        for &quad in &quads {
            with_custom.insert_primitive(quad);
        }
        with_custom.insert_primitive(PaintCustom {
            order: 0,
            bounds: quad(10.0, 10.0).bounds,
            content_mask: quad(10.0, 10.0).content_mask,
            reads_target: false,
            data: Rc::new(()),
        });
        with_custom.finish();
        for buffers in [1, 3] {
            let mut damage = FrameDamage::default();
            for _ in 0..buffers {
                assert_eq!(advance(&mut damage, &quads, TARGET, buffers), whole);
            }
            assert!(advance(&mut damage, &quads, TARGET, buffers).is_empty());
            assert_eq!(damage.painted.len(), quads.len());
            for _ in 0..2 {
                let changes =
                    damage.advance(&with_custom, &AtlasChanges::default(), TARGET, buffers);
                assert_eq!(changes.bounds, whole);
                assert_eq!(damage.painted.capacity(), 0);
            }
            for _ in 0..buffers {
                assert_eq!(advance(&mut damage, &quads, TARGET, buffers), whole);
            }
            assert!(advance(&mut damage, &quads, TARGET, buffers).is_empty());
        }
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
    fn adding_or_removing_a_glyph_keeps_the_rows_after_it() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let row = (0..256).map(painted).collect::<Vec<_>>();
        let mut longer = row.clone();
        longer.insert(7, painted(400));
        longer[231] = painted(401);
        let check = |before: &[Painted], after: &[Painted], expected: &[i32], indices: &[usize]| {
            let mut next = after.to_vec();
            for item in &mut next {
                item.region = DamageRegion::default();
            }
            let mut damaged = Vec::new();
            let mut measured = Vec::new();
            changed_primitives(
                before,
                &mut next,
                |i| {
                    measured.push(i);
                    after[i].region
                },
                |area| damaged.push(area.left),
            );
            assert_eq!(damaged, expected);
            assert_eq!(measured, indices);
            for (item, expected) in next.iter().zip(after) {
                assert_eq!(item.region, expected.region);
            }
        };
        check(&row, &longer, &[230, 400, 401], &[7, 231]);
        check(&longer, &row, &[400, 401, 230], &[230]);
        longer[3] = painted(402);
        check(&row, &longer, &[3, 230, 402, 400, 401], &[3, 7, 231]);
        check(&longer, &row, &[402, 400, 401, 3, 230], &[3, 230]);
        let mut appended = row.clone();
        appended[7] = painted(400);
        appended.push(painted(401));
        check(&row, &appended, &[7, 400, 401], &[7, 256]);
        check(&appended, &row, &[400, 401, 7], &[7]);
        // Two rows get longer and one gets shorter.
        let mut answered = longer.clone();
        answered.insert(120, painted(403));
        answered.remove(60);
        check(
            &row,
            &answered,
            &[3, 59, 230, 402, 400, 403, 401],
            &[3, 7, 119, 231],
        );
        check(
            &answered,
            &row,
            &[402, 400, 403, 401, 3, 59, 230],
            &[3, 59, 230],
        );
        longer[7] = row[230];
        assert!(few_edits(&row[7..231], &mut longer[7..232]).is_none());
    }

    #[test]
    fn distant_replacements_keep_the_intervening_regions() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let before = (0..256).map(painted).collect::<Vec<_>>();
        let mut after = before.clone();
        after[6] = painted(300);
        after[81] = painted(300);
        after[221] = painted(301);
        let mut measured = after.clone();
        for item in &mut measured {
            item.region = DamageRegion::default();
        }
        let mut changed = Vec::new();
        let mut looked_up = Vec::new();
        changed_primitives(
            &before,
            &mut measured,
            |i| {
                looked_up.push(i);
                after[i].region
            },
            |area| changed.push(area.left),
        );
        assert_eq!(changed, [6, 81, 221, 300, 300, 301]);
        assert_eq!(looked_up, [6, 81, 221]);
        for (item, expected) in measured.iter().zip(&after) {
            assert_eq!(item.region, expected.region);
        }
        assert_eq!(
            replacements(&before, &mut after).as_deref(),
            Some([6, 81, 221].as_slice())
        );
        // An element without a counterpart at the end counts as a change too.
        assert!(replacements(&before[..255], &mut after).is_none());
        after[6] = before[221];
        assert!(replacements(&before, &mut after).is_none());
        assert!(replacements(&before, &mut after[1..]).is_none());
        after.reverse();
        assert!(replacements(&before, &mut after).is_none());
    }

    #[test]
    fn only_primitives_that_changed_places_are_damaged() {
        let painted = |key| Painted {
            key,
            region: region(key as i32, 0, key as i32 + 1, 1),
        };
        let order = |keys: &[u64]| keys.iter().copied().map(painted).collect::<Vec<_>>();
        let changed = |before: &[u64], after: &[u64]| {
            let mut damage = Damage::default();
            let after = order(after);
            changed_primitives(
                &order(before),
                &mut after.clone(),
                |index| after[index].region,
                |rect| damage.add(rect),
            );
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
    fn damage_rect_inflation_boundaries_and_content_mask_clipping() {
        let srect = |x, y, w, h| {
            Bounds::new(
                point(ScaledPixels(x), ScaledPixels(y)),
                size(ScaledPixels(w), ScaledPixels(h)),
            )
        };
        let mask = |x, y, w, h| ContentMask {
            bounds: srect(x, y, w, h),
        };
        let full = mask(0.0, 0.0, 200.0, 200.0);
        let d_bounds = Bounds::new(
            point(DevicePixels(10), DevicePixels(20)),
            size(DevicePixels(30), DevicePixels(40)),
        );
        // Inflated rect for (10, 20, 30, 40) is [9, 19]..[41, 61].
        for rect in [
            DamageRect::from_device_bounds(d_bounds),
            DamageRect::from_scissor((10, 20, 30, 40)),
        ] {
            for (b, expected) in [
                (srect(8.0, 25.0, 1.0, 10.0), false),
                (srect(8.0, 25.0, 1.5, 10.0), true),
                (srect(41.0, 25.0, 1.0, 10.0), false),
                (srect(40.5, 25.0, 1.0, 10.0), true),
                (srect(15.0, 18.0, 10.0, 1.0), false),
                (srect(15.0, 18.0, 10.0, 1.5), true),
                (srect(15.0, 61.0, 10.0, 1.0), false),
                (srect(15.0, 60.5, 10.0, 1.0), true),
                (srect(20.0, 30.0, 0.0, 10.0), false),
                (srect(20.0, 30.0, 10.0, 0.0), false),
            ] {
                assert_eq!(rect.intersects_clipped(b, &full), expected, "{b:?}");
            }
            for (b, m) in [
                (srect(5.0, 25.0, 20.0, 10.0), mask(5.0, 25.0, 4.0, 10.0)),
                (srect(25.0, 25.0, 25.0, 10.0), mask(41.0, 25.0, 9.0, 10.0)),
                (srect(15.0, 10.0, 10.0, 20.0), mask(15.0, 10.0, 10.0, 9.0)),
                (srect(15.0, 40.0, 10.0, 30.0), mask(15.0, 61.0, 10.0, 9.0)),
                (srect(15.0, 25.0, 5.0, 10.0), mask(20.0, 25.0, 5.0, 10.0)),
                (srect(15.0, 25.0, 10.0, 5.0), mask(15.0, 30.0, 10.0, 5.0)),
            ] {
                assert!(!rect.intersects_clipped(b, &m), "{b:?} / {m:?}");
            }
            assert!(damage_intersects_clipped(
                Some(rect),
                srect(15.0, 25.0, 10.0, 10.0),
                &full
            ));
            assert!(!damage_intersects_clipped(
                Some(rect),
                srect(100.0, 25.0, 10.0, 10.0),
                &full
            ));
        }
        assert!(damage_intersects_clipped(
            None,
            srect(500.0, 500.0, 0.0, 0.0),
            &mask(0.0, 0.0, 0.0, 0.0)
        ));
        let max_d = DamageRect::from_device_bounds(Bounds::new(
            point(DevicePixels(i32::MAX), DevicePixels(i32::MAX)),
            size(DevicePixels(10), DevicePixels(10)),
        ));
        let max_s = DamageRect::from_scissor((u32::MAX, u32::MAX, 10, 10));
        assert!(!max_d.intersects_clipped(srect(0.0, 0.0, 10.0, 10.0), &full));
        assert!(!max_s.intersects_clipped(srect(0.0, 0.0, 10.0, 10.0), &full));
    }

    #[test]
    fn for_each_visible_run_handles_empty_unfiltered_and_disjoint_subranges() {
        let items = [true, true, false, true, true, false, true];
        let trailing = [false, false, true, false, true, true, false];
        let damage = Some(DamageRect::from_scissor((0, 0, 1, 1)));
        let collect = |range: Range<usize>, dmg, flags: &[bool]| {
            let mut runs = Vec::new();
            for_each_visible_run(flags, range, dmg, |&v| v, |r| runs.push(r));
            runs
        };
        assert_eq!(collect(2..2, None, &items), Vec::<Range<usize>>::new());
        assert_eq!(collect(2..2, damage, &items), Vec::<Range<usize>>::new());
        let mut unfiltered = Vec::new();
        for_each_visible_run(
            &items,
            1..5,
            None,
            |_| panic!("is_visible must not run without damage"),
            |r| unfiltered.push(r),
        );
        assert_eq!(unfiltered, vec![1..5]);
        assert_eq!(collect(1..6, damage, &items), vec![1..2, 3..5]);
        assert_eq!(collect(1..6, damage, &trailing), vec![2..3, 4..6]);
        assert_eq!(
            collect(0..4, damage, &[false; 4]),
            Vec::<Range<usize>>::new()
        );
    }

    #[test]
    fn clamp_scissor_bounds_clamps_and_rejects_empty_or_overflowing() {
        let drect = |x, y, w, h| {
            Bounds::new(
                point(DevicePixels(x), DevicePixels(y)),
                size(DevicePixels(w), DevicePixels(h)),
            )
        };
        let vp = size(DevicePixels(100), DevicePixels(80));
        for (input, viewport, expected) in [
            (drect(120, 90, 10, 10), vp, None),
            (drect(100, 0, 10, 10), vp, None),
            (drect(0, 80, 10, 10), vp, None),
            (drect(-20, 10, 20, 10), vp, None),
            (drect(10, -20, 10, 20), vp, None),
            (drect(10, 10, 0, 10), vp, None),
            (drect(10, 10, 10, 0), vp, None),
            (drect(10, 10, -5, 10), vp, None),
            (drect(i32::MAX, 10, 10, 10), vp, None),
            (
                drect(0, 0, 10, 10),
                size(DevicePixels(0), DevicePixels(80)),
                None,
            ),
            (
                drect(0, 0, 10, 10),
                size(DevicePixels(-10), DevicePixels(80)),
                None,
            ),
            (drect(-5, -4, 20, 14), vp, Some(drect(0, 0, 15, 10))),
            (drect(90, 70, 30, 30), vp, Some(drect(90, 70, 10, 10))),
            (drect(-10, -10, 200, 200), vp, Some(drect(0, 0, 100, 80))),
            (
                drect(10, 10, i32::MAX, i32::MAX),
                vp,
                Some(drect(10, 10, 90, 70)),
            ),
        ] {
            assert_eq!(clamp_scissor_bounds(input, viewport), expected, "{input:?}");
        }
    }
}
