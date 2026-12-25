use super::{BufferRetention, FrameRecords, RecordedHitbox, min_capacity_for, shrink_vec};
use crate::{HitboxBehavior, HitboxId, Pixels, Point};
use gpui_util::collections::{FxBuildHasher, FxHashMap};
use smallvec::SmallVec;
use std::{collections::hash_map::Entry, mem, ops::ControlFlow};

/// Up to this many blocking hitboxes, scanning the flat rank-sorted list beats a BVH.
pub(super) const LINEAR_BLOCKER_LIMIT: usize = 32;
const BVH_LEAF_SIZE: usize = 8;
const DUPLICATE_OR_OVERFLOW_RANK: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq)]
struct EffectiveRect {
    min_x: Pixels,
    min_y: Pixels,
    max_x: Pixels,
    max_y: Pixels,
}

impl EffectiveRect {
    const EMPTY_PLACEHOLDER: Self = Self {
        min_x: Pixels::ZERO,
        min_y: Pixels::ZERO,
        max_x: Pixels::ZERO,
        max_y: Pixels::ZERO,
    };

    /// Intersects `hitbox.clip` and `hitbox.bounds` into a single half-open `[min, max)` rect
    /// using [`Pixels`]'s total order, matching [`RecordedHitbox::contains`] for every `Pixels`
    /// bit pattern (including NaN and infinities). Returns `None` when empty.
    #[inline]
    fn from_recorded_hitbox(hitbox: &RecordedHitbox) -> Option<Self> {
        let min_x = hitbox.clip.min.x.max(hitbox.bounds.origin.x);
        let min_y = hitbox.clip.min.y.max(hitbox.bounds.origin.y);
        let max_x = hitbox
            .clip
            .max
            .x
            .min(hitbox.bounds.origin.x + hitbox.bounds.size.width);
        let max_y = hitbox
            .clip
            .max
            .y
            .min(hitbox.bounds.origin.y + hitbox.bounds.size.height);

        (min_x < max_x && min_y < max_y).then_some(Self {
            min_x,
            min_y,
            max_x,
            max_y,
        })
    }

    #[inline]
    fn has_nan(self) -> bool {
        self.min_x.0.is_nan()
            || self.min_y.0.is_nan()
            || self.max_x.0.is_nan()
            || self.max_y.0.is_nan()
    }

    /// When `TOTAL_ORDER` is `false`, all four rect edges must be non-NaN; in that case
    /// raw IEEE-754 comparisons match [`Pixels`]'s total order for every `position` bit
    /// pattern (including `+NaN` and `-NaN`).
    #[inline]
    fn contains<const TOTAL_ORDER: bool>(self, position: Point<Pixels>) -> bool {
        if TOTAL_ORDER {
            self.min_x <= position.x
                && position.x < self.max_x
                && self.min_y <= position.y
                && position.y < self.max_y
        } else {
            let x = position.x.0;
            let y = position.y.0;
            self.min_x.0 <= x && x < self.max_x.0 && self.min_y.0 <= y && y < self.max_y.0
        }
    }

