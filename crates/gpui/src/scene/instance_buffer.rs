//! Shared GPU instance-buffer sizing, scratch-vector retention, and flattened path helpers used by
//! the Metal, WGPU, and D3D11 renderers.

use crate::{
    BufferRetention, DamageRect, MAX_DAMAGE_REGIONS, MonochromeSprite, PaintedPath, PathCurve,
    PathPaint, PathTile, PolychromeSprite, Quad, SHRINK_FRAMES, Scene, Shadow, SubpixelSprite,
    Underline, buffer_retention::SHRINK_DIVISOR, damage_intersects_clipped,
};
use anyhow::{Result, ensure};
use smallvec::SmallVec;
use std::ops::Range;

/// Starting byte capacity for a renderer's per-frame GPU instance buffer.
pub const INITIAL_INSTANCE_BUFFER_SIZE: usize = 64 * 1024;
/// Maximum byte capacity for a renderer's per-frame GPU instance buffer.
pub const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;
/// CPU-side scratch allocations up to this byte size keep their capacity between frames.
pub const MAX_IDLE_SCRATCH_BYTES: usize = 64 * 1024;

/// Sizing and low-usage retention state for a power-of-two GPU instance buffer (in bytes or
/// elements) clamped to `[min_capacity, max_capacity]`.
#[derive(Debug)]
pub struct InstanceBufferRetention {
    /// Minimum retained capacity when shrinking back from a spike.
    pub min_capacity: u64,
    /// Maximum capacity the buffer is allowed to grow to.
    pub max_capacity: u64,
    retention: BufferRetention,
}

impl InstanceBufferRetention {
    /// Creates retention state bounded by `[min_capacity, max_capacity]`.
    pub fn new(min_capacity: u64, max_capacity: u64) -> Self {
        Self {
            min_capacity,
            max_capacity,
            retention: BufferRetention::default(),
        }
    }

    /// Clears the low-usage streak and recorded peak after growth or reset.
    pub fn reset(&mut self) {
        self.retention.reset();
    }

    /// Computes the next power-of-two capacity to fit `required` units, doubling `pool_capacity`
    /// and clamping to `max_capacity`, or errors if `required` exceeds the cap or cannot grow
    /// past `current_capacity`.
    pub fn grow_power_of_two(
        &self,
        pool_capacity: u64,
        current_capacity: u64,
        required: u64,
    ) -> Result<u64> {
        let next_pow2 = required
            .checked_next_power_of_two()
            .unwrap_or(self.max_capacity);
        let capacity = pool_capacity
            .saturating_mul(2)
            .max(next_pow2)
            .min(self.max_capacity);
        ensure!(
            capacity >= required,
            "instance data needs {required} units, above the maximum of {}",
            self.max_capacity
        );
        ensure!(
            capacity > current_capacity,
            "frame instance data exceeds the {}-unit maximum",
            self.max_capacity
        );
        Ok(capacity)
    }

    /// Records one frame using `used` of `capacity` units and returns a smaller power-of-two
    /// capacity after [`SHRINK_FRAMES`] frames at or below one quarter usage.
    pub fn shrink_power_of_two(&mut self, used: u64, capacity: u64) -> Option<u64> {
        let target = self.retention.shrink_target(
            usize::try_from(used).unwrap_or(usize::MAX),
            usize::try_from(capacity).unwrap_or(usize::MAX),
            usize::try_from(self.min_capacity).unwrap_or(usize::MAX),
        )? as u64;
        let target = target
            .checked_next_power_of_two()
            .unwrap_or(self.max_capacity)
            .clamp(self.min_capacity, self.max_capacity);
        (target < capacity).then_some(target)
    }
}

/// Tracks sustained low usage across `N` paired CPU-side scratch vectors so all shrink together to
/// twice their recent peak lengths once allocated bytes stay above [`MAX_IDLE_SCRATCH_BYTES`].
#[derive(Debug)]
pub struct ScratchRetention<const N: usize> {
    low_usage_frames: u32,
    peaks: [usize; N],
}

impl<const N: usize> Default for ScratchRetention<N> {
    fn default() -> Self {
        Self {
            low_usage_frames: 0,
            peaks: [0; N],
        }
    }
}

impl<const N: usize> ScratchRetention<N> {
    /// Records one frame's combined byte capacity/usage and per-vector lengths, returning shrink
    /// target capacities (`peak * 2`) after [`SHRINK_FRAMES`] low-usage frames.
    pub fn finish_frame(
        &mut self,
        allocated_bytes: usize,
        used_bytes: usize,
        counts: [usize; N],
    ) -> Option<[usize; N]> {
        if allocated_bytes <= MAX_IDLE_SCRATCH_BYTES
            || used_bytes > allocated_bytes / SHRINK_DIVISOR
        {
            self.low_usage_frames = 0;
            self.peaks = [0; N];
            return None;
        }
        for (peak, count) in self.peaks.iter_mut().zip(counts) {
            *peak = (*peak).max(count);
        }
        self.low_usage_frames += 1;
        if self.low_usage_frames < SHRINK_FRAMES {
            return None;
        }
        let targets = self.peaks.map(|peak| peak.saturating_mul(2));
        self.low_usage_frames = 0;
        self.peaks = [0; N];
        Some(targets)
    }
}

