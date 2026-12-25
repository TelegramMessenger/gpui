use crate::{Bounds, CompositeGroup, ScaledPixels};

/// A pooled offscreen texture allocated for a composite group.
pub struct GroupTarget<T> {
    /// Stable identifier assigned when the target was allocated.
    pub id: u64,
    /// Underlying backend texture.
    pub texture: T,
}

struct RetiredGroupTargets<T, R> {
    fence: R,
    targets: Vec<GroupTarget<T>>,
}

/// Pool identifier and pixel dimensions of a group target prepared for one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupTargetFrame {
    /// Stable pool identifier of the target.
    pub id: u64,
    /// Width in device pixels.
    pub width: u32,
    /// Height in device pixels.
    pub height: u32,
}

/// Pools offscreen composite group textures across frames for any GPU backend.
pub struct GroupTargetPool<T, R> {
    next_id: u64,
    live: Vec<GroupTarget<T>>,
    retired: Vec<RetiredGroupTargets<T, R>>,
    free: Vec<GroupTarget<T>>,
    last_frame: Vec<GroupTargetFrame>,
    hold_retirement: bool,
}

impl<T, R> Default for GroupTargetPool<T, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, R> GroupTargetPool<T, R> {
    /// Creates an empty pool.
    pub fn new() -> Self {
        Self {
            next_id: 1,
            live: Vec::new(),
            retired: Vec::new(),
            free: Vec::new(),
            last_frame: Vec::new(),
            hold_retirement: false,
        }
    }

    /// Prepares one live target per visible composite group in paint order.
    ///
    /// Reuses matching free targets, drops unused free targets before calling
    /// `create` for replacements, and rolls partially prepared targets back to
    /// the free list if `create` returns an error.
    pub fn prepare<E>(
        &mut self,
        groups: &[CompositeGroup],
        max_texture_size: u32,
        mut matches: impl FnMut(&T, u32, u32) -> bool,
        mut create: impl FnMut(u32, u32) -> Result<T, E>,
    ) -> Result<(), E> {
        self.free.append(&mut self.live);
        self.last_frame.clear();
        let mut available = self.free.len();
        for group in groups {
            if group.hidden {
                continue;
            }
            let Some((width, height)) = group_target_extent(group.visible_bounds, max_texture_size)
            else {
                continue;
            };
            let id = if let Some(index) = self.free[..available]
                .iter()
                .position(|target| matches(&target.texture, width, height))
            {
                available -= 1;
                self.free.swap(index, available);
                self.free[available].id
            } else {
                0
            };
            self.last_frame.push(GroupTargetFrame { id, width, height });
        }

        // Drop unused targets before allocating any replacements.
        self.free.drain(..available);
        for index in 0..self.last_frame.len() {
            let frame = self.last_frame[index];
            let target = if frame.id == 0 {
                let texture = create(frame.width, frame.height).inspect_err(|_| {
                    self.release_unsubmitted();
                })?;
                let id = self.next_id;
                self.next_id = self.next_id.wrapping_add(1).max(1);
                self.last_frame[index].id = id;
                GroupTarget { id, texture }
            } else {
                let target = self.free.pop().expect("reserved group target");
                debug_assert_eq!(target.id, frame.id);
                target
            };
            self.live.push(target);
        }
        Ok(())
    }

    /// Moves live targets into a retired batch guarded by the fence from `make_fence`.
    pub fn retire_with(&mut self, make_fence: impl FnOnce() -> R) {
        if self.live.is_empty() {
            return;
        }
        self.retired.push(RetiredGroupTargets {
            fence: make_fence(),
            targets: std::mem::take(&mut self.live),
        });
    }

    /// Returns live targets from an unsubmitted frame to the free list.
    pub fn release_unsubmitted(&mut self) {
        self.free.append(&mut self.live);
        self.last_frame.clear();
    }

    /// Moves retired batches whose fence has completed back to the free list.
    pub fn reclaim(&mut self, clear_hold: bool, mut is_complete: impl FnMut(&mut R) -> bool) {
        let free = &mut self.free;
        self.retired.retain_mut(|batch| {
            if is_complete(&mut batch.fence) {
                free.append(&mut batch.targets);
                false
            } else {
                true
            }
        });
        if clear_hold {
            self.hold_retirement = false;
        }
    }