    #[inline]
    fn union(self, other: Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    #[inline]
    fn center_x(self) -> f32 {
        midpoint(self.min_x, self.max_x)
    }

    #[inline]
    fn center_y(self) -> f32 {
        midpoint(self.min_y, self.max_y)
    }
}

#[inline]
fn midpoint(min: Pixels, max: Pixels) -> f32 {
    let lo = min.0;
    let hi = max.0;
    if lo.is_finite() && hi.is_finite() {
        lo * 0.5 + hi * 0.5
    } else if lo.is_finite() {
        lo
    } else if hi.is_finite() {
        hi
    } else {
        0.0
    }
}

#[inline]
fn span(min: f32, max: f32) -> f32 {
    let diff = max - min;
    if diff.is_nan() { 0.0 } else { diff }
}

#[derive(Clone, Copy)]
struct IndexedHitbox {
    /// Order visited by [`FrameRecords::hitboxes_rev`] (0 = topmost non-empty hitbox).
    /// `DUPLICATE_OR_OVERFLOW_RANK` marks a `HitboxId` that appeared more than once with a
    /// non-empty rect so queries for that ID fall back to the linear scan.
    rev_rank: u32,
    rect: EffectiveRect,
}

#[derive(Clone, Copy)]
struct IndexedBlocker {
    rev_rank: u32,
    rect: EffectiveRect,
}

#[derive(Clone, Copy)]
struct BvhNode {
    rect: EffectiveRect,
    min_rev_rank: u32,
    /// When `count > 0`, start index in `HoverIndex::blockers`; when `count == 0`,
    /// right child node index in `HoverIndex::bvh_nodes` (left child is `node_ix + 1`).
    first: u32,
    count: u32,
}

/// Lazily built spatial + rank index over a frame's hitboxes for [`HitboxId::is_hovered_at`].
pub(super) struct HoverIndex {
    by_id: FxHashMap<HitboxId, IndexedHitbox>,
    blockers: Vec<IndexedBlocker>,
    bvh_nodes: Vec<BvhNode>,
    min_blocker_rev_rank: u32,
    blockers_union: EffectiveRect,
    has_nan_bounds: bool,
    overflowed: bool,
    frame_peak_by_id: usize,
    frame_peak_blockers: usize,
    frame_peak_bvh_nodes: usize,
    by_id_retention: BufferRetention,
    blockers_retention: BufferRetention,
    bvh_nodes_retention: BufferRetention,
}

impl Default for HoverIndex {
    fn default() -> Self {
        Self {
            by_id: FxHashMap::with_hasher(FxBuildHasher),
            blockers: Vec::new(),
            bvh_nodes: Vec::new(),
            min_blocker_rev_rank: u32::MAX,
            blockers_union: EffectiveRect::EMPTY_PLACEHOLDER,
            has_nan_bounds: false,
            overflowed: false,
            frame_peak_by_id: 0,
            frame_peak_blockers: 0,
            frame_peak_bvh_nodes: 0,
            by_id_retention: BufferRetention::default(),
            blockers_retention: BufferRetention::default(),
            bvh_nodes_retention: BufferRetention::default(),
        }
    }
}

impl HoverIndex {
    pub(super) fn build(&mut self, records: &FrameRecords, capacity_hint: usize) {
        self.by_id.clear();
        self.blockers.clear();
        self.bvh_nodes.clear();
        self.min_blocker_rev_rank = u32::MAX;
        self.blockers_union = EffectiveRect::EMPTY_PLACEHOLDER;
        self.has_nan_bounds = false;
        self.overflowed = false;

        if capacity_hint > self.by_id.capacity() {
            self.by_id.reserve(capacity_hint);
        }

        let mut next_rank: u32 = 0;
        let mut has_blocker = false;

        records.hitboxes_rev(|hitbox| {
            let Some(rect) = EffectiveRect::from_recorded_hitbox(hitbox) else {
                return ControlFlow::Continue(());
            };
            if next_rank == DUPLICATE_OR_OVERFLOW_RANK {
                self.overflowed = true;
                return ControlFlow::Break(());
            }
            if rect.has_nan() {
                self.has_nan_bounds = true;
            }
            let rev_rank = next_rank;
            next_rank += 1;

            match self.by_id.entry(hitbox.id) {
                Entry::Vacant(slot) => {
                    slot.insert(IndexedHitbox { rev_rank, rect });
                }
                Entry::Occupied(mut slot) => {
                    slot.get_mut().rev_rank = DUPLICATE_OR_OVERFLOW_RANK;
                }
            }

            let blocks_hover = match hitbox.behavior {
                HitboxBehavior::Normal => false,
                HitboxBehavior::BlockMouse | HitboxBehavior::BlockMouseExceptScroll => true,
            };
            if blocks_hover {
                if !has_blocker {
                    has_blocker = true;
                    self.min_blocker_rev_rank = rev_rank;
                    self.blockers_union = rect;
                } else {
                    self.blockers_union = self.blockers_union.union(rect);
                }
                self.blockers.push(IndexedBlocker { rev_rank, rect });
            }

            ControlFlow::Continue(())
        });

        if self.overflowed {
            self.by_id.clear();
            self.blockers.clear();
            self.bvh_nodes.clear();
            self.min_blocker_rev_rank = u32::MAX;
            return;
        }

        if self.blockers.len() > LINEAR_BLOCKER_LIMIT {
            self.build_bvh();
        }

        self.frame_peak_by_id = self.frame_peak_by_id.max(self.by_id.len());
        self.frame_peak_blockers = self.frame_peak_blockers.max(self.blockers.len());
        self.frame_peak_bvh_nodes = self.frame_peak_bvh_nodes.max(self.bvh_nodes.len());
    }

    /// Returns `Some(hovered)` when the index can answer definitively, or `None` when the
    /// caller should fall back to a linear scan (duplicate `HitboxId` or rank overflow).
    #[inline]
    pub(super) fn is_hovered_at(&self, id: HitboxId, position: Point<Pixels>) -> Option<bool> {
        if self.has_nan_bounds {
            self.is_hovered_at_with::<true>(id, position)
        } else {
            self.is_hovered_at_with::<false>(id, position)
        }
    }

    #[inline]
    fn is_hovered_at_with<const TOTAL_ORDER: bool>(
        &self,
        id: HitboxId,
        position: Point<Pixels>,
    ) -> Option<bool> {
        if self.overflowed {
            return None;
        }
        let Some(&target) = self.by_id.get(&id) else {
            return Some(false);
        };
        if target.rev_rank == DUPLICATE_OR_OVERFLOW_RANK {
            return None;
        }
        if !target.rect.contains::<TOTAL_ORDER>(position) {
            return Some(false);
        }
        if target.rev_rank <= self.min_blocker_rev_rank {
            return Some(true);
        }
        if !self.blockers_union.contains::<TOTAL_ORDER>(position) {
            return Some(true);
        }
        if self.blockers.len() == 1 {
            return Some(false);
        }
        if self.bvh_nodes.is_empty() {
            for blocker in &self.blockers {
                if blocker.rev_rank >= target.rev_rank {
                    break;
                }
                if blocker.rect.contains::<TOTAL_ORDER>(position) {
                    return Some(false);
                }
            }
            Some(true)
        } else {
            Some(!self.is_blocked_bvh::<TOTAL_ORDER>(target.rev_rank, position))
        }
    }

