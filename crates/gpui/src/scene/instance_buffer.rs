//! Shared GPU instance-buffer sizing, scratch-vector retention, and flattened path helpers used by
//! the Metal, WGPU, and D3D11 renderers.

use crate::{
    DamageRect, MAX_DAMAGE_REGIONS, PaintedPath, PathCurve, PathPaint, PathTile,
    damage_intersects_clipped,
};
use anyhow::{Result, ensure};
use smallvec::SmallVec;
use std::ops::Range;

/// Starting byte capacity for a renderer's per-frame GPU instance buffer.
pub const INITIAL_INSTANCE_BUFFER_SIZE: usize = 64 * 1024;
/// Maximum byte capacity for a renderer's per-frame GPU instance buffer.
pub const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;
/// Consecutive low-usage frames required before shrinking an instance or scratch buffer.
pub const INSTANCE_BUFFER_SHRINK_FRAMES: u32 = 64;
/// CPU-side scratch allocations up to this byte size keep their capacity between frames.
pub const MAX_IDLE_SCRATCH_BYTES: usize = 64 * 1024;

const SHRINK_DIVISOR: usize = 4;

/// Sizing and low-usage retention state for a power-of-two GPU instance buffer (in bytes or
/// elements) clamped to `[min_capacity, max_capacity]`.
#[derive(Debug)]
pub struct InstanceBufferRetention {
    /// Minimum retained capacity when shrinking back from a spike.
    pub min_capacity: u64,
    /// Maximum capacity the buffer is allowed to grow to.
    pub max_capacity: u64,
    low_usage_frames: u32,
    peak_low_usage: u64,
}

impl InstanceBufferRetention {
    /// Creates retention state bounded by `[min_capacity, max_capacity]`.
    pub const fn new(min_capacity: u64, max_capacity: u64) -> Self {
        Self {
            min_capacity,
            max_capacity,
            low_usage_frames: 0,
            peak_low_usage: 0,
        }
    }

    /// Clears the low-usage streak and recorded peak after growth or reset.
    pub fn reset(&mut self) {
        self.low_usage_frames = 0;
        self.peak_low_usage = 0;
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
    /// capacity after [`INSTANCE_BUFFER_SHRINK_FRAMES`] frames at or below one quarter usage.
    pub fn shrink_power_of_two(&mut self, used: u64, capacity: u64) -> Option<u64> {
        if capacity <= self.min_capacity || used > capacity / SHRINK_DIVISOR as u64 {
            self.reset();
            return None;
        }
        self.peak_low_usage = self.peak_low_usage.max(used);
        self.low_usage_frames += 1;
        if self.low_usage_frames < INSTANCE_BUFFER_SHRINK_FRAMES {
            return None;
        }
        let target = self
            .peak_low_usage
            .saturating_mul(2)
            .checked_next_power_of_two()
            .unwrap_or(self.max_capacity)
            .clamp(self.min_capacity, self.max_capacity);
        self.reset();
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
    /// target capacities (`peak * 2`) after [`INSTANCE_BUFFER_SHRINK_FRAMES`] low-usage frames.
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
        if self.low_usage_frames < INSTANCE_BUFFER_SHRINK_FRAMES {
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

        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES + 2 {
            assert_eq!(retention.shrink_power_of_two(0, min), None);
        }
        assert_eq!(retention.shrink_power_of_two(100_000, cap), None);
        for _ in 1..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(1_000, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(1_000, cap), Some(256 * 1024));

        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(1, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(threshold + 1, cap), None);
        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(threshold, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(threshold, cap), Some(cap / 2));

        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
            assert_eq!(retention.shrink_power_of_two(0, cap), None);
        }
        assert_eq!(retention.shrink_power_of_two(0, cap), Some(min));

        let mut tight = InstanceBufferRetention::new(128 * 1024, max);
        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES {
            assert_eq!(tight.shrink_power_of_two(0, 100 * 1024), None);
        }
    }

    #[test]
    fn scratch_retention_respects_idle_threshold_and_peaks() {
        let mut retention = ScratchRetention::<2>::default();
        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES + 2 {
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
        for _ in 1..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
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
        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES - 1 {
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
        for _ in 0..INSTANCE_BUFFER_SHRINK_FRAMES {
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
}