    /// Drops free targets and any retired batches whose fence has completed.
    pub fn release_unused(&mut self, mut is_complete: impl FnMut(&mut R) -> bool) {
        if !self.hold_retirement {
            self.retired
                .retain_mut(|batch| !is_complete(&mut batch.fence));
        }
        self.free.clear();
        self.free.shrink_to_fit();
        self.last_frame.clear();
    }

    /// Targets prepared for the current frame, in paint order.
    pub fn live(&self) -> &[GroupTarget<T>] {
        &self.live
    }

    /// Prevents automatic reclamation until the next `reclaim(true, ...)` call.
    pub fn hold_retirement(&mut self) {
        self.hold_retirement = true;
    }

    /// Whether automatic reclamation is currently held.
    pub fn is_retirement_held(&self) -> bool {
        self.hold_retirement
    }

    /// Summary of the targets prepared for the last frame.
    pub fn last_frame(&self) -> &[GroupTargetFrame] {
        &self.last_frame
    }

    /// Total BGRA8 byte footprint of the targets in [`Self::last_frame`].
    pub fn last_frame_bytes(&self) -> u64 {
        self.last_frame.iter().fold(0, |bytes, target| {
            bytes.saturating_add(u64::from(target.width) * u64::from(target.height) * 4)
        })
    }

    /// Number of targets currently waiting on the free list.
    pub fn free_len(&self) -> usize {
        self.free.len()
    }

    /// Number of retired batches still waiting for GPU completion.
    pub fn retired_len(&self) -> usize {
        self.retired.len()
    }

    /// Total number of targets held across live, free, and retired lists.
    pub fn cached_target_count(&self) -> usize {
        self.live.len()
            + self.free.len()
            + self
                .retired
                .iter()
                .map(|batch| batch.targets.len())
                .sum::<usize>()
    }
}