/// Reusable flattened GPU path buffers (`paints`, `curves`, `tiles`) shared across frames, with
/// automatic shrinking after sustained low usage.
#[derive(Default)]
pub struct PathScratch {
    /// Flattened per-path paint records for the current frame.
    pub paints: Vec<PathPaint>,
    /// Flattened curve records referenced by [`Self::tiles`].
    pub curves: Vec<PathCurve>,
    /// Flattened tile instances to draw for the current frame.
    pub tiles: Vec<PathTile>,
    retention: ScratchRetention<3>,
}

impl PathScratch {
    fn clear(&mut self) {
        self.paints.clear();
        self.curves.clear();
        self.tiles.clear();
    }

    fn bytes(paints: usize, curves: usize, tiles: usize) -> usize {
        paints
            .saturating_mul(size_of::<PathPaint>())
            .saturating_add(curves.saturating_mul(size_of::<PathCurve>()))
            .saturating_add(tiles.saturating_mul(size_of::<PathTile>()))
    }

    /// Flattens paths intersecting any of `regions`, or all paths when `regions` is empty.
    /// Returns a per-path upload mask when multiple regions are active.
    pub fn prepare(&mut self, paths: &[PaintedPath], regions: &[DamageRect]) -> Option<Vec<bool>> {
        self.clear();
        if paths.is_empty() {
            return None;
        }
        if regions.is_empty() {
            self.paints.reserve(paths.len());
            for path in paths {
                path.append_to(&mut self.paints, &mut self.curves, &mut self.tiles);
            }
            return None;
        }
        let mut shared = (regions.len() > 1).then(|| Vec::with_capacity(paths.len()));
        for path in paths {
            let visible = regions
                .iter()
                .any(|rect| rect.intersects_clipped(path.bounds(), path.content_mask()));
            if let Some(shared) = &mut shared {
                shared.push(visible);
            }
            if visible {
                path.append_to(&mut self.paints, &mut self.curves, &mut self.tiles);
            }
        }
        shared
    }

    /// Flattens paths visible under `scissors` (where `None` covers the full target), returning a
    /// per-path upload mask when multiple damage scissors are active.
    pub fn prepare_scissors(
        &mut self,
        paths: &[PaintedPath],
        scissors: &[Option<(u32, u32, u32, u32)>],
    ) -> Option<Vec<bool>> {
        if paths.is_empty() || scissors.is_empty() {
            self.clear();
            return None;
        }
        if matches!(scissors, [None]) {
            return self.prepare(paths, &[]);
        }
        let regions = scissors
            .iter()
            .flatten()
            .copied()
            .map(DamageRect::from_scissor)
            .collect::<SmallVec<[_; MAX_DAMAGE_REGIONS]>>();
        self.prepare(paths, &regions)
    }

    /// Total heap bytes currently reserved across `paints`, `curves`, and `tiles`.
    pub fn allocated_bytes(&self) -> usize {
        Self::bytes(
            self.paints.capacity(),
            self.curves.capacity(),
            self.tiles.capacity(),
        )
    }

    /// Records frame usage, clears the vectors, and shrinks them after sustained low usage.
    pub fn finish_frame(&mut self) {
        let allocated = self.allocated_bytes();
        let used = Self::bytes(self.paints.len(), self.curves.len(), self.tiles.len());
        let counts = [self.paints.len(), self.curves.len(), self.tiles.len()];
        self.clear();
        if let Some([paints, curves, tiles]) = self.retention.finish_frame(allocated, used, counts)
        {
            self.paints.shrink_to(paints);
            self.curves.shrink_to(curves);
            self.tiles.shrink_to(tiles);
        }
    }

    /// Releases all backing memory immediately when a surface or window goes idle.
    pub fn release(&mut self) {
        *self = Self::default();
    }
}

/// Calls `draw` for each contiguous range of uploaded path tiles in `paths` visible under `damage`,
/// returning the advanced tile cursor.
///
/// When `shared` is `Some`, `shared[i]` marks whether `paths[i]` was uploaded across a multi-pass
/// redraw: unuploaded paths occupy no tiles and do not split a run, whereas uploaded paths outside
/// `damage` advance the cursor and split the run.
pub fn for_each_visible_path_tile_run(
    paths: &[PaintedPath],
    tiles_start: usize,
    damage: Option<DamageRect>,
    shared: Option<&[bool]>,
    mut draw: impl FnMut(Range<usize>),
) -> usize {
    if damage.is_none() {
        let total: usize = paths.iter().map(PaintedPath::tile_count).sum();
        if total > 0 {
            draw(tiles_start..tiles_start + total);
        }
        return tiles_start + total;
    }
    let mut cursor = tiles_start;
    let mut run_start: Option<usize> = None;
    for (index, path) in paths.iter().enumerate() {
        let count = path.tile_count();
        if count == 0 {
            continue;
        }
        if damage_intersects_clipped(damage, path.bounds(), path.content_mask()) {
            run_start.get_or_insert(cursor);
        } else if !shared.is_some_and(|uploaded| uploaded[index]) {
            continue;
        } else if let Some(start) = run_start.take() {
            draw(start..cursor);
        }
        cursor += count;
    }
    if let Some(start) = run_start {
        draw(start..cursor);
    }
    cursor
}