    pub(super) fn on_begin_frame(&mut self) {
        if self.by_id.capacity() == 0
            && self.blockers.capacity() == 0
            && self.bvh_nodes.capacity() == 0
        {
            return;
        }
        let by_id_used = mem::take(&mut self.frame_peak_by_id);
        let blockers_used = mem::take(&mut self.frame_peak_blockers);
        let bvh_nodes_used = mem::take(&mut self.frame_peak_bvh_nodes);

        let min_map_cap = min_capacity_for::<(HitboxId, IndexedHitbox)>();
        let map_cap = self.by_id.capacity();
        if let Some(target) = self
            .by_id_retention
            .shrink_target(map_cap, by_id_used, min_map_cap)
        {
            let rebuilt = FxHashMap::with_capacity_and_hasher(target, FxBuildHasher);
            if rebuilt.capacity() < map_cap {
                self.by_id = rebuilt;
            }
        }

        self.blockers.clear();
        shrink_vec(
            &mut self.blockers,
            &mut self.blockers_retention,
            blockers_used,
        );

        self.bvh_nodes.clear();
        shrink_vec(
            &mut self.bvh_nodes,
            &mut self.bvh_nodes_retention,
            bvh_nodes_used,
        );
    }

    fn build_bvh(&mut self) {
        debug_assert!(self.blockers.len() > LINEAR_BLOCKER_LIMIT);
        self.bvh_nodes.clear();
        let estimated_nodes = (self.blockers.len() / BVH_LEAF_SIZE)
            .saturating_mul(2)
            .max(1);
        self.bvh_nodes.reserve(estimated_nodes);
        Self::build_bvh_node(&mut self.bvh_nodes, &mut self.blockers, 0);
    }

    fn build_bvh_node(
        nodes: &mut Vec<BvhNode>,
        slice: &mut [IndexedBlocker],
        offset: usize,
    ) -> (EffectiveRect, u32) {
        let len = slice.len();
        debug_assert!(len > 0);
        if len <= BVH_LEAF_SIZE {
            slice.sort_unstable_by_key(|blocker| blocker.rev_rank);
            let mut rect = slice[0].rect;
            for blocker in &slice[1..] {
                rect = rect.union(blocker.rect);
            }
            let min_rev_rank = slice[0].rev_rank;
            nodes.push(BvhNode {
                rect,
                min_rev_rank,
                first: offset as u32,
                count: len as u32,
            });
            return (rect, min_rev_rank);
        }

        let first_cx = slice[0].rect.center_x();
        let first_cy = slice[0].rect.center_y();
        let (mut c_min_x, mut c_max_x) = (first_cx, first_cx);
        let (mut c_min_y, mut c_max_y) = (first_cy, first_cy);
        for blocker in &slice[1..] {
            let cx = blocker.rect.center_x();
            let cy = blocker.rect.center_y();
            if cx < c_min_x {
                c_min_x = cx;
            }
            if cx > c_max_x {
                c_max_x = cx;
            }
            if cy < c_min_y {
                c_min_y = cy;
            }
            if cy > c_max_y {
                c_max_y = cy;
            }
        }

        let split_x = span(c_min_x, c_max_x)
            .total_cmp(&span(c_min_y, c_max_y))
            .is_ge();
        let mid = len / 2;
        if split_x {
            slice.select_nth_unstable_by(mid, |a, b| {
                a.rect
                    .center_x()
                    .total_cmp(&b.rect.center_x())
                    .then_with(|| a.rev_rank.cmp(&b.rev_rank))
            });
        } else {
            slice.select_nth_unstable_by(mid, |a, b| {
                a.rect
                    .center_y()
                    .total_cmp(&b.rect.center_y())
                    .then_with(|| a.rev_rank.cmp(&b.rev_rank))
            });
        }

        let node_ix = nodes.len();
        nodes.push(BvhNode {
            rect: EffectiveRect::EMPTY_PLACEHOLDER,
            min_rev_rank: u32::MAX,
            first: 0,
            count: 0,
        });

        let (left_slice, right_slice) = slice.split_at_mut(mid);
        let (left_rect, left_min_rank) = Self::build_bvh_node(nodes, left_slice, offset);
        let right_ix = nodes.len();
        let (right_rect, right_min_rank) = Self::build_bvh_node(nodes, right_slice, offset + mid);

        let rect = left_rect.union(right_rect);
        let min_rev_rank = left_min_rank.min(right_min_rank);
        nodes[node_ix] = BvhNode {
            rect,
            min_rev_rank,
            first: right_ix as u32,
            count: 0,
        };
        (rect, min_rev_rank)
    }

