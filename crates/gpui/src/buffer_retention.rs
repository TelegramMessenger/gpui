//! Gives back the memory of buffers that are reused every frame and stay nearly empty.

use smallvec::SmallVec;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    hash::{BuildHasher, Hash},
};

/// A frame counts as low usage when it fills at most `1 / SHRINK_DIVISOR` of the capacity.
pub(crate) const SHRINK_DIVISOR: usize = 4;
/// How many low-usage frames in a row it takes to shrink a buffer.
pub const SHRINK_FRAMES: u32 = 64;
/// Buffers up to this size keep their memory.
pub const MAX_IDLE_BUFFER_BYTES: usize = 16 * 1024;

/// The capacity up to which a buffer of `T` keeps its memory.
pub(crate) fn min_capacity_for<T>() -> usize {
    MAX_IDLE_BUFFER_BYTES / size_of::<T>().max(1)
}

/// Remembers how long a buffer has been nearly empty.
#[derive(Clone, Copy, Debug, Default)]
pub struct BufferRetention {
    low_usage_frames: u32,
    peak_low_usage: usize,
}

impl BufferRetention {
    /// Records one frame that used `used` of `capacity` elements, and returns the capacity to
    /// shrink to when the last [`SHRINK_FRAMES`] frames were all low usage. The target holds twice
    /// the most that any of them used.
    pub fn shrink_target(
        &mut self,
        used: usize,
        capacity: usize,
        min_capacity: usize,
    ) -> Option<usize> {
        if capacity <= min_capacity || used > capacity / SHRINK_DIVISOR {
            self.reset();
            return None;
        }
        self.peak_low_usage = self.peak_low_usage.max(used);
        self.low_usage_frames += 1;
        if self.low_usage_frames < SHRINK_FRAMES {
            return None;
        }
        let target = self.peak_low_usage.saturating_mul(2);
        self.reset();
        (target <= capacity / 2).then_some(target)
    }