#[derive(Clone, Copy)]
struct InstanceBlock {
    before: usize,
    mask: u64,
}

/// Bitmask-indexed partial-redraw compaction for a single primitive array.
pub struct CompactedInstances<T> {
    items: Vec<T>,
    blocks: Vec<InstanceBlock>,
    first: Range<usize>,
    tail_start: usize,
    retention: ScratchRetention<2>,
}

impl<T> Default for CompactedInstances<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            blocks: Vec::new(),
            first: 0..0,
            tail_start: 0,
            retention: ScratchRetention::default(),
        }
    }
}

impl<T: Copy> CompactedInstances<T> {
    const BLOCK_SIZE: usize = u64::BITS as usize;

    /// Selects elements of `source` visible in any of `regions`.
    pub fn prepare(
        &mut self,
        source: &[T],
        regions: &[DamageRect],
        mut visible: impl FnMut(&T, DamageRect) -> bool,
    ) {
        self.items.clear();
        self.blocks.clear();
        self.first = 0..0;
        self.tail_start = 0;
        match regions {
            [] => {}
            &[region] => self.collect_visible(source, |item| visible(item, region)),
            _ => self.collect_visible(source, |item| {
                regions.iter().any(|&region| visible(item, region))
            }),
        }
    }

    fn collect_visible(&mut self, source: &[T], mut visible: impl FnMut(&T) -> bool) {
        let mut run = 0..0;
        for (index, item) in source.iter().enumerate() {
            if !visible(item) {
                continue;
            }
            if index != run.end {
                if !run.is_empty() {
                    self.items.extend_from_slice(&source[run.clone()]);
                    self.items.push(*item);
                    self.tail_start = index + 1;
                    self.collect_tail(&source[self.tail_start..], visible);
                    break;
                }
                run.start = index;
            }
            run.end = index + 1;
        }
        self.first = run;
    }

    fn collect_tail(&mut self, source: &[T], mut visible: impl FnMut(&T) -> bool) {
        for (index, group) in source.chunks(Self::BLOCK_SIZE).enumerate() {
            let before = self.items.len();
            let mut mask = 0;
            for (bit, item) in group.iter().enumerate() {
                if visible(item) {
                    mask |= 1_u64 << bit;
                    self.items.push(*item);
                }
            }
            if mask != 0 {
                self.blocks.resize(index, InstanceBlock { before, mask: 0 });
                self.blocks.push(InstanceBlock { before, mask });
            }
        }
    }

    /// Updates low-usage retention state and shrinks backing vectors after [`SHRINK_FRAMES`]
    /// low-usage frames, clearing first when `active` is `false`.
    pub fn finish_frame(&mut self, active: bool) {
        if !active {
            self.items.clear();
            self.blocks.clear();
        }
        let allocated = self.items.capacity() * size_of::<T>()
            + self.blocks.capacity() * size_of::<InstanceBlock>();
        let used =
            self.items.len() * size_of::<T>() + self.blocks.len() * size_of::<InstanceBlock>();
        if let Some([items, blocks]) =
            self.retention
                .finish_frame(allocated, used, [self.items.len(), self.blocks.len()])
        {
            self.items.shrink_to(items);
            self.blocks.shrink_to(blocks);
        }
    }

    /// Returns the compacted slice or the borrowed contiguous subslice of `source`.
    pub fn items_or<'a>(&'a self, source: &'a [T]) -> &'a [T] {
        if self.items.is_empty() {
            &source[self.first.clone()]
        } else {
            &self.items
        }
    }

    /// Maps an original `source` index `range` into the compacted slice from [`Self::items_or`].
    pub fn compact_range(&self, range: Range<usize>) -> Range<usize> {
        let offset = |index: usize| {
            if self.items.is_empty() || index < self.tail_start {
                return index.saturating_sub(self.first.start).min(self.first.len());
            }
            let index = index - self.tail_start;
            let Some(block) = self.blocks.get(index / Self::BLOCK_SIZE) else {
                return self.items.len();
            };
            let bit = index % Self::BLOCK_SIZE;
            match block.mask {
                0 => block.before,
                u64::MAX => block.before + bit,
                mask => block.before + (mask & ((1_u64 << bit) - 1)).count_ones() as usize,
            }
        };
        offset(range.start)..offset(range.end)
    }