/// Computes clamped device-pixel texture dimensions for a group's visible bounds.
pub fn group_target_extent(
    bounds: Bounds<ScaledPixels>,
    max_texture_size: u32,
) -> Option<(u32, u32)> {
    if bounds.is_empty() || max_texture_size == 0 {
        return None;
    }
    let width = bounds.size.width.0.ceil();
    let height = bounds.size.height.0.ceil();
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((
        (width as u32).min(max_texture_size).max(1),
        (height as u32).min(max_texture_size).max(1),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, size};
    use std::cell::Cell;
    use std::convert::Infallible;
    use std::rc::Rc;

    struct FakeTexture {
        width: u32,
        height: u32,
        tag: u8,
        alive: Rc<Cell<usize>>,
    }

    impl FakeTexture {
        fn new(width: u32, height: u32, tag: u8, alive: &Rc<Cell<usize>>) -> Self {
            alive.set(alive.get() + 1);
            Self {
                width,
                height,
                tag,
                alive: Rc::clone(alive),
            }
        }
    }

    impl Drop for FakeTexture {
        fn drop(&mut self) {
            self.alive.set(self.alive.get() - 1);
        }
    }

    fn bounds(width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(width), ScaledPixels(height)),
        }
    }

    fn group(width: f32, height: f32) -> CompositeGroup {
        let bounds = bounds(width, height);
        CompositeGroup {
            clip: None,
            opacity: 1.0,
            content_bounds: bounds,
            visible_bounds: bounds,
            hidden: false,
            depth: 1,
            parent: None,
        }
    }

    fn hidden_group(width: f32, height: f32) -> CompositeGroup {
        CompositeGroup {
            hidden: true,
            ..group(width, height)
        }
    }

    fn matches_size_and_tag(texture: &FakeTexture, width: u32, height: u32, tag: u8) -> bool {
        texture.width == width && texture.height == height && texture.tag == tag
    }

    #[test]
    fn group_target_extent_ceils_clamps_and_rejects_invalid_bounds() {
        assert_eq!(group_target_extent(bounds(10.2, 4.1), 8192), Some((11, 5)));
        assert_eq!(group_target_extent(bounds(0.1, 0.1), 8192), Some((1, 1)));
        assert_eq!(
            group_target_extent(bounds(20000., 8.), 16384),
            Some((16384, 8))
        );
        assert_eq!(group_target_extent(bounds(0., 8.), 8192), None);
        assert_eq!(group_target_extent(bounds(8., -2.), 8192), None);
        assert_eq!(group_target_extent(bounds(8., 8.), 0), None);
        assert_eq!(group_target_extent(bounds(f32::NAN, 8.), 8192), None);
        assert_eq!(group_target_extent(bounds(f32::INFINITY, 8.), 8192), None);
    }

    #[test]
    fn resizing_groups_preserves_matches_after_misses_in_paint_order() {
        let alive = Rc::new(Cell::new(0));
        let mut pool: GroupTargetPool<FakeTexture, ()> = GroupTargetPool::new();
        let draw =
            |pool: &mut GroupTargetPool<FakeTexture, ()>, groups: &[CompositeGroup]| -> Vec<u64> {
                pool.prepare(
                    groups,
                    8192,
                    |texture, width, height| matches_size_and_tag(texture, width, height, 0),
                    |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
                )
                .unwrap();
                let ids: Vec<_> = pool.live().iter().map(|target| target.id).collect();
                assert!(
                    ids.iter()
                        .copied()
                        .eq(pool.last_frame().iter().map(|entry| entry.id))
                );
                ids
            };

        let old = draw(
            &mut pool,
            &[
                group(12., 10.),
                hidden_group(99., 99.),
                group(24., 10.),
                group(0., 10.),
                group(36., 10.),
                group(48., 10.),
            ],
        );
        assert_eq!(old.len(), 4);
        assert_eq!(alive.get(), 4);

        let new = draw(
            &mut pool,
            &[
                group(60., 10.),
                group(36., 10.),
                group(72., 10.),
                group(12., 10.),
                group(36., 10.),
            ],
        );
        assert_eq!(pool.cached_target_count(), 5);
        assert_eq!(alive.get(), 5);
        assert_eq!(new[1], old[2]);
        assert_eq!(new[3], old[0]);
        for index in [0, 2, 4] {
            assert!(!old.contains(&new[index]));
        }
        assert_eq!(
            pool.live()
                .iter()
                .map(|target| (target.texture.width, target.texture.height))
                .collect::<Vec<_>>(),
            vec![(60, 10), (36, 10), (72, 10), (12, 10), (36, 10)]
        );
    }

    #[test]
    fn prepare_drops_unused_targets_before_allocating_replacements() {
        let alive = Rc::new(Cell::new(0));
        let mut pool: GroupTargetPool<FakeTexture, ()> = GroupTargetPool::new();
        pool.prepare(
            &[group(8., 8.), group(16., 16.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
        )
        .unwrap();
        assert_eq!(alive.get(), 2);

        // Full resize: both unused targets must be dropped before the first allocation.
        let mut seen_alive_at_first_alloc = None;
        pool.prepare(
            &[group(9., 8.), group(17., 16.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| {
                seen_alive_at_first_alloc.get_or_insert(alive.get());
                Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive))
            },
        )
        .unwrap();
        assert_eq!(seen_alive_at_first_alloc, Some(0));
        assert_eq!(alive.get(), 2);

        // Partial resize: unused 9x8 is dropped before allocating 10x8 while matched 17x16 stays alive.
        let kept_id = pool.live()[1].id;
        let mut seen_alive_on_partial = None;
        pool.prepare(
            &[group(10., 8.), group(17., 16.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| {
                seen_alive_on_partial.get_or_insert(alive.get());
                Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive))
            },
        )
        .unwrap();
        assert_eq!(seen_alive_on_partial, Some(1));
        assert_eq!(pool.live()[1].id, kept_id);
        assert_eq!(alive.get(), 2);
    }

    #[test]
    fn prepare_rolls_back_to_free_list_when_allocation_fails() {
        let alive = Rc::new(Cell::new(0));
        let mut pool: GroupTargetPool<FakeTexture, ()> = GroupTargetPool::new();
        pool.prepare(
            &[group(12., 10.), group(24., 10.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
        )
        .unwrap();
        let kept_id = pool.live()[0].id;

        let mut allocations = 0;
        let result = pool.prepare(
            &[group(30., 10.), group(12., 10.), group(40., 10.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| {
                allocations += 1;
                if allocations == 2 {
                    return Err("oom");
                }
                Ok(FakeTexture::new(width, height, 0, &alive))
            },
        );
        assert_eq!(result, Err("oom"));
        assert!(pool.live().is_empty());
        assert!(pool.last_frame().is_empty());
        // Both the reserved 12x10 target and the newly created 30x10 target return to the free list.
        assert_eq!(pool.free_len(), 2);
        assert_eq!(alive.get(), 2);

        pool.prepare(
            &[group(12., 10.), group(30., 10.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |_, _| -> Result<FakeTexture, &'static str> {
                panic!("expected both targets to be reused from the free list")
            },
        )
        .unwrap();
        assert_eq!(pool.live()[0].id, kept_id);
        assert_eq!(pool.free_len(), 0);
        assert_eq!(alive.get(), 2);
    }

    #[test]
    fn retire_reclaim_hold_and_release_unused_lifecycle() {
        let alive = Rc::new(Cell::new(0));
        let mut pool: GroupTargetPool<FakeTexture, Rc<Cell<bool>>> = GroupTargetPool::new();

        // Empty live list does not invoke make_fence.
        let mut fence_calls = 0;
        pool.retire_with(|| {
            fence_calls += 1;
            Rc::new(Cell::new(true))
        });
        assert_eq!(fence_calls, 0);
        assert_eq!(pool.retired_len(), 0);

        pool.prepare(
            &[group(10., 20.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
        )
        .unwrap();
        assert_eq!(pool.last_frame_bytes(), 10 * 20 * 4);
        let fence1 = Rc::new(Cell::new(false));
        pool.retire_with(|| Rc::clone(&fence1));
        assert!(pool.live().is_empty());
        assert_eq!(pool.retired_len(), 1);

        pool.prepare(
            &[group(10., 20.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
        )
        .unwrap();
        let fence2 = Rc::new(Cell::new(false));
        pool.retire_with(|| Rc::clone(&fence2));
        assert_eq!(pool.retired_len(), 2);
        assert_eq!(alive.get(), 2);

        // Complete only fence1; hold_retirement prevents release_unused from dropping retired batches.
        fence1.set(true);
        pool.hold_retirement();
        assert!(pool.is_retirement_held());
        pool.release_unused(|done| done.get());
        assert_eq!(pool.retired_len(), 2);
        assert!(pool.last_frame().is_empty());
        assert_eq!(alive.get(), 2);

        // reclaim(false) moves completed batch to free without lifting the hold.
        pool.reclaim(false, |done| done.get());
        assert!(pool.is_retirement_held());
        assert_eq!(pool.free_len(), 1);
        assert_eq!(pool.retired_len(), 1);

        // reclaim(true) lifts the hold; release_unused drops free targets and newly completed batches.
        fence2.set(true);
        pool.reclaim(true, |_| false);
        assert!(!pool.is_retirement_held());
        pool.release_unused(|done| done.get());
        assert_eq!(pool.free_len(), 0);
        assert_eq!(pool.retired_len(), 0);
        assert_eq!(pool.cached_target_count(), 0);
        assert_eq!(alive.get(), 0);
    }

    #[test]
    fn target_ids_wrap_past_u64_max_without_zero() {
        let alive = Rc::new(Cell::new(0));
        let mut pool: GroupTargetPool<FakeTexture, ()> = GroupTargetPool::new();
        pool.next_id = u64::MAX;
        pool.prepare(
            &[group(4., 4.), group(8., 8.), group(12., 12.)],
            8192,
            |texture, width, height| matches_size_and_tag(texture, width, height, 0),
            |width, height| Ok::<_, Infallible>(FakeTexture::new(width, height, 0, &alive)),
        )
        .unwrap();
        let ids: Vec<_> = pool.live().iter().map(|target| target.id).collect();
        assert_eq!(ids, vec![u64::MAX, 1, 2]);
        assert!(
            ids.iter()
                .copied()
                .eq(pool.last_frame().iter().map(|entry| entry.id))
        );
    }
}