    /// Forgets the frames so far, for a buffer that was replaced.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

pub(crate) fn shrink_vec<T>(vec: &mut Vec<T>, retention: &mut BufferRetention, used: usize) {
    if let Some(target) = retention.shrink_target(used, vec.capacity(), min_capacity_for::<T>()) {
        vec.shrink_to(target);
    }
}

pub(crate) fn shrink_vec_deque<T>(
    deque: &mut VecDeque<T>,
    retention: &mut BufferRetention,
    used: usize,
) {
    if let Some(target) = retention.shrink_target(used, deque.capacity(), min_capacity_for::<T>()) {
        deque.shrink_to(target);
    }
}

pub(crate) fn shrink_small_vec<A: smallvec::Array>(
    vec: &mut SmallVec<A>,
    retention: &mut BufferRetention,
    used: usize,
) {
    debug_assert!(vec.is_empty());
    if vec.spilled()
        && let Some(target) =
            retention.shrink_target(used, vec.capacity(), min_capacity_for::<A::Item>())
    {
        vec.shrink_to_fit();
        if target > vec.inline_size() {
            vec.reserve_exact(target);
        }
    }
}

pub(crate) fn shrink_map<K: Eq + Hash, V, S: BuildHasher>(
    map: &mut HashMap<K, V, S>,
    retention: &mut BufferRetention,
    used: usize,
) {
    if let Some(target) =
        retention.shrink_target(used, map.capacity(), min_capacity_for::<(K, V)>())
    {
        map.shrink_to(target);
    }
}

pub(crate) fn shrink_set<K: Eq + Hash, S: BuildHasher>(
    set: &mut HashSet<K, S>,
    retention: &mut BufferRetention,
    used: usize,
) {
    if let Some(target) = retention.shrink_target(used, set.capacity(), min_capacity_for::<K>()) {
        set.shrink_to(target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPACITY: usize = 8 * MAX_IDLE_BUFFER_BYTES;

    fn frames(
        retention: &mut BufferRetention,
        used: usize,
        capacity: usize,
        count: u32,
    ) -> Vec<Option<usize>> {
        (0..count)
            .map(|_| retention.shrink_target(used, capacity, min_capacity_for::<u8>()))
            .collect()
    }

    #[test]
    fn shrinks_to_twice_the_peak_after_enough_low_usage_frames() {
        let mut retention = BufferRetention::default();
        for _ in 0..2 {
            assert_eq!(
                frames(&mut retention, 900, CAPACITY, 1),
                [None],
                "the peak counts, not the last frame"
            );
            let low = frames(&mut retention, 10, CAPACITY, SHRINK_FRAMES - 1);
            assert!(low[..low.len() - 1].iter().all(Option::is_none));
            assert_eq!(low.last(), Some(&Some(1800)));
        }
    }

    #[test]
    fn a_busy_frame_starts_the_count_again() {
        let mut retention = BufferRetention::default();
        frames(&mut retention, 900, CAPACITY, SHRINK_FRAMES - 1);
        let limit = CAPACITY / SHRINK_DIVISOR;
        assert_eq!(frames(&mut retention, limit + 1, CAPACITY, 1), [None]);
        let low = frames(&mut retention, 10, CAPACITY, SHRINK_FRAMES);
        assert_eq!(low.iter().flatten().collect::<Vec<_>>(), [&20]);
        assert_eq!(
            frames(&mut retention, limit, CAPACITY, SHRINK_FRAMES).last(),
            Some(&Some(CAPACITY / 2)),
            "a quarter still counts as low usage"
        );
    }

    #[test]
    fn small_buffers_keep_their_memory() {
        let mut retention = BufferRetention::default();
        let kept = frames(&mut retention, 0, MAX_IDLE_BUFFER_BYTES, 2 * SHRINK_FRAMES);
        assert!(kept.iter().all(Option::is_none));
        assert_eq!(
            frames(&mut retention, 0, MAX_IDLE_BUFFER_BYTES + 1, SHRINK_FRAMES).last(),
            Some(&Some(0))
        );
    }

    #[test]
    fn every_kind_of_buffer_gives_its_memory_back() {
        let mut vec: Vec<u64> = Vec::with_capacity(CAPACITY);
        let mut deque: VecDeque<u64> = VecDeque::with_capacity(CAPACITY);
        let mut small: SmallVec<[u64; 4]> = SmallVec::with_capacity(CAPACITY);
        let mut map: HashMap<u64, u64> = HashMap::with_capacity(CAPACITY);
        let mut set: HashSet<u64> = HashSet::with_capacity(CAPACITY);
        let mut retentions: [BufferRetention; 5] = Default::default();
        vec.extend([1, 2, 3]);
        deque.extend([1, 2, 3]);
        map.insert(1, 2);
        set.insert(3);
        for frame in 1..=SHRINK_FRAMES {
            let [vecs, deques, smalls, maps, sets] = &mut retentions;
            shrink_vec(&mut vec, vecs, 100);
            shrink_vec_deque(&mut deque, deques, 100);
            shrink_small_vec(&mut small, smalls, 100);
            shrink_map(&mut map, maps, 100);
            shrink_set(&mut set, sets, 100);
            let capacities = [
                vec.capacity(),
                deque.capacity(),
                small.capacity(),
                map.capacity(),
                set.capacity(),
            ];
            if frame < SHRINK_FRAMES {
                assert!(capacities.iter().all(|&capacity| capacity >= CAPACITY));
            } else {
                assert!(
                    capacities
                        .iter()
                        .all(|&capacity| (200..1000).contains(&capacity)),
                    "{capacities:?}"
                );
            }
        }
        assert_eq!(vec, [1, 2, 3]);
        assert_eq!(deque, [1, 2, 3]);
        assert_eq!(map[&1], 2);
        assert!(set.contains(&3));
    }
}