    /// Maps `range` through [`Self::compact_range`] when `active`, or returns `range` unchanged.
    pub fn range_if(&self, active: bool, range: Range<usize>) -> Range<usize> {
        if active {
            self.compact_range(range)
        } else {
            range
        }
    }

    /// Returns the uploaded slice and mapped `range` for compacted (`active`) or full-scene draws.
    pub fn slice_and_range<'a>(
        &'a self,
        active: bool,
        source: &'a [T],
        range: Range<usize>,
    ) -> (&'a [T], Range<usize>) {
        if active {
            (self.items_or(source), self.compact_range(range))
        } else {
            (source, range)
        }
    }

    /// Returns `(items_capacity, blocks_capacity)` for memory diagnostics and tests.
    pub fn capacities(&self) -> (usize, usize) {
        (self.items.capacity(), self.blocks.capacity())
    }
}

/// Borrowed slices of every GPU primitive array for one frame upload.
pub struct InstanceSlices<'a> {
    /// Quads to upload (full, trimmed starting at `quad_base`, or compacted).
    pub quads: &'a [Quad],
    /// Starting source index of `quads[0]` when trimmed rather than compacted.
    pub quad_base: usize,
    /// Shadows to upload.
    pub shadows: &'a [Shadow],
    /// Underlines to upload.
    pub underlines: &'a [Underline],
    /// Monochrome sprites to upload.
    pub monochrome_sprites: &'a [MonochromeSprite],
    /// Subpixel sprites to upload.
    pub subpixel_sprites: &'a [SubpixelSprite],
    /// Polychrome sprites to upload.
    pub polychrome_sprites: &'a [PolychromeSprite],
}

impl<'a> InstanceSlices<'a> {
    /// Borrows all primitive slices directly from `scene`.
    pub fn from_scene(scene: &'a Scene) -> Self {
        Self {
            quads: &scene.quads,
            quad_base: 0,
            shadows: &scene.shadows,
            underlines: &scene.underlines,
            monochrome_sprites: &scene.monochrome_sprites,
            subpixel_sprites: &scene.subpixel_sprites,
            polychrome_sprites: &scene.polychrome_sprites,
        }
    }
}

/// Reusable partial-redraw compaction buffers for a scene's primitive arrays.
#[derive(Default)]
pub struct InstanceScratch {
    /// Whether the current frame uses compacted partial-redraw buffers.
    pub active: bool,
    compacted_quads: bool,
    quad_range: Range<usize>,
    /// Compacted quads (when prepared with `compact_quads = true`).
    pub quads: CompactedInstances<Quad>,
    /// Compacted shadows.
    pub shadows: CompactedInstances<Shadow>,
    /// Compacted underlines.
    pub underlines: CompactedInstances<Underline>,
    /// Compacted monochrome sprites.
    pub monochrome_sprites: CompactedInstances<MonochromeSprite>,
    /// Compacted subpixel sprites.
    pub subpixel_sprites: CompactedInstances<SubpixelSprite>,
    /// Compacted polychrome sprites.
    pub polychrome_sprites: CompactedInstances<PolychromeSprite>,
}

impl InstanceScratch {
    /// Compacts visible primitives for `regions`. When `compact_quads` is `true`, quads are
    /// compacted like other primitives; otherwise single-region draws trim quads to their outer
    /// visible span.
    pub fn prepare(&mut self, scene: &Scene, regions: &[DamageRect], compact_quads: bool) {
        self.active = true;
        self.compacted_quads = compact_quads;
        if compact_quads {
            self.quads.prepare(&scene.quads, regions, |quad, region| {
                region.intersects_clipped(quad.bounds, &quad.content_mask)
            });
        } else {
            self.quad_range = match regions {
                [region] => {
                    let mut visible = scene.quads.iter().enumerate().filter(|(_, quad)| {
                        region.intersects_clipped(quad.bounds, &quad.content_mask)
                    });
                    match visible.next() {
                        Some((first, _)) => {
                            let last = visible.next_back().map_or(first, |(index, _)| index);
                            first..last + 1
                        }
                        None => 0..0,
                    }
                }
                _ => 0..scene.quads.len(),
            };
        }
        self.shadows
            .prepare(&scene.shadows, regions, |shadow, region| {
                region.intersects_clipped(shadow.bounds, &shadow.content_mask)
            });
        self.underlines
            .prepare(&scene.underlines, regions, |underline, region| {
                region.intersects_clipped(underline.bounds, &underline.content_mask)
            });
        self.monochrome_sprites
            .prepare(&scene.monochrome_sprites, regions, |sprite, region| {
                region.intersects_clipped(
                    sprite.transformation.transform_bounds(sprite.bounds),
                    &sprite.content_mask,
                )
            });
        self.subpixel_sprites
            .prepare(&scene.subpixel_sprites, regions, |sprite, region| {
                region.intersects_clipped(
                    sprite.transformation.transform_bounds(sprite.bounds),
                    &sprite.content_mask,
                )
            });
        self.polychrome_sprites
            .prepare(&scene.polychrome_sprites, regions, |sprite, region| {
                region.intersects_clipped(sprite.bounds, &sprite.content_mask)
            });
    }

