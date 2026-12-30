use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
    ops::Range,
    rc::{Rc, Weak},
};

use gpui_util::collections::FxHasher;
use smallvec::SmallVec;

use super::painted_frame::has_outside_content;
use crate::{
    AtlasChanges, AtlasTextureId, AtlasTile, Bounds, ContentMask, Corners, DevicePixels, Edges,
    EffectStep, EffectTarget, Hsla, MonochromeSprite, PaintCustom, PolychromeSprite,
    PrimitiveBatch, Quad, ScaledPixels, Scene, Shadow, Size, SubpixelSprite, TileId,
    TransformationMatrix, Underline,
    buffer_retention::{BufferRetention, shrink_vec},
    effect::{CanonicalKeptImages, EffectImages, effect_scissor},
    point, size,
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

    /// The smallest rectangle that covers both regions, ignoring an empty operand.
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        self.union_nonempty(other)
    }

    fn union_nonempty(self, other: Self) -> Self {
        debug_assert!(!self.is_empty() && !other.is_empty());
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    #[inline(always)]
    fn intersects(self, other: Self) -> bool {
        self.left.max(other.left) < self.right.min(other.right)
            && self.top.max(other.top) < self.bottom.min(other.bottom)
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

    /// The four rectangles left of `self` above, below, left and right of `inside`, which must lie
    /// within `self`. Empty sides satisfy [`Self::is_empty`].
    pub fn around(self, inside: Self) -> [Self; 4] {
        let Self {
            left: inside_left,
            top,
            right: inside_right,
            bottom,
        } = inside;
        let [mut above, mut below, mut left, mut right] = [self; 4];
        (above.bottom, below.top) = (top, bottom);
        (left.top, left.right, left.bottom) = (top, inside_left, bottom);
        (right.top, right.left, right.bottom) = (top, inside_right, bottom);
        [above, below, left, right]
    }

    /// How many pixels the region covers, or `0` when [`Self::is_empty`].
    pub fn area(self) -> i64 {
        if self.is_empty() {
            return 0;
        }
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

/// From the x, y, width and height that [`effect_scissor`] returns.
impl From<[u32; 4]> for DamageRegion {
    fn from([x, y, width, height]: [u32; 4]) -> Self {
        Self {
            left: x as i32,
            top: y as i32,
            right: (x + width) as i32,
            bottom: (y + height) as i32,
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

/// Limits both the search per changed primitive and the number of rectangles drawn.
pub const MAX_DAMAGE_REGIONS: usize = 8;

/// Software pays for each pixel. On a GPU each extra region can cost another draw.
#[derive(Clone, Copy)]
enum MergeCost {
    Pixels,
    DrawCalls,
}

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
    filtered: Vec<usize>,
}

impl Damage {
    /// Grows the damage to what [`cover_effects`] adds. Its sparse regions don't overlap, and the bounds alone are
    /// left if `sparse` is false or drawing the regions saves too little.
    pub fn over_effects(&self, scene: &Scene, size: [u32; 2], sparse: bool) -> Self {
        if self.bounds.is_empty() {
            return Self::default();
        }
        let whole_target = DamageRegion {
            left: 0,
            top: 0,
            right: i32::try_from(size[0]).unwrap_or(i32::MAX),
            bottom: i32::try_from(size[1]).unwrap_or(i32::MAX),
        };
        if !sparse || self.count <= 1 {
            if self.bounds.left <= whole_target.left
                && self.bounds.top <= whole_target.top
                && self.bounds.right >= whole_target.right
                && self.bounds.bottom >= whole_target.bottom
            {
                return Self {
                    bounds: self.bounds,
                    ..Self::default()
                };
            }
            let whole = cover_reads(scene, [self.bounds], size, &self.filtered);
            return Self {
                bounds: whole.first().copied().unwrap_or_default(),
                ..Self::default()
            };
        }
        let mut covered = Self::default();
        let regions = self.regions_over_effects(scene, size);
        for (slot, region) in covered.regions.iter_mut().zip(&regions) {
            *slot = *region;
            covered.bounds = covered.bounds.union(*region);
        }
        covered.count = regions.len();
        if covered.sparse_regions().is_none() {
            if covered.count == 1 && covered.bounds.intersect(self.bounds) == self.bounds {
                covered.count = 0;
            } else {
                let whole = cover_reads(scene, [self.bounds], size, &self.filtered);
                covered.count = 0;
                covered.bounds = whole.first().copied().unwrap_or_default();
            }
        }
        covered
    }

    #[doc(hidden)]
    pub fn regions_over_effects(
        &self,
        scene: &Scene,
        size: [u32; 2],
    ) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        cover_reads(scene, self.separate_regions(), size, &self.filtered)
    }

    /// [`cover_effects_in_parts`] of this damage.
    #[doc(hidden)]
    pub fn parts_over_effects(
        &self,
        scene: &Scene,
        size: [u32; 2],
    ) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
        cover_reads_in_parts(scene, self.separate_regions(), size, &self.filtered)
    }

    fn add(&mut self, region: DamageRegion) {
        self.add_with(region, |_| true);
    }

    fn add_with(&mut self, region: DamageRegion, mut allow_wide_merge: impl FnMut(&Self) -> bool) {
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
            let joined = prior.union_nonempty(region);
            // After an overflow the draw-call limit can join a large incoming
            // panel to a tiny distant glyph. Software can decline that merge.
            let extra = joined.area() - prior.area() - region.area();
            if extra <= region.area().saturating_mul(self.overflows)
                && (extra <= prior.area().saturating_mul(self.overflows) || allow_wide_merge(self))
            {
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
        // Each of the occupied slots participates in several comparisons.
        let areas = self.regions.map(DamageRegion::area);
        let incoming = region.area();
        let mut least = i64::MAX;
        let mut closest = (0, MAX_DAMAGE_REGIONS);
        for (index, first) in self.regions.iter().enumerate() {
            for other in index + 1..=MAX_DAMAGE_REGIONS {
                let second = *self.regions.get(other).unwrap_or(&region);
                let second_area = *areas.get(other).unwrap_or(&incoming);
                let extra = first.union_nonempty(second).area() - areas[index] - second_area;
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

/// Joins `regions` until none overlap and each contains the bounds of every effect that it touches and that reads
/// the frame around the pixels that it draws. `size` is the frame's.
///
/// Such an effect needs the pixels below it again, not the ones that it left there in the last frame, and may change
/// everything that it draws. Of any other effect a part will do. If it fills textures first, the regions that it
/// draws in are joined too, so that it fills them once.
pub fn cover_effects(
    scene: &Scene,
    regions: impl IntoIterator<Item = DamageRegion>,
    size: [u32; 2],
) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
    cover_reads(scene, regions, size, &[])
}

fn cover_reads(
    scene: &Scene,
    regions: impl IntoIterator<Item = DamageRegion>,
    [width, height]: [u32; 2],
    filtered: &[usize],
) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
    let mut reads = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
    let mut fills = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
    for placed in scene.customs.iter().filter_map(PaintCustom::effect) {
        if filtered.contains(&std::ptr::from_ref(placed).addr()) {
            continue;
        }
        let bounds = placed.effect.bounds;
        let Some(drawn) = effect_scissor(bounds, Some(&placed.clip), width, height) else {
            continue;
        };
        let steps = &placed.effect.steps;
        if steps.iter().any(EffectStep::reads_around) {
            reads.extend(effect_scissor(bounds, None, width, height).map(DamageRegion::from));
        } else if steps
            .iter()
            .any(|step| step.target() != EffectTarget::Frame)
        {
            fills.push(drawn.into());
        }
    }
    let intersects =
        |first: &DamageRegion, second: &DamageRegion| !first.intersect(*second).is_empty();
    let mut covered = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
    for mut region in regions {
        loop {
            // A region that grew can reach what it missed before.
            if let Some(read) = reads
                .iter()
                .find(|read| intersects(&region, read) && region.union(**read) != region)
            {
                region = region.union(*read);
            } else if let Some(at) = covered.iter().position(|other| {
                intersects(other, &region)
                    || fills
                        .iter()
                        .any(|fill| intersects(fill, other) && intersects(fill, &region))
            }) {
                region = region.union(covered.swap_remove(at));
            } else {
                break;
            }
        }
        covered.push(region);
    }
    covered
}

/// Like [`cover_effects`], for a renderer that draws every primitive in all regions before the next one, so that
/// an effect only needs its bounds to be in the regions together. Effects that overlap then add their own pixels
/// instead of the rectangle around them. Returns at most [`MAX_DAMAGE_REGIONS`] rectangles that don't overlap; if
/// there would be more, the two that add the fewest pixels are joined.
pub fn cover_effects_in_parts(
    scene: &Scene,
    regions: impl IntoIterator<Item = DamageRegion>,
    size: [u32; 2],
) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
    cover_reads_in_parts(scene, regions, size, &[])
}

fn cover_reads_in_parts(
    scene: &Scene,
    regions: impl IntoIterator<Item = DamageRegion>,
    [width, height]: [u32; 2],
    filtered: &[usize],
) -> SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]> {
    let mut parts = SmallVec::<[DamageRegion; MAX_DAMAGE_REGIONS]>::new();
    for region in regions {
        add_part(&mut parts, region);
    }
    let mut grew = !parts.is_empty();
    // A part that grew can reach an effect that it missed before.
    while std::mem::take(&mut grew) {
        for placed in scene.customs.iter().filter_map(PaintCustom::effect) {
            let bounds = placed.effect.bounds;
            if filtered.contains(&std::ptr::from_ref(placed).addr())
                || !placed.effect.steps.iter().any(EffectStep::reads_around)
                || effect_scissor(bounds, Some(&placed.clip), width, height).is_none()
            {
                continue;
            }
            let Some(read) = effect_scissor(bounds, None, width, height).map(DamageRegion::from)
            else {
                continue;
            };
            let covered = parts
                .iter()
                .map(|part| part.intersect(read).area())
                .sum::<i64>();
            if covered > 0 && covered < read.area() {
                add_part(&mut parts, read);
                grew = true;
            }
        }
    }
    parts
}

/// Adds the pixels of `region` to `parts`, which don't overlap. If there are too many of them, the two that add the
/// fewest pixels become one rectangle.
fn add_part(parts: &mut SmallVec<[DamageRegion; MAX_DAMAGE_REGIONS]>, region: DamageRegion) {
    // Never more than what is cut off one region by each part.
    let mut pending = SmallVec::<[DamageRegion; 4 * MAX_DAMAGE_REGIONS]>::new();
    pending.push(region);
    while let Some(region) = pending.pop() {
        if region.is_empty() {
            continue;
        }
        let hit = parts
            .iter()
            .map(|part| part.intersect(region))
            .find(|hit| !hit.is_empty());
        if let Some(hit) = hit {
            pending.extend(
                region
                    .around(hit)
                    .into_iter()
                    .filter(|side| !side.is_empty()),
            );
            continue;
        }
        // Two that make up a rectangle are one.
        if let Some(at) = parts
            .iter()
            .position(|part| part.union(region).area() == part.area() + region.area())
        {
            pending.push(parts.swap_remove(at).union(region));
            continue;
        }
        if parts.len() < MAX_DAMAGE_REGIONS {
            parts.push(region);
            continue;
        }
        let extra = |first: DamageRegion, second: DamageRegion| {
            first.union(second).area() - first.area() - second.area()
        };
        let mut closest = (0, None);
        let mut least = i64::MAX;
        for (at, &first) in parts.iter().enumerate() {
            let others = parts.iter().enumerate().skip(at + 1);
            for (other, &second) in others
                .map(|(other, second)| (Some(other), second))
                .chain([(None, &region)])
            {
                if extra(first, second) < least {
                    least = extra(first, second);
                    closest = (at, other);
                }
            }
        }
        let mut joined = match closest {
            (at, Some(other)) => {
                pending.push(region);
                // The later one first, so that the earlier one stays where it is.
                let second = parts.swap_remove(other);
                parts.swap_remove(at).union(second)
            }
            (at, None) => parts.swap_remove(at).union(region),
        };
        while let Some(at) = parts
            .iter()
            .position(|part| !part.intersect(joined).is_empty())
        {
            joined = joined.union(parts.swap_remove(at));
        }
        parts.push(joined);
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

/// Reusable buffers used across [`FrameDamage::advance`] calls.
#[derive(Default)]
struct DamageScratch {
    next_painted: Vec<Painted>,
    kept_images: CanonicalKeptImages,
    table_slots: Vec<u64>,
    next_chain: Vec<u32>,
    pairs: Vec<(usize, usize)>,
    tails: Vec<usize>,
    previous: Vec<usize>,
    frame_peak_table_slots: usize,
    frame_peak_next_chain: usize,
    frame_peak_pairs: usize,
    frame_peak_tails: usize,
    frame_peak_previous: usize,
    next_painted_retention: BufferRetention,
    table_slots_retention: BufferRetention,
    next_chain_retention: BufferRetention,
    pairs_retention: BufferRetention,
    tails_retention: BufferRetention,
    previous_retention: BufferRetention,
}

impl DamageScratch {
    fn finish_frame(&mut self, painted_used: usize) {
        let table_slots_used = std::mem::take(&mut self.frame_peak_table_slots);
        let next_chain_used = std::mem::take(&mut self.frame_peak_next_chain);
        let pairs_used = std::mem::take(&mut self.frame_peak_pairs);
        let tails_used = std::mem::take(&mut self.frame_peak_tails);
        let previous_used = std::mem::take(&mut self.frame_peak_previous);

        self.next_painted.clear();
        shrink_vec(
            &mut self.next_painted,
            &mut self.next_painted_retention,
            painted_used,
        );
        self.table_slots.clear();
        shrink_vec(
            &mut self.table_slots,
            &mut self.table_slots_retention,
            table_slots_used,
        );
        self.next_chain.clear();
        shrink_vec(
            &mut self.next_chain,
            &mut self.next_chain_retention,
            next_chain_used,
        );
        self.pairs.clear();
        shrink_vec(&mut self.pairs, &mut self.pairs_retention, pairs_used);
        self.tails.clear();
        shrink_vec(&mut self.tails, &mut self.tails_retention, tails_used);
        self.previous.clear();
        shrink_vec(
            &mut self.previous,
            &mut self.previous_retention,
            previous_used,
        );
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.next_painted.capacity() * size_of::<Painted>()
            + self.table_slots.capacity() * size_of::<u64>()
            + self.next_chain.capacity() * size_of::<u32>()
            + self.pairs.capacity() * size_of::<(usize, usize)>()
            + self.tails.capacity() * size_of::<usize>()
            + self.previous.capacity() * size_of::<usize>()
    }
}

// On the CPU we can afford another region if it saves enough pixels.
// Keep the original grouping too. A later change may make it cheaper again.
#[derive(Clone, Default)]
struct FrameChange {
    normal: Damage,
    fine: Option<Damage>,
}

impl FrameChange {
    fn add(&mut self, region: DamageRegion, cost: MergeCost) {
        // Follow a single path up to the first merge on which the rules disagree.
        if matches!(cost, MergeCost::Pixels) && self.fine.is_none() && self.normal.overflows > 0 {
            self.normal.add_with(region, |prior| {
                self.fine = Some(prior.clone());
                true
            });
        } else {
            self.normal.add(region);
        }
        if let Some(fine) = &mut self.fine {
            fine.add_with(region, |_| false);
        }
    }
}

/// Finds the part of the render target that differs from what it already holds.
///
/// Meant for renderers that draw on the processor. With a GPU, finding the changes takes more
/// processor time than it saves.
#[derive(Default)]
pub struct FrameDamage {
    effect_environment: (f32, crate::WindowAppearance),
    target: Option<FrameTarget>,
    batches: Vec<PrimitiveBatch>,
    batches_retention: BufferRetention,
    painted: Vec<Painted>,
    painted_retention: BufferRetention,
    scratch: DamageScratch,
    effect_images: EffectImages,
    last_effects: Vec<RecordedEffect>,
    /// What changed in each of the latest frames, one per buffer of the swap chain.
    /// The buffer about to be drawn into was last drawn that many frames ago.
    recent: VecDeque<FrameChange>,
}

struct RecordedEffect {
    data: Weak<dyn std::any::Any>,
    content_key: u64,
}

const MAX_FILTERS_TO_SCAN: usize = 16;
const MAX_CUSTOMS_FOR_FILTERS: usize = 256;

impl Scene {
    pub(crate) fn has_cacheable_filters(&self) -> bool {
        if self.customs.len() > MAX_CUSTOMS_FOR_FILTERS || !self.composite_groups().is_empty() {
            return false;
        }
        let mut filters = 0usize;
        for placed in self.customs.iter().filter_map(PaintCustom::effect) {
            if placed.effect.filter_end().is_some() {
                filters += 1;
                if filters > MAX_FILTERS_TO_SCAN {
                    return false;
                }
            }
        }
        filters > 0
    }
}

struct FilterNode<'a> {
    placed: &'a crate::PlacedEffect,
    painted_index: usize,
    area: DamageRegion,
    filter_end: Option<usize>,
    needed: bool,
}

impl FrameDamage {
    pub(super) fn recorded_effects(
        &self,
        scene: &Scene,
    ) -> Option<impl Iterator<Item = (super::DrawOrder, u64)>> {
        if self.last_effects.len() != scene.customs.len() {
            return None;
        }
        let pairs = self.last_effects.iter().zip(&scene.customs);
        pairs
            .clone()
            .all(|(saved, custom)| std::ptr::addr_eq(saved.data.as_ptr(), Rc::as_ptr(&custom.data)))
            .then(|| pairs.map(|(saved, custom)| (custom.order, saved.content_key)))
    }

    #[doc(hidden)]
    pub fn advance_with_effects<K: crate::EffectPoolKey, T: Clone>(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
        pool: &mut crate::EffectTexturePool<K, T>,
    ) -> Damage {
        self.advance_with_effects_into(scene, atlas, target, buffer_count, pool, None)
            .0
    }

    #[doc(hidden)]
    pub fn advance_with_effects_into<K: crate::EffectPoolKey, T: Clone>(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
        pool: &mut crate::EffectTexturePool<K, T>,
        out_batches: Option<&mut Vec<PrimitiveBatch>>,
    ) -> (Damage, bool) {
        let reset = self.target != Some(target)
            || !atlas.is_empty()
            || self.effect_environment != scene.effect_environment;
        self.effect_environment = scene.effect_environment;
        let mut damage =
            self.advance_frame(scene, atlas, target, buffer_count, MergeCost::DrawCalls);
        let filters = if self.target.is_some() && scene.has_cacheable_filters() {
            self.plan_filters(scene, target)
        } else {
            Vec::new()
        };
        let has_batches = self.target.is_some();
        if let Some(out_batches) = out_batches {
            out_batches.clear();
            if has_batches {
                out_batches.extend_from_slice(&self.batches);
            }
        }
        self.finish_batches();
        self.scratch.kept_images.clear_and_trim();
        damage.filtered = pool.plan(filters, reset);
        if buffer_count > 1
            && scene.has_effects()
            && let Some(last) = self.recent.back_mut()
        {
            last.normal.filtered.clone_from(&damage.filtered);
            last.normal = last
                .normal
                .over_effects(scene, [target.width, target.height], true);
            last.fine = None;
        }
        (damage, has_batches)
    }

    fn finish_batches(&mut self) {
        let batches_used = self.batches.len();
        self.batches.clear();
        shrink_vec(&mut self.batches, &mut self.batches_retention, batches_used);
    }

    fn plan_filters(&self, scene: &Scene, target: FrameTarget) -> Vec<(usize, u64, usize)> {
        let mut nodes = SmallVec::<[FilterNode<'_>; 32]>::new();
        let mut start = 0usize;
        for batch in &self.batches {
            if let PrimitiveBatch::Customs(range) = batch {
                for placed in scene.customs[range.clone()]
                    .iter()
                    .filter_map(PaintCustom::effect)
                {
                    let area = DamageRegion::from(
                        effect_scissor(placed.effect.bounds, None, target.width, target.height)
                            .unwrap_or_default(),
                    );
                    let filter_end = placed.effect.filter_end();
                    nodes.push(FilterNode {
                        placed,
                        painted_index: start,
                        area,
                        filter_end,
                        needed: filter_end.is_some(),
                    });
                    start += 1;
                }
            } else {
                start += batch_len(batch);
            }
        }

        for i in (0..nodes.len()).rev() {
            if nodes[i].needed {
                continue;
            }
            let area = nodes[i].area;
            let effect = &nodes[i].placed.effect;
            if nodes[i + 1..].iter().any(|later| {
                later.needed
                    && (area.intersects(later.area)
                        || later.placed.effect.shares_kept_image(effect))
            }) {
                nodes[i].needed = true;
            }
        }
        nodes.retain(|node| node.needed);
        if nodes.is_empty() {
            return Vec::new();
        }

        let areas: SmallVec<[DamageRegion; 16]> = nodes.iter().map(|node| node.area).collect();
        let mut union_area = DamageRegion::default();
        for &area in &areas {
            union_area = union_area.union(area);
        }
        let limit = nodes.last().map_or(0, |node| node.painted_index);
        let mut hashers: SmallVec<[FxHasher; 16]> =
            smallvec::smallvec![FxHasher::default(); nodes.len()];
        let mut first_active = 0usize;
        for (idx, item) in self.painted[..limit].iter().enumerate() {
            let mut advanced = false;
            while first_active < nodes.len() && nodes[first_active].painted_index <= idx {
                first_active += 1;
                advanced = true;
            }
            if advanced {
                union_area = DamageRegion::default();
                for &area in &areas[first_active..] {
                    union_area = union_area.union(area);
                }
            }
            if !item.region.intersects(union_area) {
                continue;
            }
            if first_active + 1 == areas.len() {
                hashers[first_active].write_u64(item.key);
            } else {
                for (&area, hasher) in areas[first_active..]
                    .iter()
                    .zip(&mut hashers[first_active..])
                {
                    if area.intersects(item.region) {
                        hasher.write_u64(item.key);
                    }
                }
            }
        }

        let mut below_hashes: SmallVec<[u64; 16]> = smallvec::smallvec![0; nodes.len()];
        let mut filters = Vec::new();
        for k in 0..nodes.len() {
            let area = areas[k];
            let effect = &nodes[k].placed.effect;
            for j in 0..k {
                if area.intersects(areas[j]) || effect.shares_kept_image(&nodes[j].placed.effect) {
                    hashers[k].write_u64(below_hashes[j]);
                }
            }
            let inputs = hashers[k].finish();
            below_hashes[k] = key(inputs, &self.painted[nodes[k].painted_index].key);
            if let Some(first) = nodes[k].filter_end {
                let filter = key(
                    inputs,
                    &nodes[k]
                        .placed
                        .steps_key_with_kept(first, &self.scratch.kept_images),
                );
                filters.push((std::ptr::from_ref(nodes[k].placed).addr(), filter, first));
            }
        }
        filters
    }

    /// Makes the next frames redraw everything, because the buffers' contents are unknown.
    pub fn reset(&mut self) {
        self.target = None;
        self.batches = Vec::new();
        self.batches_retention.reset();
        self.painted = Vec::new();
        self.painted_retention.reset();
        self.scratch = DamageScratch::default();
        self.effect_images = EffectImages::default();
        self.last_effects = Vec::new();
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
        let (normal, fine) = self.advance_for_scroll(scene, atlas, target, buffer_count);
        fine.unwrap_or(normal)
    }

    /// Keeps the original grouping available for scroll detection. A large
    /// rectangle can be cheaper to move than several small ones are to paint.
    #[doc(hidden)]
    pub fn advance_for_scroll(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
    ) -> (Damage, Option<Damage>) {
        let redraw = self.advance_frame(scene, atlas, target, buffer_count, MergeCost::Pixels);
        self.finish_batches();
        self.scratch.kept_images.clear_and_trim();
        if redraw.overflows > 0 || self.recent.iter().any(|frame| frame.fine.is_some()) {
            let mut fine = Damage::default();
            for frame in &self.recent {
                for &region in frame.fine.as_ref().unwrap_or(&frame.normal).regions() {
                    fine.add_with(region, |_| false);
                }
            }
            // Separating overlaps can itself join two regions. Compare the
            // area we will actually paint after combining the buffer history.
            let area = |d: &Damage| d.separate_regions().iter().map(|r| r.area()).sum::<i64>();
            if fine.regions() != redraw.regions() && area(&fine) < area(&redraw) {
                return (redraw, Some(fine));
            }
        }
        (redraw, None)
    }

    /// Trims the ends of glyph runs for a small repaint. Pass the same scene
    /// as in the last call to `advance_for_scroll` so the measured bounds,
    /// including transforms and masks, are still in paint order.
    #[doc(hidden)]
    pub fn batches_for_redraw<'a>(
        &'a self,
        scene: &'a Scene,
        clip: DamageRegion,
    ) -> impl Iterator<Item = PrimitiveBatch> + 'a {
        let mut start = 0;
        scene.batches().filter_map(move |mut batch| {
            let offset = start;
            start += batch_len(&batch);
            if let PrimitiveBatch::MonochromeSprites { range, .. }
            | PrimitiveBatch::SubpixelSprites { range, .. } = &mut batch
                // Scenes with outside content have no stored measurements.
                && let Some(run) = self.painted.get(offset..start)
            {
                let touches = |glyph: &Painted| !glyph.region.intersect(clip).is_empty();
                let first = run.iter().position(touches)?;
                let last = run.iter().rposition(touches)?;
                *range = range.start + first..range.start + last + 1;
            }
            Some(batch)
        })
    }

    fn advance_frame(
        &mut self,
        scene: &Scene,
        atlas: &AtlasChanges,
        target: FrameTarget,
        buffer_count: usize,
        cost: MergeCost,
    ) -> Damage {
        let whole = DamageRegion {
            left: 0,
            top: 0,
            right: target.width as i32,
            bottom: target.height as i32,
        };
        let has_outside_content = has_outside_content(scene);
        if has_outside_content {
            self.batches = Vec::new();
            self.batches_retention.reset();
            self.painted = Vec::new();
            self.painted_retention.reset();
            self.scratch = DamageScratch::default();
            self.last_effects.clear();
        } else {
            self.batches.clear();
            self.batches.extend(scene.batches());
            self.scratch.kept_images.populate(scene);
            painted_in_order(
                scene,
                &self.batches,
                &self.scratch.kept_images,
                &mut self.scratch.next_painted,
                &mut self.last_effects,
            );
        }
        let measure = regions_in_order(scene, &self.batches);
        if buffer_count == 0
            || has_outside_content
            || self.target != Some(target)
            || buffer_count > self.recent.len()
        {
            measure_primitives(&self.painted, &mut self.scratch.next_painted, measure);
            self.target = (!has_outside_content).then_some(target);
            self.recent.clear();
            self.recent.resize(
                buffer_count,
                FrameChange {
                    normal: Damage {
                        bounds: whole,
                        ..Damage::default()
                    },
                    fine: None,
                },
            );
        } else {
            let mut changed = FrameChange::default();
            match atlas {
                AtlasChanges::Tiles(_) => {
                    // A changed panel usually comes before all the glyphs it contains.
                    // Skip them only where both groupings would keep their first slot.
                    let mut covered = DamageRegion::default();
                    let mut add = |region: DamageRegion| {
                        if covered.intersect(region) != region {
                            changed.add(region.intersect(whole), cost);
                            covered = changed.normal.regions()[0];
                            if let Some(fine) = &changed.fine {
                                covered = covered.intersect(fine.regions()[0]);
                            }
                        }
                    };
                    changed_primitives_with_scratch(
                        &self.painted,
                        &mut self.scratch,
                        measure,
                        &mut add,
                    );
                    repainted_tiles(scene, atlas, add);
                }
                AtlasChanges::Everything => {
                    measure_primitives(&self.painted, &mut self.scratch.next_painted, measure);
                    changed.add(whole, cost);
                }
            }
            changed.normal.join_dense();
            if let Some(fine) = &mut changed.fine {
                fine.join_dense();
                if fine.regions() == changed.normal.regions() {
                    changed.fine = None;
                }
            }
            self.recent.push_back(changed);
            while self.recent.len() > buffer_count {
                self.recent.pop_front();
            }
        }
        std::mem::swap(&mut self.painted, &mut self.scratch.next_painted);
        if !has_outside_content {
            let painted_len = self.painted.len();
            shrink_vec(&mut self.painted, &mut self.painted_retention, painted_len);
            self.scratch.finish_frame(painted_len);
        }
        // Until here the last ones were kept, so that a new image could not have the address of one of them.
        self.effect_images.keep(scene);
        let mut redraw = Damage::default();
        for frame in &self.recent {
            for &region in frame.normal.regions() {
                redraw.add(region);
            }
        }
        redraw
    }
}

/// Identifies the primitives of `batches`, whose regions are still empty.
fn painted_in_order(
    scene: &Scene,
    batches: &[PrimitiveBatch],
    kept: &CanonicalKeptImages,
    painted: &mut Vec<Painted>,
    recorded_effects: &mut Vec<RecordedEffect>,
) {
    painted.clear();
    painted.reserve(scene.len());
    recorded_effects.clear();
    recorded_effects.reserve(scene.customs.len());
    let unmeasured = |key| Painted {
        key,
        region: DamageRegion::default(),
    };
    for batch in batches {
        match batch {
            PrimitiveBatch::Shadows(range) => {
                let shadows = scene.shadows[range.clone()].iter();
                painted.extend(shadows.map(|shadow| unmeasured(shadow_key(shadow))));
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
                painted.extend(underlines.map(|underline| unmeasured(underline_key(underline))));
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                let mut cached: Option<([u32; 4], [u32; 4], u32, PrimitiveKey)> = None;
                for sprite in &scene.monochrome_sprites[range.clone()] {
                    let sprite_key = if sprite.transformation.is_unit() {
                        let mask_bits = bounds_bits(&sprite.content_mask.bounds);
                        let color_bits = color_bits(&sprite.color);
                        let animation = sprite.animation.0;
                        let prefix = match cached {
                            Some((m, c, a, prefix))
                                if m == mask_bits && c == color_bits && a == animation =>
                            {
                                prefix
                            }
                            _ => {
                                let prefix = monochrome_sprite_prefix(sprite);
                                cached = Some((mask_bits, color_bits, animation, prefix));
                                prefix
                            }
                        };
                        prefix.tile(&sprite.tile).bounds(&sprite.bounds).finish()
                    } else {
                        monochrome_sprite_key(sprite)
                    };
                    debug_assert_eq!(sprite_key, monochrome_sprite_key(sprite));
                    painted.push(unmeasured(sprite_key));
                }
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                let mut cached: Option<([u32; 4], [u32; 4], u32, PrimitiveKey)> = None;
                for sprite in &scene.subpixel_sprites[range.clone()] {
                    let sprite_key = if sprite.transformation.is_unit() {
                        let mask_bits = bounds_bits(&sprite.content_mask.bounds);
                        let color_bits = color_bits(&sprite.color);
                        let pad = sprite.pad;
                        let prefix = match cached {
                            Some((m, c, p, prefix))
                                if m == mask_bits && c == color_bits && p == pad =>
                            {
                                prefix
                            }
                            _ => {
                                let prefix = subpixel_sprite_prefix(sprite);
                                cached = Some((mask_bits, color_bits, pad, prefix));
                                prefix
                            }
                        };
                        prefix.tile(&sprite.tile).bounds(&sprite.bounds).finish()
                    } else {
                        subpixel_sprite_key(sprite)
                    };
                    debug_assert_eq!(sprite_key, subpixel_sprite_key(sprite));
                    painted.push(unmeasured(sprite_key));
                }
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                let sprites = scene.polychrome_sprites[range.clone()].iter();
                painted.extend(sprites.map(|sprite| unmeasured(polychrome_sprite_key(sprite))));
            }
            PrimitiveBatch::Customs(range) => {
                for (offset, custom) in scene.customs[range.clone()].iter().enumerate() {
                    if let Some(placed) = custom.effect() {
                        let content_key = kept.content_key_for_index(range.start + offset, placed);
                        recorded_effects.push(RecordedEffect {
                            data: Rc::downgrade(&custom.data),
                            content_key,
                        });
                        painted.push(unmeasured(key(7, &content_key)));
                    }
                }
            }
            // Their content can change while the scene stays the same.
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
    PrimitiveKey::new(0)
        .fields([
            blur_radius.0.to_bits(),
            u32::from(inset.as_bool()),
            *corner_curve as u32,
            u32::from(*pad),
        ])
        .bounds(bounds)
        .corners(corner_radii)
        .bounds(&content_mask.bounds)
        .color(color)
        .bounds(shape_bounds)
        .corners(shape_corner_radii)
        .finish()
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
    PrimitiveKey::new(3)
        .fields([
            wave_thickness.0.to_bits(),
            thickness.0.to_bits(),
            u32::from(wavy.as_bool()),
            0,
        ])
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .color(color)
        .finish()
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
    PrimitiveKey::new(6)
        .fields([
            *corner_curve as u32,
            u32::from(*pad),
            u32::from(grayscale.as_bool()),
            gpui_util::canonical_float_bits(*opacity),
        ])
        .tile(tile)
        .bounds(bounds)
        .bounds(&content_mask.bounds)
        .corners(corner_radii)
        .finish()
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
    PrimitiveKey::new(1)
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
        .corners(corner_radii)
        .edges(border_widths)
        .finish()
}

#[inline(always)]
fn bounds_bits(bounds: &Bounds<ScaledPixels>) -> [u32; 4] {
    [
        bounds.origin.x.0.to_bits(),
        bounds.origin.y.0.to_bits(),
        bounds.size.width.0.to_bits(),
        bounds.size.height.0.to_bits(),
    ]
}

#[inline(always)]
fn color_bits(color: &Hsla) -> [u32; 4] {
    [
        color.h.to_bits(),
        color.s.to_bits(),
        color.l.to_bits(),
        color.a.to_bits(),
    ]
}

fn monochrome_sprite_prefix(sprite: &MonochromeSprite) -> PrimitiveKey {
    let MonochromeSprite {
        order: _,
        animation,
        tile: _,
        bounds: _,
        content_mask,
        color,
        transformation,
    } = sprite;
    PrimitiveKey::new(4)
        .bounds(&content_mask.bounds)
        .color(color)
        .transformation(transformation, animation.0)
}

fn monochrome_sprite_key(sprite: &MonochromeSprite) -> u64 {
    monochrome_sprite_prefix(sprite)
        .tile(&sprite.tile)
        .bounds(&sprite.bounds)
        .finish()
}

fn subpixel_sprite_prefix(sprite: &SubpixelSprite) -> PrimitiveKey {
    let SubpixelSprite {
        order: _,
        pad,
        tile: _,
        bounds: _,
        content_mask,
        color,
        transformation,
    } = sprite;
    PrimitiveKey::new(5)
        .bounds(&content_mask.bounds)
        .color(color)
        .transformation(transformation, *pad)
}

fn subpixel_sprite_key(sprite: &SubpixelSprite) -> u64 {
    subpixel_sprite_prefix(sprite)
        .tile(&sprite.tile)
        .bounds(&sprite.bounds)
        .finish()
}

/// Hashes four fields of a primitive at a time, because a frame has thousands of glyphs.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PrimitiveKey(u64);

impl PrimitiveKey {
    // The secrets of wyhash. No fields look like them, so neither factor of a product is zero,
    // which would leave the other one out of the key.
    const START: u64 = 0xe703_7ed1_a0b4_28db;
    const SECRET: u64 = 0xa076_1d64_78bd_642f;

    #[inline(always)]
    pub fn new(kind: u64) -> Self {
        Self(Self::START ^ kind)
    }

    #[inline(always)]
    pub fn finish(self) -> u64 {
        self.0
    }

    /// Multiplies the fields and folds the product like wyhash.
    #[inline(always)]
    pub fn fields(self, [a, b, c, d]: [u32; 4]) -> Self {
        let first = u64::from(a) | u64::from(b) << 32;
        let second = u64::from(c) | u64::from(d) << 32;
        let product = u128::from(first ^ self.0) * u128::from(second ^ Self::SECRET);
        Self(product as u64 ^ (product >> 64) as u64)
    }

    /// Tells negative zero from zero, which at most redraws a primitive that looks the same.
    #[inline(always)]
    pub fn floats(self, floats: [f32; 4]) -> Self {
        self.fields(floats.map(f32::to_bits))
    }

    #[inline(always)]
    pub fn bounds(self, bounds: &Bounds<ScaledPixels>) -> Self {
        let Bounds { origin, size } = bounds;
        self.floats([origin.x.0, origin.y.0, size.width.0, size.height.0])
    }

    /// Adds `bounds` after moving them down by `dy`.
    #[inline(always)]
    pub fn shifted_bounds(self, bounds: &Bounds<ScaledPixels>, dy: f32) -> Self {
        let Bounds { origin, size } = bounds;
        self.floats([origin.x.0, origin.y.0 + dy, size.width.0, size.height.0])
    }

    #[inline(always)]
    pub fn color(self, color: &Hsla) -> Self {
        let Hsla { h, s, l, a } = *color;
        self.floats([h, s, l, a])
    }

    #[inline(always)]
    pub fn corners(self, corners: &Corners<ScaledPixels>) -> Self {
        let Corners {
            top_left,
            top_right,
            bottom_right,
            bottom_left,
        } = *corners;
        self.floats([top_left.0, top_right.0, bottom_right.0, bottom_left.0])
    }

    #[inline(always)]
    pub fn edges(self, edges: &Edges<ScaledPixels>) -> Self {
        let Edges {
            top,
            right,
            bottom,
            left,
        } = *edges;
        self.floats([top.0, right.0, bottom.0, left.0])
    }

    #[inline(always)]
    pub fn tile(self, tile: &AtlasTile) -> Self {
        let AtlasTile {
            texture_id: AtlasTextureId { index, kind },
            tile_id: TileId(tile_id),
            padding,
            bounds: Bounds { origin, size },
        } = *tile;
        self.fields([index, kind as u32, tile_id, padding]).fields([
            origin.x.0 as u32,
            origin.y.0 as u32,
            size.width.0 as u32,
            size.height.0 as u32,
        ])
    }

    #[inline(always)]
    pub fn transformation(self, transformation: &TransformationMatrix, extra: u32) -> Self {
        if transformation.is_unit() {
            return self.fields([0, 0, extra, 1]);
        }
        let TransformationMatrix {
            rotation_scale: [[xx, xy], [yx, yy]],
            translation: [x, y],
        } = *transformation;
        self.floats([xx, xy, yx, yy])
            .fields([x.to_bits(), y.to_bits(), extra, 0])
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
#[cfg(test)]
fn changed_primitives(
    before: &[Painted],
    after: &mut [Painted],
    measure: impl FnMut(usize) -> DamageRegion,
    add: impl FnMut(DamageRegion),
) {
    let mut scratch = DamageScratch {
        next_painted: after.to_vec(),
        ..DamageScratch::default()
    };
    changed_primitives_with_scratch(before, &mut scratch, measure, add);
    after.copy_from_slice(&scratch.next_painted);
}

fn changed_primitives_with_scratch(
    before: &[Painted],
    scratch: &mut DamageScratch,
    mut measure: impl FnMut(usize) -> DamageRegion,
    mut add: impl FnMut(DamageRegion),
) {
    let after = scratch.next_painted.as_mut_slice();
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
    if before.is_empty() || after.is_empty() || (before.len() == 1 && after.len() == 1) {
        scratch.pairs.clear();
    } else {
        matches_into(
            before,
            after,
            &mut scratch.table_slots,
            &mut scratch.next_chain,
            &mut scratch.pairs,
        );
        scratch.frame_peak_table_slots = scratch.table_slots.len();
        scratch.frame_peak_next_chain = scratch.next_chain.len();
        scratch.frame_peak_pairs = before.len().min(after.len());
    }
    let kept = if scratch.pairs.is_sorted_by_key(|&(old, _)| old) {
        scratch.pairs.as_slice()
    } else {
        let pairs_len = scratch.pairs.len();
        let kept = longest_increasing(
            &mut scratch.pairs,
            &mut scratch.tails,
            &mut scratch.previous,
        );
        scratch.frame_peak_tails = pairs_len;
        scratch.frame_peak_previous = pairs_len;
        kept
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
    if before.len().abs_diff(after.len()) > budget {
        return None;
    }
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

#[cfg(test)]
fn matches(before: &[Painted], after: &[Painted]) -> Vec<(usize, usize)> {
    let mut table_slots = Vec::new();
    let mut next_chain = Vec::new();
    let mut pairs = Vec::new();
    matches_into(before, after, &mut table_slots, &mut next_chain, &mut pairs);
    pairs
}

/// Pairs equal primitives by their indices, ordered by the index in `after`.
fn matches_into(
    before: &[Painted],
    after: &[Painted],
    table_slots: &mut Vec<u64>,
    next: &mut Vec<u32>,
    pairs: &mut Vec<(usize, usize)>,
) {
    // Одинаковые ключи сопоставляем в порядке рисования. Обход с конца
    // оставляет в таблице первое вхождение, остальные образуют цепочку.
    let first = KeyTable::new(before, table_slots);
    next.clear();
    for (index, item) in before.iter().enumerate().rev() {
        let slot = first.slot(item.key);
        let later = std::mem::replace(
            &mut first.slots[slot],
            KeyTable::pack(item.key, index as u32),
        ) as u32;
        if later != KeyTable::FREE {
            // Ссылки нужны только для повторов. Все следующие индексы меньше.
            if next.is_empty() {
                next.resize(index + 1, KeyTable::FREE);
            }
            next[index] = later;
        }
    }

    pairs.clear();
    pairs.reserve(before.len().min(after.len()));
    for (new_index, item) in after.iter().enumerate() {
        let slot = first.slot(item.key);
        let packed = first.slots[slot];
        let old_index = packed as u32;
        if old_index & KeyTable::PAIRED == 0 {
            pairs.push((old_index as usize, new_index));
            let next_entry = match next.get(old_index as usize) {
                Some(&later) if later != KeyTable::FREE => later,
                _ => old_index | KeyTable::PAIRED,
            };
            first.slots[slot] = (packed & KeyTable::TAG_MASK) | u64::from(next_entry);
        }
    }
}

/// Finds the first of the equal primitives that has no pair yet.
///
/// Keys are hashes already, so their lowest bits choose a slot. If another key has it, the next
/// slot is tried. At least half of the slots stay free.
struct KeyTable<'a> {
    items: &'a [Painted],
    slots: &'a mut Vec<u64>,
}

impl<'a> KeyTable<'a> {
    /// Set in the slot of a key whose primitives all have a pair.
    const PAIRED: u32 = 1 << 31;
    const FREE: u32 = u32::MAX;
    const FREE_SLOT: u64 = Self::FREE as u64;
    const TAG_MASK: u64 = !0xffff_ffff;

    #[inline(always)]
    const fn pack(key: u64, entry: u32) -> u64 {
        (key & Self::TAG_MASK) | entry as u64
    }

    fn new(items: &'a [Painted], slots: &'a mut Vec<u64>) -> Self {
        let needed = (items.len() * 2).next_power_of_two();
        slots.clear();
        slots.resize(needed, Self::FREE_SLOT);
        Self { items, slots }
    }

    /// The slot with `key`, or the free one where it belongs.
    #[inline]
    fn slot(&self, key: u64) -> usize {
        let mask = self.slots.len() - 1;
        let tag = key & Self::TAG_MASK;
        let mut slot = key as usize & mask;
        loop {
            let packed = self.slots[slot];
            let entry = packed as u32;
            if entry == Self::FREE {
                return slot;
            }
            if (packed & Self::TAG_MASK) == tag
                && self.items[(entry & !Self::PAIRED) as usize].key == key
            {
                return slot;
            }
            slot = (slot + 1) & mask;
        }
    }
}

/// The longest subsequence of `pairs` whose first indices increase.
fn longest_increasing<'a>(
    pairs: &'a mut [(usize, usize)],
    tails: &mut Vec<usize>,
    previous: &mut Vec<usize>,
) -> &'a [(usize, usize)] {
    // `tails[n]` is the pair that ends the best subsequence of `n + 1` pairs so far.
    tails.clear();
    tails.reserve(pairs.len());
    previous.clear();
    previous.reserve(pairs.len());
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
    fn retained_filters_follow_their_window_and_budget() {
        let mut pool = crate::EffectTexturePool::<crate::EffectTexture, u32>::default();
        let mut history = FrameDamage::default();
        let (mut scene, _) = test_effects::filtered_panels().next().unwrap();
        let texture = scene.customs[0].effect().unwrap().effect.textures[0];
        let mut advance = |scene: &Scene, budget| {
            pool.bytes_limit = budget;
            history.advance_with_effects(scene, &AtlasChanges::default(), TARGET, 3, &mut pool);
            pool.begin_frame(1);
            let placed = scene.customs.first()?.effect()?;
            if pool.filtered(placed).is_some() {
                return Some(true);
            }
            let value = pool.acquire(texture, || {}, || Ok::<_, ()>(1)).ok()?;
            pool.save_filter(placed, &[value], PartialEq::eq);
            pool.end_run();
            Some(false)
        };
        let budget = texture.byte_size();
        assert_eq!(advance(&scene, 0), Some(false));
        assert_eq!(advance(&scene, budget), Some(false));
        assert_eq!(advance(&scene, budget), Some(true));
        assert_eq!(advance(&scene, 0), Some(false));
        assert_eq!(advance(&scene, budget), Some(false));
        scene.effect_environment.0 = 2.;
        assert_eq!(advance(&scene, budget), Some(false));
        scene.effect_environment.1 = crate::WindowAppearance::Dark;
        assert_eq!(advance(&scene, budget), Some(false));
        assert_eq!(advance(&Scene::default(), budget), None);
        assert_eq!(advance(&scene, budget), Some(false));
    }

    #[test]
    fn only_effects_that_read_around_grow_the_damage() {
        let corner = |left, top| DamageRegion {
            left,
            top,
            right: left + 8,
            bottom: top + 8,
        };
        let changes = [corner(4, 4), corner(88, 88)];
        let mut damage = Damage::default();
        for region in changes {
            damage.add(region);
        }
        let covered = |effect, sparse| {
            let mut scene = Scene::default();
            let mask = ContentMask {
                bounds: Bounds::new(
                    point(ScaledPixels(0.0), ScaledPixels(0.0)),
                    size(ScaledPixels(100.0), ScaledPixels(100.0)),
                ),
            };
            scene.insert_primitive(PaintCustom::backdrop_effect(Rc::new(effect), mask));
            scene.finish();
            damage.over_effects(&scene, [TARGET.width, TARGET.height], sparse)
        };
        let whole = [0.0, 0.0, 100.0, 100.0];
        let by_pixel = covered(test_effects::pixel_inversion(whole, [100, 100]), true);
        assert_eq!(by_pixel.sparse_regions(), Some(&changes[..]));
        assert_eq!(by_pixel.bounds, damage.bounds);

        let joined = covered(test_effects::pixel_inversion(whole, [100, 100]), false);
        assert_eq!(
            (joined.sparse_regions(), joined.bounds),
            (None, damage.bounds)
        );

        let around = covered(test_effects::mirror(whole, [100, 100]), true);
        assert_eq!(around.sparse_regions(), None);
        assert_eq!(around.bounds.area(), 100 * 100);
    }

    fn rect(left: i32, top: i32, width: i32, height: i32) -> DamageRegion {
        DamageRegion {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    fn assert_parts(parts: &[DamageRegion], covered: &[DamageRegion]) {
        assert!(parts.len() <= MAX_DAMAGE_REGIONS);
        for (at, part) in parts.iter().enumerate() {
            for other in &parts[at + 1..] {
                assert!(part.intersect(*other).is_empty(), "{part:?} {other:?}");
            }
        }
        for region in covered {
            let pixels = parts
                .iter()
                .map(|part| part.intersect(*region).area())
                .sum::<i64>();
            assert_eq!(pixels, region.area(), "{region:?} in {parts:?}");
        }
    }

    #[test]
    fn overlapping_effects_add_only_their_own_pixels() {
        const FRAME: [u32; 2] = [3200, 2000];
        // A bar at the bottom left, over a panel of the whole height and over a strip to its right.
        let effects = [
            rect(0, 0, 324, 2000),
            rect(214, 1650, 221, 220),
            rect(214, 1780, 771, 220),
            rect(944, 1810, 2256, 190),
        ];
        let mut scene = Scene::default();
        let mask = ContentMask {
            bounds: Bounds::new(
                point(ScaledPixels(0.0), ScaledPixels(0.0)),
                size(ScaledPixels(3200.0), ScaledPixels(2000.0)),
            ),
        };
        for effect in effects {
            let area = [
                effect.left,
                effect.top,
                effect.right - effect.left,
                effect.bottom - effect.top,
            ]
            .map(|side| side as f32);
            let effect = Rc::new(test_effects::mirror(area, FRAME));
            scene.insert_primitive(PaintCustom::backdrop_effect(effect, mask));
        }
        scene.finish();
        let spinner = rect(299, 1734, 52, 52);

        let around = cover_effects(&scene, [spinner], FRAME);
        assert_eq!(around.as_slice(), [rect(0, 0, 3200, 2000)]);

        let parts = cover_effects_in_parts(&scene, [spinner], FRAME);
        assert_parts(&parts, &effects);
        let area = parts.iter().map(|part| part.area()).sum::<i64>();
        assert!(area < 3200 * 2000 / 5, "{area} pixels in {parts:?}");
    }

    #[test]
    fn parts_do_not_overlap_and_cover_every_region() {
        let mut state = 0x2545_f491_u32;
        let mut below = |end: u32| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state % end) as i32
        };
        for _ in 0..2000 {
            let regions = (0..1 + below(24))
                .map(|_| rect(below(100), below(100), 1 + below(40), 1 + below(40)))
                .collect::<Vec<_>>();
            let parts =
                cover_effects_in_parts(&Scene::default(), regions.iter().copied(), [140, 140]);
            assert_parts(&parts, &regions);
        }
    }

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
    fn a_small_redraw_keeps_the_glyphs_that_reach_it() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(5., 70.));
        for x in [0., 24., 48., 72.] {
            scene.insert_primitive(monochrome_sprite(x, 0.));
        }
        for x in [0., 24., 48., 72.] {
            scene.insert_primitive(subpixel_sprite(x, 20.));
        }
        let mut moved = monochrome_sprite(16., 40.);
        moved.transformation =
            TransformationMatrix::unit().translate(point(ScaledPixels(32.), ScaledPixels(0.)));
        moved.tile.texture_id.index = 1;
        moved.content_mask.bounds.size.width = ScaledPixels(50.);
        scene.insert_primitive(moved);
        scene.finish();
        let mut damage = FrameDamage::default();
        let selected = |damage: &FrameDamage, clip| {
            let mut glyphs = Vec::new();
            let mut quads = 0;
            for batch in damage.batches_for_redraw(&scene, clip) {
                match batch {
                    PrimitiveBatch::MonochromeSprites { range, .. } => {
                        glyphs.extend(range.map(|i| (false, i)));
                    }
                    PrimitiveBatch::SubpixelSprites { range, .. } => {
                        glyphs.extend(range.map(|i| (true, i)));
                    }
                    PrimitiveBatch::Quads(range) => quads += range.len(),
                    _ => unreachable!(),
                }
            }
            assert_eq!(quads, 1);
            glyphs.sort_unstable();
            glyphs
        };
        let part = region(47, 0, 48, 52);
        assert_eq!(selected(&damage, part).len(), 9);
        damage.advance_for_scroll(&scene, &AtlasChanges::default(), TARGET, 1);
        assert_eq!(selected(&damage, part), [(false, 2), (false, 4), (true, 2)]);
        assert!(selected(&damage, region(46, 0, 47, 52)).is_empty());
        damage.reset();
        assert_eq!(selected(&damage, part).len(), 9);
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
    fn a_popup_and_a_line_of_text_leave_the_gap_between_them_alone() {
        let target = FrameTarget {
            width: 320,
            height: 412,
            ..TARGET
        };
        // The line exhausts the eight slots before the popup arrives.
        let mut scene = Scene::default();
        for i in 0..10 {
            scene.insert_primitive(quad(1.0 + 32.0 * i as f32, 401.0));
        }
        let mut popup = quad(1.0, 1.0);
        popup.bounds.size = crate::size(318.0.into(), 158.0.into());
        popup.content_mask.bounds = popup.bounds;
        scene.insert_primitive(popup);
        scene.finish();
        let empty = Scene::default();
        let atlas = AtlasChanges::default();
        let gap = region(0, 160, 320, 400);
        for age in 1..=3 {
            let mut software = FrameDamage::default();
            let mut gpu = FrameDamage::default();
            let mut pool = crate::EffectTexturePool::<crate::EffectTexture, u32>::default();
            for _ in 0..age {
                software.advance(&empty, &atlas, target, age);
                gpu.advance_with_effects(&empty, &atlas, target, age, &mut pool);
            }
            for _ in 0..age {
                let cpu = software.advance(&scene, &atlas, target, age);
                let parts = cpu.separate_regions();
                assert!(parts.contains(&region(0, 0, 320, 160)), "{parts:?}");
                assert!(parts.iter().all(|part| part.intersect(gap).is_empty()));
                assert!(parts.iter().any(|part| part.bottom == 412));

                let draws = gpu.advance_with_effects(&scene, &atlas, target, age, &mut pool);
                assert_eq!(draws.bounds, cpu.bounds);
                assert_eq!(draws.regions().len(), 1);
            }
            assert!(
                software
                    .advance(&scene, &atlas, target, age)
                    .bounds
                    .is_empty()
            );
            assert!(
                gpu.advance_with_effects(&scene, &atlas, target, age, &mut pool)
                    .bounds
                    .is_empty()
            );
        }
    }

    #[test]
    fn merging_a_bar_with_a_row_can_leave_the_other_rows_alone() {
        let target = FrameTarget {
            width: 144,
            height: 108,
            ..TARGET
        };
        // Nine 12-by-12 changes including the antialiasing margin fill the
        // slots. A bar touches the bottom row. Deferring that merge instead
        // joins the first column, then the bar, then the entire grid.
        let mut grid: Vec<_> = (0..9)
            .map(|i| quad(1.0 + (i % 3) as f32 * 60.0, 1.0 + (i / 3) as f32 * 48.0))
            .collect();
        let mut bar = quad(1.0, 85.0);
        bar.bounds.size.width = 142.0.into();
        bar.content_mask.bounds = bar.bounds;
        grid.push(bar);
        for age in 1..=3 {
            let mut history = FrameDamage::default();
            for _ in 0..age {
                advance(&mut history, &[], target, age);
            }
            for _ in 0..age {
                let damage = redraw(&mut history, &grid, target, age);
                let parts = damage.separate_regions();
                assert!(parts.contains(&region(0, 84, 144, 108)), "{parts:?}");
                assert!(parts.iter().map(|r| r.area()).sum::<i64>() <= 33 * 12 * 12);
            }
            assert!(advance(&mut history, &grid, target, age).is_empty());
        }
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
        assert_eq!(damage.scratch.allocated_bytes(), 0);
        assert_eq!(advance(&mut damage, &quads, target, 1), whole);
    }

    #[test]
    fn empty_frames_release_oversized_batch_storage() {
        use crate::buffer_retention::{SHRINK_FRAMES, min_capacity_for};

        let mut scene = Scene::default();
        let limit = min_capacity_for::<PrimitiveBatch>();
        for _ in 0..=limit {
            scene.insert_primitive(quad(5., 5.));
            scene.insert_primitive(monochrome_sprite(5., 5.));
        }
        scene.finish();
        let mut damage = FrameDamage::default();
        damage.advance(&scene, &AtlasChanges::default(), TARGET, 1);
        assert!(damage.batches.capacity() > limit);
        for _ in 0..SHRINK_FRAMES {
            advance(&mut damage, &[], TARGET, 1);
        }
        assert_eq!(damage.batches.capacity(), 0);
    }

    #[test]
    fn frame_damage_reuses_and_shrinks_buffers_across_frames() {
        use crate::buffer_retention::SHRINK_FRAMES;

        let count = 5120usize;
        let large_target = FrameTarget {
            width: 4096,
            height: 4096,
            clear_color: [0.0, 0.0, 0.0, 1.0],
        };
        let scene_with = |order: &[usize]| {
            let mut scene = Scene::default();
            for &idx in order {
                let x = (idx % 64) as f32 * 10.0;
                let y = (idx / 64) as f32 * 10.0;
                let mut q = quad(x, y);
                q.background = crate::hsla((idx % 128) as f32 / 128.0, 0.5, 0.5, 1.0).into();
                scene.insert_primitive(q);
            }
            scene.finish();
            scene
        };
        let mut forward: Vec<usize> = (0..count).collect();
        // Repeat a few primitives so `next_chain` grows above MAX_IDLE_BUFFER_BYTES too.
        for i in (0..count).step_by(64) {
            forward[i] = 0;
        }
        let mut rotated = forward.clone();
        rotated.rotate_left(count / 4);
        let scene_a = scene_with(&forward);
        let scene_b = scene_with(&rotated);
        let atlas = AtlasChanges::default();
        let mut damage = FrameDamage::default();

        damage.advance(&scene_a, &atlas, large_target, 1);
        damage.advance(&scene_b, &atlas, large_target, 1);
        let peak_scratch_bytes = damage.scratch.allocated_bytes();
        let peak_painted_cap = damage.painted.capacity();
        assert!(damage.scratch.table_slots.capacity() >= count * 2);
        assert!(damage.scratch.next_chain.capacity() > 4096);
        assert!(damage.scratch.pairs.capacity() > 1024);
        assert!(damage.scratch.tails.capacity() > 2048);
        assert!(damage.scratch.previous.capacity() > 2048);

        let slots_ptr = damage.scratch.table_slots.as_ptr();
        let pairs_ptr = damage.scratch.pairs.as_ptr();
        let tails_ptr = damage.scratch.tails.as_ptr();
        let previous_ptr = damage.scratch.previous.as_ptr();
        let painted_ptrs = (
            damage.painted.as_ptr(),
            damage.scratch.next_painted.as_ptr(),
        );

        damage.advance(&scene_a, &atlas, large_target, 1);
        assert_eq!(damage.scratch.table_slots.as_ptr(), slots_ptr);
        assert_eq!(damage.scratch.pairs.as_ptr(), pairs_ptr);
        assert_eq!(damage.scratch.tails.as_ptr(), tails_ptr);
        assert_eq!(damage.scratch.previous.as_ptr(), previous_ptr);
        assert_eq!(damage.painted.as_ptr(), painted_ptrs.1);
        assert_eq!(damage.scratch.next_painted.as_ptr(), painted_ptrs.0);

        // First small frame switches `painted` down; the next idle frame keeps buffers warm;
        // SHRINK_FRAMES consecutive low-usage frames return the excess memory.
        let small = scene_with(&(0..8).collect::<Vec<_>>());
        damage.advance(&small, &atlas, large_target, 1);
        damage.advance(&small, &atlas, large_target, 1);
        assert_eq!(damage.painted.capacity(), peak_painted_cap);
        assert_eq!(damage.scratch.allocated_bytes(), peak_scratch_bytes);

        for _ in 1..SHRINK_FRAMES {
            damage.advance(&small, &atlas, large_target, 1);
        }
        assert!(damage.painted.capacity() < peak_painted_cap);
        assert!(damage.scratch.allocated_bytes() < peak_scratch_bytes);
        assert_eq!(damage.scratch.table_slots.capacity(), 0);
        assert_eq!(damage.scratch.next_chain.capacity(), 0);
        assert_eq!(damage.scratch.pairs.capacity(), 0);
        assert_eq!(damage.scratch.tails.capacity(), 0);
        assert_eq!(damage.scratch.previous.capacity(), 0);

        // Outside content also clears scratch buffers cleanly.
        let mut with_custom = Scene::default();
        with_custom.insert_primitive(PaintCustom {
            order: 0,
            bounds: quad(10.0, 10.0).bounds,
            content_mask: quad(10.0, 10.0).content_mask,
            reads_target: false,
            data: Rc::new(()),
        });
        with_custom.finish();
        damage.advance(&with_custom, &atlas, large_target, 1);
        assert_eq!(damage.painted.capacity(), 0);
        assert_eq!(damage.scratch.allocated_bytes(), 0);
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

    #[test]
    fn recycled_kept_groups_avoid_damage_and_keep_filter_caching_above_16_customs() {
        const GROUP_SHADER: crate::EffectShader = crate::EffectShader {
            label: "damage_kept_group",
            source: "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.); }
                     @fragment fn fs() -> @location(0) vec4f { return vec4f(1.); }",
            half_source: None,
        };
        let rect = |x: f32, y: f32, w: f32, h: f32| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(w), ScaledPixels(h)),
        };
        let make_kept = || {
            std::rc::Rc::new(crate::EffectImage {
                texture: crate::EffectTexture {
                    size: [64, 64],
                    format: crate::EffectFormat::Rgba8Unorm,
                    mip_levels: 1,
                },
                contents: crate::EffectContents::Kept,
            })
        };
        let push_group = |scene: &mut Scene,
                          area: Bounds<ScaledPixels>,
                          img: &std::rc::Rc<crate::EffectImage>,
                          alpha: f32| {
            let clip = ContentMask { bounds: area };
            let params: std::rc::Rc<[f32]> = std::rc::Rc::from([alpha, 0., 0., 0.]);
            scene.insert_primitive(PaintCustom::backdrop_effect(
                std::rc::Rc::new(crate::BackdropEffect {
                    bounds: area,
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader: GROUP_SHADER,
                        vertex: "vs",
                        fragment: "fs",
                        bindings: vec![
                            crate::EffectBinding::Frame,
                            crate::EffectBinding::Uniform(params.clone()),
                            crate::EffectBinding::Image(img.clone()),
                        ],
                        target: EffectTarget::Kept,
                        blend: crate::EffectBlend::Replace,
                        vertices: 0..3,
                        area: None,
                    }],
                }),
                clip,
            ));
            scene.insert_primitive(PaintCustom::backdrop_effect(
                std::rc::Rc::new(crate::BackdropEffect {
                    bounds: area,
                    textures: Vec::new(),
                    steps: vec![EffectStep::Draw {
                        shader: GROUP_SHADER,
                        vertex: "vs",
                        fragment: "fs",
                        bindings: vec![
                            crate::EffectBinding::Frame,
                            crate::EffectBinding::Uniform(params),
                            crate::EffectBinding::Image(img.clone()),
                        ],
                        target: EffectTarget::Frame,
                        blend: crate::EffectBlend::Replace,
                        vertices: 0..3,
                        area: Some(area),
                    }],
                }),
                clip,
            ));
        };

        let target = FrameTarget {
            width: 300,
            height: 200,
            clear_color: [0.; 4],
        };
        let build_scene =
            |images: &[std::rc::Rc<crate::EffectImage>], group0_alpha: f32, bg_shift: f32| {
                let mut scene = Scene::default();
                scene.insert_primitive(Quad {
                    bounds: rect(0., 0., 300., 200.),
                    content_mask: ContentMask {
                        bounds: rect(0., 0., 300., 200.),
                    },
                    ..Default::default()
                });
                scene.insert_primitive(Quad {
                    bounds: rect(200. + bg_shift, 10., 20., 20.),
                    content_mask: ContentMask {
                        bounds: rect(0., 0., 300., 200.),
                    },
                    ..Default::default()
                });
                for (i, img) in images.iter().enumerate() {
                    let x = (i % 4) as f32 * 40. + 4.;
                    let y = (i / 4) as f32 * 40. + 4.;
                    let alpha = if i == 0 { group0_alpha } else { 1.0 };
                    push_group(&mut scene, rect(x, y, 30., 30.), img, alpha);
                }
                for x in [0., 200.] {
                    let filter = test_effects::channel_rotation([x, 0., 64., 64.], [300, 200]);
                    scene.insert_primitive(PaintCustom::backdrop_effect(
                        std::rc::Rc::new(filter),
                        ContentMask {
                            bounds: rect(x, 0., 64., 64.),
                        },
                    ));
                }
                scene.finish();
                scene
            };

        let images_a: Vec<_> = (0..12).map(|_| make_kept()).collect();
        let mut images_swapped = images_a.clone();
        images_swapped.reverse();

        let mut history = FrameDamage::default();
        let mut pool = crate::EffectTexturePool::<crate::EffectTexture, u32>::default();
        let mut run_frame = |scene: &Scene| {
            let damage =
                history.advance_with_effects(scene, &AtlasChanges::default(), target, 1, &mut pool);
            pool.begin_frame(8);
            let mut hits = Vec::new();
            let mut next_tex = 1u32;
            for placed in scene.customs.iter().filter_map(PaintCustom::effect) {
                if placed.effect.filter_end().is_none() {
                    continue;
                }
                if pool.filtered(placed).is_some() {
                    hits.push(true);
                } else {
                    hits.push(false);
                    let tex = placed.effect.textures[0];
                    let id = pool.acquire(tex, || {}, || Ok::<_, ()>(next_tex)).unwrap();
                    next_tex += 1;
                    pool.save_filter(placed, &[id], PartialEq::eq);
                    pool.end_run();
                }
            }
            (damage, hits)
        };

        let first = build_scene(&images_a, 1.0, 0.0);
        assert!(first.has_cacheable_filters());
        let (_, hits_first) = run_frame(&first);
        assert_eq!(hits_first, vec![false, false]);

        let second = build_scene(&images_swapped, 1.0, 0.0);
        let (dmg_second, hits_second) = run_frame(&second);
        assert!(
            dmg_second.bounds.is_empty(),
            "swapped kept pointers must not cause damage"
        );
        assert_eq!(hits_second, vec![true, true]);

        let third = build_scene(&images_a, 0.5, 0.0);
        let (dmg_third, hits_third) = run_frame(&third);
        assert!(!dmg_third.bounds.is_empty());
        assert!(dmg_third.bounds.right < 100 && dmg_third.bounds.bottom < 100);
        assert_eq!(hits_third, vec![false, true]);

        let fourth = build_scene(&images_swapped, 0.5, 8.0);
        let (dmg_fourth, hits_fourth) = run_frame(&fourth);
        assert!(!dmg_fourth.bounds.is_empty());
        assert!(dmg_fourth.bounds.left >= 190);
        assert_eq!(hits_fourth, vec![true, false]);

        // Software also compares canonical image identities, but doesn't plan filters.
        let mut software = FrameDamage::default();
        let atlas = AtlasChanges::default();
        for (scene, changed) in [
            (&first, true),
            (&second, false),
            (&third, true),
            (&fourth, true),
        ] {
            let (normal, fine) = software.advance_for_scroll(scene, &atlas, target, 1);
            assert_eq!(!fine.unwrap_or(normal).bounds.is_empty(), changed);
            for image in &images_a {
                assert!(software.scratch.kept_images.get(image).is_none());
            }
        }

        let mut too_many_filters = Scene::default();
        for i in 0..=MAX_FILTERS_TO_SCAN {
            let x = (i as f32) * 8.;
            let filter = test_effects::channel_rotation([x, 0., 8., 8.], [300, 200]);
            too_many_filters.insert_primitive(PaintCustom::backdrop_effect(
                std::rc::Rc::new(filter),
                ContentMask {
                    bounds: rect(x, 0., 8., 8.),
                },
            ));
        }
        too_many_filters.finish();
        assert!(!too_many_filters.has_cacheable_filters());
    }

    #[test]
    fn primitive_keys_detect_polychrome_shadow_and_underline_field_changes() {
        let bounds = |x: f32, y: f32, w: f32, h: f32| {
            Bounds::new(
                point(ScaledPixels(x), ScaledPixels(y)),
                crate::size(ScaledPixels(w), ScaledPixels(h)),
            )
        };
        let base_tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 1,
                kind: crate::AtlasTextureKind::Polychrome,
            },
            tile_id: TileId(7),
            padding: 0,
            bounds: Bounds {
                origin: point(DevicePixels(4), DevicePixels(8)),
                size: crate::size(DevicePixels(32), DevicePixels(32)),
            },
        };
        let mask = ContentMask {
            bounds: bounds(0., 0., 100., 100.),
        };
        let poly = PolychromeSprite {
            order: 1,
            corner_curve: crate::CornerCurve::Circular,
            pad: 0,
            tile: base_tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds: bounds(10., 10., 32., 32.),
            content_mask: mask,
            corner_radii: Corners::all(ScaledPixels(4.)),
        };
        assert_eq!(
            polychrome_sprite_key(&poly),
            polychrome_sprite_key(&PolychromeSprite { order: 99, ..poly })
        );
        assert_ne!(
            polychrome_sprite_key(&poly),
            polychrome_sprite_key(&PolychromeSprite {
                opacity: 0.5,
                ..poly
            })
        );
        assert_ne!(
            polychrome_sprite_key(&poly),
            polychrome_sprite_key(&PolychromeSprite {
                grayscale: true.into(),
                ..poly
            })
        );
        assert_ne!(
            polychrome_sprite_key(&poly),
            polychrome_sprite_key(&PolychromeSprite { pad: 1, ..poly })
        );

        let shadow = Shadow {
            order: 1,
            blur_radius: ScaledPixels(8.),
            bounds: bounds(0., 0., 50., 50.),
            corner_radii: Corners::all(ScaledPixels(4.)),
            content_mask: mask,
            color: crate::black(),
            shape_bounds: bounds(4., 4., 42., 42.),
            shape_corner_radii: Corners::all(ScaledPixels(4.)),
            inset: false.into(),
            corner_curve: crate::CornerCurve::Circular,
            pad: 0,
        };
        assert_eq!(
            shadow_key(&shadow),
            shadow_key(&Shadow {
                order: 42,
                ..shadow
            })
        );
        assert_ne!(
            shadow_key(&shadow),
            shadow_key(&Shadow {
                blur_radius: ScaledPixels(12.),
                ..shadow
            })
        );
        assert_ne!(
            shadow_key(&shadow),
            shadow_key(&Shadow {
                inset: true.into(),
                ..shadow
            })
        );

        let underline = Underline {
            order: 1,
            wave_thickness: ScaledPixels(2.),
            bounds: bounds(10., 20., 40., 2.),
            content_mask: mask,
            color: crate::red(),
            thickness: ScaledPixels(2.),
            wavy: false.into(),
        };
        assert_eq!(
            underline_key(&underline),
            underline_key(&Underline {
                order: 7,
                ..underline
            })
        );
        assert_ne!(
            underline_key(&underline),
            underline_key(&Underline {
                wavy: true.into(),
                ..underline
            })
        );
    }

    #[test]
    fn damage_region_intersects_rejects_empty_and_touching_regions() {
        let outer = DamageRegion {
            left: 0,
            top: 0,
            right: 20,
            bottom: 20,
        };
        let empty_inside = DamageRegion {
            left: 10,
            top: 10,
            right: 10,
            bottom: 10,
        };
        let inverted_inside = DamageRegion {
            left: 12,
            top: 4,
            right: 8,
            bottom: 16,
        };
        let touching = DamageRegion {
            left: 20,
            top: 0,
            right: 30,
            bottom: 20,
        };
        let overlapping = DamageRegion {
            left: 19,
            top: 19,
            right: 30,
            bottom: 30,
        };
        assert!(!empty_inside.intersects(outer));
        assert!(!outer.intersects(empty_inside));
        assert!(!inverted_inside.intersects(outer));
        assert!(!touching.intersects(outer));
        assert!(overlapping.intersects(outer));
        assert!(outer.intersects(overlapping));
    }

    #[test]
    fn over_effects_fast_paths_match_cover_reads() {
        let rect = |x: f32, y: f32, w: f32, h: f32| {
            Bounds::new(
                point(ScaledPixels(x), ScaledPixels(y)),
                crate::size(ScaledPixels(w), ScaledPixels(h)),
            )
        };
        let size = [200, 200];
        let mut scene = Scene::default();
        let bridge = test_effects::channel_rotation([0., 0., 120., 120.], size);
        scene.insert_primitive(PaintCustom::backdrop_effect(
            std::rc::Rc::new(bridge),
            ContentMask {
                bounds: rect(0., 0., 120., 120.),
            },
        ));
        let gap_expander = test_effects::channel_rotation([40., 40., 140., 140.], size);
        scene.insert_primitive(PaintCustom::backdrop_effect(
            std::rc::Rc::new(gap_expander),
            ContentMask {
                bounds: rect(40., 40., 140., 140.),
            },
        ));
        scene.finish();

        assert!(
            Damage::default()
                .over_effects(&scene, size, true)
                .bounds
                .is_empty()
        );

        let mut full = Damage::default();
        full.add(DamageRegion {
            left: 0,
            top: 0,
            right: 200,
            bottom: 200,
        });
        assert_eq!(full.over_effects(&scene, size, false).bounds, full.bounds);
        assert_eq!(full.over_effects(&scene, size, true).bounds, full.bounds);

        let mut single = Damage::default();
        single.add(DamageRegion {
            left: 5,
            top: 5,
            right: 15,
            bottom: 15,
        });
        let single_sparse = single.over_effects(&scene, size, true);
        let single_dense = single.over_effects(&scene, size, false);
        let expected = DamageRegion {
            left: 0,
            top: 0,
            right: 180,
            bottom: 180,
        };
        assert_eq!(single_sparse.bounds, expected);
        assert_eq!(single_dense.bounds, expected);
        assert!(single_sparse.sparse_regions().is_none());

        let mut gap_scene = Scene::default();
        let gap_only = test_effects::channel_rotation([50., 50., 130., 130.], size);
        gap_scene.insert_primitive(PaintCustom::backdrop_effect(
            std::rc::Rc::new(gap_only),
            ContentMask {
                bounds: rect(50., 50., 130., 130.),
            },
        ));
        gap_scene.finish();

        let mut two_dense = Damage::default();
        two_dense.add(DamageRegion {
            left: 0,
            top: 0,
            right: 45,
            bottom: 90,
        });
        two_dense.add(DamageRegion {
            left: 55,
            top: 0,
            right: 100,
            bottom: 45,
        });
        let covered = two_dense.over_effects(&gap_scene, size, true);
        assert!(covered.sparse_regions().is_none());
        assert_eq!(
            covered.bounds,
            DamageRegion {
                left: 0,
                top: 0,
                right: 180,
                bottom: 180,
            }
        );
    }
}