    fn is_blocked_bvh<const TOTAL_ORDER: bool>(
        &self,
        target_rev_rank: u32,
        position: Point<Pixels>,
    ) -> bool {
        debug_assert!(!self.bvh_nodes.is_empty());
        let mut stack = SmallVec::<[usize; 64]>::new();
        stack.push(0);
        while let Some(node_ix) = stack.pop() {
            let node = self.bvh_nodes[node_ix];
            if node.count > 0 {
                let start = node.first as usize;
                let end = start + node.count as usize;
                for blocker in &self.blockers[start..end] {
                    if blocker.rev_rank >= target_rev_rank {
                        break;
                    }
                    if blocker.rect.contains::<TOTAL_ORDER>(position) {
                        return true;
                    }
                }
            } else {
                let left_ix = node_ix + 1;
                let right_ix = node.first as usize;
                let left = self.bvh_nodes[left_ix];
                let right = self.bvh_nodes[right_ix];
                let visit_left = left.min_rev_rank < target_rev_rank
                    && left.rect.contains::<TOTAL_ORDER>(position);
                let visit_right = right.min_rev_rank < target_rev_rank
                    && right.rect.contains::<TOTAL_ORDER>(position);
                match (visit_left, visit_right) {
                    (true, true) => {
                        if left.min_rev_rank <= right.min_rev_rank {
                            stack.push(right_ix);
                            stack.push(left_ix);
                        } else {
                            stack.push(left_ix);
                            stack.push(right_ix);
                        }
                    }
                    (true, false) => stack.push(left_ix),
                    (false, true) => stack.push(right_ix),
                    (false, false) => {}
                }
            }
        }
        false
    }

    #[cfg(test)]
    pub(super) fn capacities(&self) -> (usize, usize, usize) {
        (
            self.by_id.capacity(),
            self.blockers.capacity(),
            self.bvh_nodes.capacity(),
        )
    }

    #[cfg(test)]
    pub(super) fn bvh_node_count(&self) -> usize {
        self.bvh_nodes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Bounds, NativeViewId, point, px, size,
        window::{
            ClipBounds,
            frame_records::{FRAME_RECORD_SHRINK_FRAMES, FreedRecords},
        },
    };
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};

    fn make_hitbox(
        id_num: u64,
        origin: (f32, f32),
        extent: (f32, f32),
        clip: ((f32, f32), (f32, f32)),
        behavior: HitboxBehavior,
    ) -> RecordedHitbox {
        let mut id = HitboxId::FIRST;
        for _ in 0..id_num {
            id = id.next();
        }
        RecordedHitbox {
            id,
            bounds: Bounds::new(
                point(px(origin.0), px(origin.1)),
                size(px(extent.0), px(extent.1)),
            ),
            clip: ClipBounds::new(
                point(px(clip.0.0), px(clip.0.1)),
                point(px(clip.1.0), px(clip.1.1)),
            ),
            behavior,
        }
    }

    fn force_build_index(records: &FrameRecords) {
        let query = point(px(-9999.0), px(-9999.0));
        // Exhaust the comparison budget so the index is built without mutating records.
        for _ in 0..1024 {
            if records.hover_index_valid.get() {
                break;
            }
            let _ = records.is_hitbox_hovered_at(HitboxId::placeholder(), query);
        }
        assert!(
            records.hover_index_valid.get(),
            "expected hover index to build"
        );
    }