    /// Marks the current frame as an uncompacted full-scene draw.
    pub fn deactivate(&mut self) {
        self.active = false;
        self.compacted_quads = false;
    }

    /// Returns the primitive slices to upload for `scene`.
    pub fn slices<'a>(&'a self, scene: &'a Scene) -> InstanceSlices<'a> {
        if !self.active {
            return InstanceSlices::from_scene(scene);
        }
        let (quads, quad_base) = if self.compacted_quads {
            (self.quads.items_or(&scene.quads), 0)
        } else {
            (&scene.quads[self.quad_range.clone()], self.quad_range.start)
        };
        InstanceSlices {
            quads,
            quad_base,
            shadows: self.shadows.items_or(&scene.shadows),
            underlines: self.underlines.items_or(&scene.underlines),
            monochrome_sprites: self.monochrome_sprites.items_or(&scene.monochrome_sprites),
            subpixel_sprites: self.subpixel_sprites.items_or(&scene.subpixel_sprites),
            polychrome_sprites: self.polychrome_sprites.items_or(&scene.polychrome_sprites),
        }
    }

    /// Maps a quad batch `range` when quads were compacted, or returns `range` unchanged.
    pub fn compact_quad_range(&self, range: Range<usize>) -> Range<usize> {
        self.quads
            .range_if(self.active && self.compacted_quads, range)
    }

    /// Updates low-usage retention state across all primitive scratch buffers.
    pub fn finish_frame(&mut self) {
        self.quads.finish_frame(self.active && self.compacted_quads);
        self.shadows.finish_frame(self.active);
        self.underlines.finish_frame(self.active);
        self.monochrome_sprites.finish_frame(self.active);
        self.subpixel_sprites.finish_frame(self.active);
        self.polychrome_sprites.finish_frame(self.active);
    }

    /// Releases all backing scratch allocations immediately.
    pub fn release(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Bounds, ContentMask, PathBuilder, Pixels, Scene, can_use_depth16, point, px,
        quad_depth_scale, size,
    };

    fn test_path(x: f32, width: f32, mask: Bounds<Pixels>) -> PaintedPath {
        let mut builder = PathBuilder::fill();
        builder.move_to(point(px(x), px(0.)));
        builder.line_to(point(px(x + width), px(0.)));
        builder.line_to(point(px(x + width * 0.5), px(20.)));
        builder.close();
        PaintedPath::new(
            builder.build().unwrap(),
            1.0,
            ContentMask { bounds: mask },
            crate::blue().into(),
        )
    }

    #[test]
    fn instance_buffer_retention_grows_clamps_and_rejects_overflow() {
        let max = MAX_INSTANCE_BUFFER_SIZE as u64;
        let retention = InstanceBufferRetention::new(INITIAL_INSTANCE_BUFFER_SIZE as u64, max);
        assert_eq!(
            retention
                .grow_power_of_two(64 * 1024, 64 * 1024, 70 * 1024)
                .unwrap(),
            128 * 1024
        );
        assert_eq!(
            retention
                .grow_power_of_two(64 * 1024, 64 * 1024, 300 * 1024)
                .unwrap(),
            512 * 1024
        );
        assert_eq!(
            retention
                .grow_power_of_two(max, 64 * 1024, 128 * 1024)
                .unwrap(),
            max
        );
        assert!(
            retention
                .grow_power_of_two(64 * 1024, 64 * 1024, max + 1)
                .is_err()
        );
        assert!(
            retention
                .grow_power_of_two(64 * 1024, 64 * 1024, u64::MAX)
                .is_err()
        );
        assert!(retention.grow_power_of_two(max, max, 128 * 1024).is_err());
    }

    #[test]
    fn instance_buffer_retention_shrinks_after_sustained_low_usage_and_resets_on_spike() {
        let (min, cap, max) = (64 * 1024, 1024 * 1024, MAX_INSTANCE_BUFFER_SIZE as u64);
        let mut retention = InstanceBufferRetention::new(min, max);
        let threshold = cap / SHRINK_DIVISOR as u64;

        for _ in 0..SHRINK_FRAMES + 2 {
            assert_eq!(retention.shrink_power_of_two(0, min), None);
        }
        assert_eq!(retention.shrink_power_of_two(100_000, cap), None);
        for _ in 1..SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(1_000, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(1_000, cap), Some(256 * 1024));

        for _ in 0..SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(1, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(threshold + 1, cap), None);
        for _ in 0..SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(threshold, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(threshold, cap), Some(cap / 2));

        for _ in 0..SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(0, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(0, cap), Some(min));

        let mut tight = InstanceBufferRetention::new(128 * 1024, max);
        for _ in 0..SHRINK_FRAMES {
            assert_eq!(tight.shrink_power_of_two(0, 100 * 1024), None);
        }
    }

    #[test]
    fn scratch_retention_respects_idle_threshold_and_peaks() {
        let mut retention = ScratchRetention::<2>::default();
        for _ in 0..SHRINK_FRAMES + 2 {
            assert_eq!(
                retention.finish_frame(MAX_IDLE_SCRATCH_BYTES, 0, [0, 0]),
                None
            );
        }

        let alloc = MAX_IDLE_SCRATCH_BYTES + 1;
        let threshold = alloc / SHRINK_DIVISOR;
        assert_eq!(retention.finish_frame(alloc, threshold, [30, 5]), None);
        assert_eq!(
            retention.finish_frame(alloc, threshold + 1, [999, 999]),
            None
        );
        assert_eq!(retention.finish_frame(alloc, 100, [12, 3]), None);
        for _ in 1..SHRINK_FRAMES - 1 {
            assert_eq!(retention.finish_frame(alloc, 0, [2, 1]), None);
        }
        assert_eq!(retention.finish_frame(alloc, 0, [4, 7]), Some([24, 14]));
    }

    #[test]
    fn path_scratch_filters_damage_scissors_and_shrinks_when_idle() {
        let mask = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(200.), px(64.)),
        };
        let paths = [
            test_path(0., 20., mask),
            test_path(60., 20., mask),
            test_path(120., 20., mask),
        ];

        let mut scratch = PathScratch::default();
        assert_eq!(
            scratch.prepare(&paths, &[DamageRect::from_scissor((55, 0, 30, 30))]),
            None
        );
        assert_eq!(scratch.paints.len(), 1);
        assert_eq!(scratch.tiles.len(), paths[1].tile_count());

        let shared =
            scratch.prepare_scissors(&paths, &[Some((0, 0, 25, 30)), Some((115, 0, 30, 30))]);
        assert_eq!(shared, Some(vec![true, false, true]));
        assert_eq!(scratch.paints.len(), 2);
        assert_eq!(
            scratch.tiles.len(),
            paths[0].tile_count() + paths[2].tile_count()
        );

        assert_eq!(scratch.prepare_scissors(&paths, &[]), None);
        assert!(scratch.paints.is_empty());
        assert_eq!(scratch.prepare_scissors(&paths, &[None]), None);
        assert_eq!(scratch.paints.len(), 3);

        let initial_used = PathScratch::bytes(
            scratch.paints.len(),
            scratch.curves.len(),
            scratch.tiles.len(),
        );
        scratch
            .tiles
            .reserve((MAX_IDLE_SCRATCH_BYTES / size_of::<PathTile>()) + 64);
        assert!(scratch.allocated_bytes() > MAX_IDLE_SCRATCH_BYTES);
        for _ in 0..SHRINK_FRAMES - 1 {
            scratch.finish_frame();
            assert!(scratch.allocated_bytes() > MAX_IDLE_SCRATCH_BYTES);
        }
        // Frame 1 carried `paths`, so the first shrink keeps `2 * peak` elements.
        scratch.finish_frame();
        assert!(scratch.allocated_bytes() > 0);
        assert!(
            scratch.allocated_bytes() <= initial_used.saturating_mul(2) + size_of::<PathTile>() * 4
        );

        // A second idle window with empty frames shrinks all the way back to zero.
        scratch
            .tiles
            .reserve((MAX_IDLE_SCRATCH_BYTES / size_of::<PathTile>()) + 64);
        for _ in 0..SHRINK_FRAMES {
            scratch.finish_frame();
        }
        assert_eq!(scratch.allocated_bytes(), 0);

        scratch.prepare(&paths, &[]);
        assert!(scratch.allocated_bytes() > 0);
        scratch.release();
        assert_eq!(scratch.allocated_bytes(), 0);
    }

    #[test]
    fn visible_path_tile_runs_handle_full_single_and_shared_multi_scissor() {
        let mask = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(200.), px(64.)),
        };
        let paths = [
            test_path(0., 20., mask),
            test_path(60., 20., mask),
            test_path(120., 20., mask),
        ];
        let [c0, c1, c2] = paths.each_ref().map(PaintedPath::tile_count);
        assert!(c0 > 0 && c1 > 0 && c2 > 0);

        let mut runs = Vec::new();
        let end = for_each_visible_path_tile_run(&paths, 10, None, None, |r| runs.push(r));
        assert_eq!(runs, vec![10..10 + c0 + c1 + c2]);
        assert_eq!(end, 10 + c0 + c1 + c2);

        runs.clear();
        let right = DamageRect::from_scissor((115, 0, 30, 30));
        let end = for_each_visible_path_tile_run(&paths, 4, Some(right), None, |r| runs.push(r));
        assert_eq!(runs, vec![4..4 + c2]);
        assert_eq!(end, 4 + c2);

        runs.clear();
        let end = for_each_visible_path_tile_run(
            &paths,
            0,
            Some(right),
            Some(&[true, false, true]),
            |r| runs.push(r),
        );
        assert_eq!(runs, vec![c0..c0 + c2]);
        assert_eq!(end, c0 + c2);

        runs.clear();
        let outer = DamageRect::from_scissor((0, 0, 25, 30));
        let split = [
            test_path(0., 20., mask),
            test_path(120., 20., mask),
            test_path(10., 20., mask),
        ];
        let [m0, m1, m2] = split.each_ref().map(PaintedPath::tile_count);
        let end = for_each_visible_path_tile_run(
            &split,
            5,
            Some(outer),
            Some(&[true, true, true]),
            |r| runs.push(r),
        );
        assert_eq!(runs, vec![5..5 + m0, 5 + m0 + m1..5 + m0 + m1 + m2]);
        assert_eq!(end, 5 + m0 + m1 + m2);
    }

    #[test]
    fn depth16_and_scene_summary_match_invariants() {
        assert!(can_use_depth16(quad_depth_scale(0)));
        assert!(can_use_depth16(quad_depth_scale(32_767)));
        assert!(!can_use_depth16(quad_depth_scale(32_768)));
        assert_eq!(
            Scene::default().summary(),
            "0 paths, 0 shadows, 0 quads, 0 underlines, 0 mono, 0 subpixel, 0 poly, 0 surfaces"
        );
    }

    #[test]
    fn compacted_instances_borrows_contiguous_and_tracks_block_boundaries() {
        let source: Vec<usize> = (0..260).collect();
        let left = DamageRect::from_scissor((0, 0, 8, 8));
        let right = DamageRect::from_scissor((20, 0, 8, 8));
        let mut compacted = CompactedInstances::default();

        // Single contiguous run borrows from `source` with zero heap allocations.
        compacted.prepare(&source, &[left], |&i, _| (10..20).contains(&i));
        let slice = compacted.items_or(&source);
        assert!(std::ptr::eq(slice, &source[10..20]));
        assert_eq!(compacted.capacities(), (0, 0));
        assert_eq!(compacted.compact_range(0..10), 0..0);
        assert_eq!(compacted.compact_range(5..15), 0..5);
        assert_eq!(compacted.compact_range(15..30), 5..10);
        assert_eq!(compacted.range_if(false, 5..15), 5..15);
        assert_eq!(compacted.range_if(true, 5..15), 0..5);
        assert_eq!(
            compacted.slice_and_range(false, &source, 5..15).0.len(),
            260
        );
        assert_eq!(
            compacted.slice_and_range(true, &source, 5..15),
            (&source[10..20], 0..5)
        );

        // Disjoint runs across multiple 64-item blocks (including full all-ones and empty blocks).
        let is_vis = |&i: &usize, region: DamageRect| {
            if region == left {
                matches!(i, 0 | 2 | 130..=193 | 257)
            } else {
                matches!(i, 2 | 258 | 259)
            }
        };
        compacted.prepare(&source, &[left, right], is_vis);
        let expected: Vec<usize> = source
            .iter()
            .copied()
            .filter(|i| is_vis(i, left) || is_vis(i, right))
            .collect();
        assert_eq!(compacted.items_or(&source), expected);
        for end in [0, 1, 2, 3, 64, 130, 160, 194, 256, 258, 260] {
            for start in [0, 1, 2, 65, 130, 194, 257] {
                if start <= end {
                    let before = |x| expected.partition_point(|v| *v < x);
                    assert_eq!(
                        compacted.compact_range(start..end),
                        before(start)..before(end)
                    );
                }
            }
        }

        // Empty region list selects nothing.
        compacted.prepare(&source, &[], |_, _| unreachable!());
        assert!(compacted.items_or(&source).is_empty());
        assert_eq!(compacted.compact_range(0..source.len()), 0..0);
    }

    #[test]
    fn instance_scratch_handles_trimmed_compacted_and_shrinking_frames() {
        let full_mask = ContentMask {
            bounds: Bounds {
                origin: point(0.0.into(), 0.0.into()),
                size: size(1000.0.into(), 1000.0.into()),
            },
        };
        let clipped_mask = ContentMask {
            bounds: Bounds {
                origin: point(300.0.into(), 0.0.into()),
                size: size(100.0.into(), 100.0.into()),
            },
        };
        let rect = |x: f32| Bounds {
            origin: point(x.into(), 0.0.into()),
            size: size(8.0.into(), 8.0.into()),
        };
        let shift_left = crate::TransformationMatrix {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [-495.0, 0.0],
        };
        let mut scene = Scene::default();
        for i in 0..4096 {
            let x = if i % 2 == 0 { 2.0 } else { 400.0 };
            scene.quads.push(Quad {
                bounds: rect(x),
                content_mask: full_mask,
                ..Default::default()
            });
        }
        let make_shadow = |x: f32, content_mask| Shadow {
            order: 0,
            blur_radius: 0.0.into(),
            bounds: rect(x),
            corner_radii: Default::default(),
            content_mask,
            color: Default::default(),
            shape_bounds: rect(x),
            shape_corner_radii: Default::default(),
            inset: false.into(),
            corner_curve: Default::default(),
            pad: 0,
        };
        let make_underline = |x: f32| Underline {
            order: 0,
            wave_thickness: 1.0.into(),
            bounds: rect(x),
            content_mask: full_mask,
            color: Default::default(),
            thickness: 1.0.into(),
            wavy: false.into(),
        };
        let tile = crate::AtlasTile {
            texture_id: crate::AtlasTextureId {
                index: 0,
                kind: crate::AtlasTextureKind::Monochrome,
            },
            tile_id: crate::TileId(0),
            padding: 0,
            bounds: Bounds::default(),
        };
        let make_mono = |transformation| MonochromeSprite {
            order: 0,
            animation: Default::default(),
            tile,
            bounds: rect(500.0),
            content_mask: full_mask,
            color: Default::default(),
            transformation,
        };
        let make_subpixel = |transformation| SubpixelSprite {
            order: 0,
            pad: 0,
            tile,
            bounds: rect(500.0),
            content_mask: full_mask,
            color: Default::default(),
            transformation,
        };
        let make_poly = |x: f32| PolychromeSprite {
            order: 0,
            corner_curve: Default::default(),
            pad: 0,
            tile,
            grayscale: false.into(),
            opacity: 1.0,
            bounds: rect(x),
            content_mask: full_mask,
            corner_radii: Default::default(),
        };
        scene
            .shadows
            .extend([make_shadow(2.0, full_mask), make_shadow(2.0, clipped_mask)]);
        scene
            .underlines
            .extend([make_underline(400.0), make_underline(2.0)]);
        scene.monochrome_sprites.extend([
            make_mono(shift_left),
            make_mono(crate::TransformationMatrix::unit()),
        ]);
        scene.subpixel_sprites.extend([
            make_subpixel(shift_left),
            make_subpixel(crate::TransformationMatrix::unit()),
        ]);
        scene
            .polychrome_sprites
            .extend([make_poly(400.0), make_poly(2.0)]);

        let left = DamageRect::from_scissor((0, 0, 20, 20));
        let right = DamageRect::from_scissor((390, 0, 20, 20));
        let empty = DamageRect::from_scissor((800, 0, 20, 20));

        // Trimmed-quads mode: single region trims outer visible span (including non-zero quad_base
        // and empty span), multi-region keeps all quads, and all 5 non-quad kinds filter accurately.
        let mut scratch = InstanceScratch::default();
        scratch.prepare(&scene, &[left], false);
        assert!(scratch.active);
        let slices = scratch.slices(&scene);
        assert_eq!(slices.quad_base, 0);
        assert_eq!(slices.quads.len(), 4095);
        assert_eq!(slices.shadows.len(), 1);
        assert_eq!(slices.underlines.len(), 1);
        assert_eq!(slices.monochrome_sprites.len(), 1);
        assert_eq!(slices.subpixel_sprites.len(), 1);
        assert_eq!(slices.polychrome_sprites.len(), 1);
        assert_eq!(scratch.compact_quad_range(10..20), 10..20);

        scratch.prepare(&scene, &[right], false);
        let slices = scratch.slices(&scene);
        assert_eq!(slices.quad_base, 1);
        assert_eq!(slices.quads.len(), 4095);

        scratch.prepare(&scene, &[empty], false);
        let slices = scratch.slices(&scene);
        assert_eq!(slices.quad_base, 0);
        assert!(slices.quads.is_empty());

        scratch.prepare(&scene, &[left, right], false);
        assert_eq!(scratch.slices(&scene).quads.len(), 4096);

        // Compacted-quads mode drops invisible quads and remaps ranges.
        scratch.prepare(&scene, &[left], true);
        let slices = scratch.slices(&scene);
        assert_eq!(slices.quad_base, 0);
        assert_eq!(slices.quads.len(), 2048);
        assert_eq!(slices.subpixel_sprites.len(), 1);
        assert_eq!(scratch.compact_quad_range(0..10), 0..5);
        let peak = scratch.quads.capacities();
        assert!(peak.0 >= 2048 && peak.1 > 0);

        // Deactivating restores full slices and releases scratch after `SHRINK_FRAMES`.
        scratch.deactivate();
        assert!(!scratch.active);
        assert_eq!(scratch.slices(&scene).quads.len(), 4096);
        assert_eq!(scratch.compact_quad_range(0..10), 0..10);
        for _ in 1..SHRINK_FRAMES {
            scratch.finish_frame();
        }
        assert_eq!(scratch.quads.capacities(), peak);
        scratch.finish_frame();
        assert_eq!(scratch.quads.capacities(), (0, 0));

        // Explicit `release` frees retained capacity immediately.
        scratch.prepare(&scene, &[left], true);
        assert!(scratch.quads.capacities().0 >= 2048);
        scratch.release();
        assert!(!scratch.active);
        assert_eq!(scratch.quads.capacities(), (0, 0));
    }
}