    #[test]
    fn hover_index_matches_linear_across_edge_cases() {
        let mut records = FrameRecords::default();
        // Empty frame returns false and never allocates an index.
        assert!(!records.is_hitbox_hovered_at(HitboxId::FIRST, point(px(0.0), px(0.0))));
        assert!(!records.hover_index_valid.get());

        let prev = records.begin_frame();
        // Bottom normal hitbox clipped to [10, 40) x [10, 40).
        let bottom = make_hitbox(
            1,
            (0.0, 0.0),
            (50.0, 50.0),
            ((10.0, 10.0), (40.0, 40.0)),
            HitboxBehavior::Normal,
        );
        records.push_hitbox(bottom);

        // Nested child with empty, negative, NaN, and infinite hitboxes plus a blocker.
        let child = records.begin_prepaint();
        let empty_blocker = make_hitbox(
            2,
            (10.0, 10.0),
            (0.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        let clipped_blocker = make_hitbox(
            3,
            (10.0, 10.0),
            (20.0, 20.0),
            ((40.0, 40.0), (50.0, 50.0)),
            HitboxBehavior::BlockMouse,
        );
        let neg_blocker = make_hitbox(
            4,
            (20.0, 20.0),
            (-5.0, 10.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        let nan_blocker = make_hitbox(
            5,
            (f32::NAN, 10.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        let nan_edge_target = make_hitbox(
            10,
            (60.0, 10.0),
            (f32::NAN, 10.0),
            ((0.0, 0.0), (f32::NAN, 100.0)),
            HitboxBehavior::Normal,
        );
        let inf_target = make_hitbox(
            6,
            (f32::NEG_INFINITY, 0.0),
            (f32::INFINITY, 10.0),
            ((f32::NEG_INFINITY, -10.0), (f32::INFINITY, 10.0)),
            HitboxBehavior::Normal,
        );
        let real_blocker = make_hitbox(
            7,
            (20.0, 20.0),
            (10.0, 10.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouseExceptScroll,
        );
        for hb in [
            empty_blocker,
            clipped_blocker,
            neg_blocker,
            nan_blocker,
            nan_edge_target,
            inf_target,
            real_blocker,
        ] {
            records.push_hitbox(hb);
        }
        records.end_record();

        let top_blocker = make_hitbox(
            8,
            (24.0, 24.0),
            (4.0, 4.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        let top_normal = make_hitbox(
            9,
            (25.0, 25.0),
            (5.0, 5.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        records.push_hitbox(top_blocker);
        records.push_hitbox(top_normal);
        let _ = child;
        records.finish_frame(prev, &mut FreedRecords::default());

        let ids = [
            HitboxId::placeholder(),
            bottom.id,
            empty_blocker.id,
            clipped_blocker.id,
            neg_blocker.id,
            nan_blocker.id,
            nan_edge_target.id,
            inf_target.id,
            real_blocker.id,
            top_blocker.id,
            top_normal.id,
        ];
        let query_points = [
            point(px(9.999), px(10.0)),
            point(px(10.0), px(10.0)),
            point(px(15.0), px(15.0)),
            point(px(20.0), px(20.0)),
            point(px(24.0), px(24.0)),
            point(px(25.0), px(25.0)),
            point(px(28.0), px(28.0)),
            point(px(30.0), px(30.0)),
            point(px(39.999), px(39.999)),
            point(px(40.0), px(40.0)),
            point(px(-0.0), px(0.0)),
            point(px(0.0), px(5.0)),
            point(px(f32::NEG_INFINITY), px(5.0)),
            point(px(f32::INFINITY), px(5.0)),
            point(px(f32::NAN), px(15.0)),
            point(px(-f32::NAN), px(15.0)),
            point(px(15.0), px(f32::NAN)),
            point(px(15.0), px(-f32::NAN)),
        ];

        force_build_index(&records);
        assert!(records.hover_index.borrow().has_nan_bounds);
        for &id in &ids {
            for &pos in &query_points {
                assert_eq!(
                    records.is_hitbox_hovered_at(id, pos),
                    records.is_hitbox_hovered_at_linear(id, pos).0,
                    "mismatch for {id:?} at {pos:?}"
                );
            }
        }
        // Specific semantic sanity checks.
        assert!(records.is_hitbox_hovered_at(bottom.id, point(px(10.0), px(10.0))));
        assert!(!records.is_hitbox_hovered_at(bottom.id, point(px(40.0), px(10.0))));
        assert!(!records.is_hitbox_hovered_at(bottom.id, point(px(22.0), px(22.0))));
        assert!(records.is_hitbox_hovered_at(real_blocker.id, point(px(22.0), px(22.0))));
        assert!(!records.is_hitbox_hovered_at(real_blocker.id, point(px(25.0), px(25.0))));
        assert!(records.is_hitbox_hovered_at(top_blocker.id, point(px(25.0), px(25.0))));
        assert!(records.is_hitbox_hovered_at(top_normal.id, point(px(25.0), px(25.0))));
    }

    #[test]
    fn hover_index_duplicate_hitbox_id_falls_back_to_linear() {
        let mut records = FrameRecords::default();
        let prev = records.begin_frame();

        let dup_bottom = make_hitbox(
            10,
            (0.0, 0.0),
            (40.0, 40.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        let mid_blocker = make_hitbox(
            11,
            (10.0, 10.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        // Same HitboxId as dup_bottom, positioned above mid_blocker at [15, 25).
        let mut dup_top = make_hitbox(
            10,
            (15.0, 15.0),
            (10.0, 10.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        dup_top.id = dup_bottom.id;

        // Distinct hitbox behind dup_top's blocking occurrence.
        let behind = make_hitbox(
            12,
            (0.0, 0.0),
            (40.0, 40.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        // Same ID with one empty (clipped) and one non-empty occurrence should stay indexed.
        let non_empty_once = make_hitbox(
            13,
            (50.0, 50.0),
            (10.0, 10.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        let mut empty_same_id = make_hitbox(
            13,
            (50.0, 50.0),
            (0.0, 10.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        empty_same_id.id = non_empty_once.id;

        records.push_hitbox(behind);
        records.push_hitbox(dup_bottom);
        records.push_hitbox(mid_blocker);
        records.push_hitbox(dup_top);
        records.push_hitbox(non_empty_once);
        records.push_hitbox(empty_same_id);
        records.finish_frame(prev, &mut FreedRecords::default());

        force_build_index(&records);
        // Verify dup_bottom.id is marked duplicate (returns None from index) while
        // non_empty_once.id is answered directly by the index.
        assert!(
            records
                .hover_index
                .borrow()
                .is_hovered_at(dup_bottom.id, point(px(5.0), px(5.0)))
                .is_none()
        );
        assert_eq!(
            records
                .hover_index
                .borrow()
                .is_hovered_at(non_empty_once.id, point(px(55.0), px(55.0))),
            Some(true)
        );

        let points = [
            point(px(5.0), px(5.0)),
            point(px(12.0), px(12.0)),
            point(px(20.0), px(20.0)),
            point(px(55.0), px(55.0)),
        ];
        for &id in &[dup_bottom.id, mid_blocker.id, behind.id, non_empty_once.id] {
            for &pos in &points {
                assert_eq!(
                    records.is_hitbox_hovered_at(id, pos),
                    records.is_hitbox_hovered_at_linear(id, pos).0,
                    "duplicate parity mismatch for {id:?} at {pos:?}"
                );
            }
        }
    }

    #[test]
    fn hover_index_invalidates_on_every_hitbox_mutation() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let probe = point(px(10.0), px(10.0));

        // Build a reusable child containing a blocker for testing `reuse_prepaint`.
        let prev = records.begin_frame();
        let cached_blocker_child = records.begin_prepaint();
        let cached_blocker = make_hitbox(
            1,
            (0.0, 0.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        records.push_hitbox(cached_blocker);
        records.end_record();
        records.begin_paint(cached_blocker_child);
        records.end_record();
        records.finish_frame(prev, &mut freed);

        // New frame with one target hitbox.
        let prev = records.begin_frame();
        let target = make_hitbox(
            2,
            (0.0, 0.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        records.push_hitbox(target);
        force_build_index(&records);
        assert!(records.is_hitbox_hovered_at(target.id, probe));

        // 1. push_hitbox invalidates.
        let first_idx = records.current_hitbox_count();
        let blocker = make_hitbox(
            3,
            (0.0, 0.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        records.push_hitbox(blocker);
        assert!(!records.hover_index_valid.get());
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);
        assert!(!records.is_hitbox_hovered_at(target.id, probe));

        // 2. clear_hitbox_blocking invalidates.
        records.clear_hitbox_blocking(first_idx, blocker.id);
        assert!(!records.hover_index_valid.get());
        assert!(records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);
        assert!(records.is_hitbox_hovered_at(target.id, probe));

        // 3. checkpoint + push_hitbox + rollback_checkpoint invalidates.
        let checkpoint = records.checkpoint();
        let tx_blocker = make_hitbox(
            4,
            (0.0, 0.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::BlockMouse,
        );
        records.push_hitbox(tx_blocker);
        force_build_index(&records);
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        let _ = records.rollback_checkpoint(checkpoint);
        assert!(!records.hover_index_valid.get());
        assert!(records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);

        // 4. prepare_native_view_hitboxes and reconcile_native_view_hitboxes invalidate.
        let native_idx = records.current_hitbox_count();
        let native_hb = make_hitbox(
            5,
            (0.0, 0.0),
            (20.0, 20.0),
            ((0.0, 0.0), (100.0, 100.0)),
            HitboxBehavior::Normal,
        );
        records.push_hitbox(native_hb);
        records.push_native_view_hitbox(NativeViewId::FIRST, native_idx);
        force_build_index(&records);
        assert!(records.is_hitbox_hovered_at(target.id, probe));

        records.prepare_native_view_hitboxes();
        assert!(!records.hover_index_valid.get());
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);
        assert!(!records.is_hitbox_hovered_at(target.id, probe));

        let kept = gpui_util::collections::FxHashSet::default();
        assert!(records.reconcile_native_view_hitboxes(&kept));
        assert!(!records.hover_index_valid.get());
        assert!(records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);

        // 5. reuse_prepaint (attach_prepaint_child) invalidates.
        records.reuse_prepaint(cached_blocker_child);
        assert!(!records.hover_index_valid.get());
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        force_build_index(&records);
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        records.finish_frame(prev, &mut freed);

        // 6. begin_frame invalidates.
        let prev = records.begin_frame();
        assert!(!records.hover_index_valid.get());
        assert!(!records.is_hitbox_hovered_at(target.id, probe));
        records.finish_frame(prev, &mut freed);
    }

    #[test]
    fn hover_index_respects_comparison_budget_before_building() {
        let mut records = FrameRecords::default();
        let prev = records.begin_frame();
        let mut ids = Vec::with_capacity(512);
        for index in 0..512u64 {
            let hb = make_hitbox(
                index + 1,
                (index as f32, 0.0),
                (1.0, 10.0),
                ((0.0, 0.0), (1000.0, 100.0)),
                HitboxBehavior::Normal,
            );
            ids.push(hb.id);
            records.push_hitbox(hb);
        }
        records.finish_frame(prev, &mut FreedRecords::default());

        // Many cheap top queries stay within the 512-comparison budget without indexing.
        let top_id = *ids.last().unwrap();
        for _ in 0..100 {
            assert!(records.is_hitbox_hovered_at(top_id, point(px(511.5), px(5.0))));
        }
        assert!(!records.hover_index_valid.get());
        assert_eq!(records.hover_index.borrow().capacities(), (0, 0, 0));

        // A single bottom query exhausts the remaining budget without building on that call.
        let bottom_id = ids[0];
        assert!(records.is_hitbox_hovered_at(bottom_id, point(px(0.5), px(5.0))));
        assert!(!records.hover_index_valid.get());
        assert_eq!(records.hover_index.borrow().capacities(), (0, 0, 0));

        // The next query sees zero remaining budget and builds the index.
        assert!(records.is_hitbox_hovered_at(bottom_id, point(px(0.5), px(5.0))));
        assert!(records.hover_index_valid.get());
        assert!(records.hover_index.borrow().capacities().0 >= 512);
    }

    #[test]
    fn hover_index_bvh_matches_linear_on_many_blockers_and_adversarial_layouts() {
        // 1. Scattered grid + 2. Coincident stack + 3. Infinite bounds + 4. Nested concentric.
        for layout in 0..4 {
            let mut records = FrameRecords::default();
            let prev = records.begin_frame();
            let mut ids = Vec::new();
            let mut next_id = 1u64;

            let base_target = make_hitbox(
                next_id,
                (-1000.0, -1000.0),
                (2000.0, 2000.0),
                (
                    (f32::NEG_INFINITY, f32::NEG_INFINITY),
                    (f32::INFINITY, f32::INFINITY),
                ),
                HitboxBehavior::Normal,
            );
            next_id += 1;
            ids.push(base_target.id);
            records.push_hitbox(base_target);

            for i in 0..160usize {
                let (origin, extent, clip) = match layout {
                    // Scattered 2D grid of non-overlapping blockers.
                    0 => {
                        let x = (i % 16) as f32 * 10.0;
                        let y = (i / 16) as f32 * 10.0;
                        ((x, y), (8.0, 8.0), ((0.0, 0.0), (200.0, 200.0)))
                    }
                    // All 160 blockers coincident at identical rectangle.
                    1 => ((10.0, 10.0), (50.0, 50.0), ((0.0, 0.0), (100.0, 100.0))),
                    // Mix of infinite and finite bounds.
                    2 => match i % 4 {
                        0 => (
                            (f32::NEG_INFINITY, (i as f32) * 2.0),
                            (f32::INFINITY, 1.5),
                            ((f32::NEG_INFINITY, 0.0), (f32::INFINITY, 400.0)),
                        ),
                        1 => (
                            ((i as f32) * 2.0, f32::NEG_INFINITY),
                            (1.5, f32::INFINITY),
                            ((0.0, f32::NEG_INFINITY), (400.0, f32::INFINITY)),
                        ),
                        2 => (
                            (f32::NEG_INFINITY, f32::NEG_INFINITY),
                            (f32::INFINITY, f32::INFINITY),
                            ((-50.0, -50.0), (f32::NAN, -40.0)),
                        ),
                        _ => (
                            ((i % 20) as f32 * 5.0, (i / 20) as f32 * 5.0),
                            (4.0, 4.0),
                            ((0.0, 0.0), (200.0, 200.0)),
                        ),
                    },
                    // Concentric nested blockers around (50, 50).
                    _ => {
                        let r = 160.0 - i as f32;
                        (
                            (50.0 - r, 50.0 - r),
                            (2.0 * r, 2.0 * r),
                            ((-200.0, -200.0), (300.0, 300.0)),
                        )
                    }
                };
                let behavior = if i % 2 == 0 {
                    HitboxBehavior::BlockMouse
                } else {
                    HitboxBehavior::BlockMouseExceptScroll
                };
                let hb = make_hitbox(next_id, origin, extent, clip, behavior);
                next_id += 1;
                if i % 20 == 0 || i == 159 {
                    ids.push(hb.id);
                }
                records.push_hitbox(hb);

                if i % 32 == 15 {
                    let mid = make_hitbox(
                        next_id,
                        (-50.0, -50.0),
                        (250.0, 250.0),
                        ((-100.0, -100.0), (300.0, 300.0)),
                        HitboxBehavior::Normal,
                    );
                    next_id += 1;
                    ids.push(mid.id);
                    records.push_hitbox(mid);
                }
            }
            records.finish_frame(prev, &mut FreedRecords::default());

            force_build_index(&records);
            assert!(
                records.hover_index.borrow().bvh_node_count() > 0,
                "layout {layout} should use BVH"
            );

            let query_points = [
                point(px(-45.0), px(-45.0)),
                point(px(0.0), px(0.0)),
                point(px(4.0), px(4.0)),
                point(px(9.0), px(9.0)),
                point(px(10.0), px(10.0)),
                point(px(25.0), px(25.0)),
                point(px(50.0), px(50.0)),
                point(px(59.99), px(59.99)),
                point(px(60.0), px(60.0)),
                point(px(105.0), px(55.0)),
                point(px(155.0), px(95.0)),
                point(px(199.0), px(199.0)),
                point(px(f32::NEG_INFINITY), px(1.0)),
                point(px(f32::INFINITY), px(1.0)),
                point(px(f32::NAN), px(50.0)),
                point(px(-f32::NAN), px(50.0)),
            ];
            if layout != 2 {
                assert!(!records.hover_index.borrow().has_nan_bounds);
            } else {
                assert!(records.hover_index.borrow().has_nan_bounds);
            }
            for &id in &ids {
                for &pos in &query_points {
                    assert_eq!(
                        records.is_hitbox_hovered_at(id, pos),
                        records.is_hitbox_hovered_at_linear(id, pos).0,
                        "BVH parity mismatch in layout {layout} for {id:?} at {pos:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn hover_index_randomized_parity_flat_and_bvh() {
        let mut saw_flat = false;
        let mut saw_bvh = false;

        for seed in 0..64u64 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut records = FrameRecords::default();
            let prev = records.begin_frame();

            let blocker_probability = if seed < 32 { 0.15 } else { 0.70 };
            let target_count = if seed < 32 { 40u64 } else { 220u64 };
            let mut all_ids = Vec::new();
            let mut open_depth = 0usize;

            for next_id in 1..=target_count {
                match rng.random_range(0..10) {
                    0 if open_depth < 4 => {
                        records.begin_prepaint();
                        open_depth += 1;
                    }
                    1 if open_depth > 0 => {
                        records.end_record();
                        open_depth -= 1;
                    }
                    _ => {}
                }

                let x = rng.random_range(-20..120) as f32;
                let y = rng.random_range(-20..120) as f32;
                let w = match rng.random_range(0..24) {
                    0 => 0.0,
                    1 => -5.0,
                    2 => f32::NAN,
                    3 => -f32::NAN,
                    4 => f32::INFINITY,
                    _ => rng.random_range(2..40) as f32,
                };
                let h = match rng.random_range(0..24) {
                    0 => 0.0,
                    1 => -5.0,
                    _ => rng.random_range(2..40) as f32,
                };
                let (cx0, cy0, cx1, cy1) = if seed < 32 {
                    let cx0 = rng.random_range(-30..80) as f32;
                    let cy0 = rng.random_range(-30..80) as f32;
                    (
                        cx0,
                        cy0,
                        cx0 + rng.random_range(-5..100) as f32,
                        cy0 + rng.random_range(-5..100) as f32,
                    )
                } else {
                    (
                        rng.random_range(-30..40) as f32,
                        rng.random_range(-30..40) as f32,
                        rng.random_range(60..150) as f32,
                        rng.random_range(60..150) as f32,
                    )
                };

                let behavior = if rng.random_bool(blocker_probability) {
                    if rng.random_bool(0.5) {
                        HitboxBehavior::BlockMouse
                    } else {
                        HitboxBehavior::BlockMouseExceptScroll
                    }
                } else {
                    HitboxBehavior::Normal
                };
                let hb = make_hitbox(next_id, (x, y), (w, h), ((cx0, cy0), (cx1, cy1)), behavior);
                all_ids.push(hb.id);
                records.push_hitbox(hb);
            }
            while open_depth > 0 {
                records.end_record();
                open_depth -= 1;
            }
            records.finish_frame(prev, &mut FreedRecords::default());

            force_build_index(&records);
            if records.hover_index.borrow().bvh_node_count() == 0 {
                saw_flat = true;
            } else {
                saw_bvh = true;
            }

            let mut queries = Vec::with_capacity(32);
            for _ in 0..30 {
                queries.push(point(
                    px(rng.random_range(-25..130) as f32),
                    px(rng.random_range(-25..130) as f32),
                ));
            }
            queries.push(point(px(f32::NAN), px(10.0)));
            queries.push(point(px(-f32::NAN), px(10.0)));
            queries.push(point(px(f32::INFINITY), px(10.0)));

            for &id in all_ids.iter().step_by(3) {
                for &pos in &queries {
                    assert_eq!(
                        records.is_hitbox_hovered_at(id, pos),
                        records.is_hitbox_hovered_at_linear(id, pos).0,
                        "seed {seed}: mismatch for {id:?} at {pos:?}"
                    );
                }
            }
            assert_eq!(
                records.is_hitbox_hovered_at(HitboxId::placeholder(), queries[0]),
                false
            );
        }

        assert!(
            saw_flat,
            "expected randomized test to cover flat blocker regime"
        );
        assert!(
            saw_bvh,
            "expected randomized test to cover BVH blocker regime"
        );
    }

    #[test]
    fn hover_index_buffers_shrink_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        // Frame 1: spike hitboxes, blockers, and BVH nodes well above 16 KiB each.
        let prev = records.begin_frame();
        for index in 0..3_000u64 {
            let x = (index % 60) as f32 * 10.0;
            let y = (index / 60) as f32 * 10.0;
            let behavior = if index < 2_500 {
                HitboxBehavior::BlockMouse
            } else {
                HitboxBehavior::Normal
            };
            records.push_hitbox(make_hitbox(
                index + 1,
                (x, y),
                (8.0, 8.0),
                ((0.0, 0.0), (1000.0, 1000.0)),
                behavior,
            ));
        }
        records.finish_frame(prev, &mut freed);
        force_build_index(&records);

        let (peak_map, peak_blockers, peak_bvh) = records.hover_index.borrow().capacities();
        assert!(peak_map >= 3_000);
        assert!(peak_blockers >= 2_500);
        assert!(peak_bvh >= 500);

        // Next begin_frame observes Frame 1's peak usage and resets the shrink streak.
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        assert_eq!(
            records.hover_index.borrow().capacities(),
            (peak_map, peak_blockers, peak_bvh)
        );

        // First 63 idle frames keep peak capacities intact.
        for _ in 0..(FRAME_RECORD_SHRINK_FRAMES - 1) {
            freed.clear();
            let prev = records.begin_frame();
            records.finish_frame(prev, &mut freed);
        }
        assert_eq!(
            records.hover_index.borrow().capacities(),
            (peak_map, peak_blockers, peak_bvh)
        );

        // The 64th idle frame shrinks all three hover index buffers.
        freed.clear();
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        let (shrunk_map, shrunk_blockers, shrunk_bvh) = records.hover_index.borrow().capacities();
        assert_eq!(shrunk_map, 0);
        assert_eq!(shrunk_blockers, 0);
        assert_eq!(shrunk_bvh, 0);
    }
}
