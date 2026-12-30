//! Keeps the orderings of bounds that a scene had in its last frame as well.

use super::{BoundsTree, Key, NodeBounds, WinnerLocation};
use crate::scene::PrimitiveKind;

/// How many bounds the queries of a frame may look at, for each bounds in it, before the
/// bounds go to the index.
const MAX_SCANS: usize = 8;

/// How many areas of a frame that changed are told apart.
const MAX_CHANGED_AREAS: usize = 8;

/// How many bounds a frame may search for, besides one for every two bounds in it, before it
/// stops looking for them in the last frame.
const MAX_SEARCHES: usize = 64;

/// A bounds and what is known about it in its frame.
#[derive(Clone, Copy, Debug)]
pub(super) struct OrderedBounds {
    pub(super) bounds: NodeBounds,
    pub(super) ordering: u32,
    pub(super) kind: PrimitiveKind,
    pub(super) max_shared_kind: PrimitiveKind,
    /// Whether an earlier bounds with a key at least as great contains this one. Any query
    /// that intersects this one also intersects the other, so this one decides nothing.
    pub(super) is_covered: bool,
}

impl OrderedBounds {
    fn key(&self) -> Key {
        Key::new(self.ordering, self.kind)
    }

    #[inline(always)]
    fn is_same(
        &self,
        bounds: &NodeBounds,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> bool {
        let edges = |bounds: &NodeBounds| [bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y];
        edges(&self.bounds) == edges(bounds)
            && self.kind == kind
            && self.max_shared_kind == max_shared_kind
    }
}

/// The bounds of the last frame of a scene and of this one, in the order they were inserted.
///
/// An ordering depends only on the earlier bounds that intersect the new one. Most of a
/// window looks the same from one frame to the next, so most orderings are known without
/// a search.
#[derive(Debug, Default)]
pub(super) struct OrderHistory {
    pub(super) last_frame: Vec<OrderedBounds>,
    pub(super) this_frame: Vec<OrderedBounds>,
    /// The place in `last_frame` after the bounds that was found there last.
    next: usize,
    /// How many bounds of this frame weren't found since then.
    missed: usize,
    /// Areas that cover every bounds before `next` that was added, removed or reordered.
    changed: Vec<NodeBounds>,
    /// The place in `this_frame` after the bounds in the last of these areas.
    changed_until: usize,
    /// How many bounds of this frame were searched for.
    searched: usize,
    /// How many bounds of this frame are in the index, or never decide a query.
    pub(super) indexed: usize,
    /// How many bounds of this frame the queries looked at without the index.
    pub(super) scanned: usize,
}

impl OrderHistory {
    pub(super) fn start_frame(&mut self) {
        std::mem::swap(&mut self.last_frame, &mut self.this_frame);
        self.this_frame.clear();
        self.next = 0;
        self.missed = 0;
        self.changed.clear();
        self.searched = 0;
        self.indexed = 0;
        self.scanned = 0;

        // Keep the buffer for similar frames, but not after a much larger one.
        let used = self.last_frame.len();
        if used < self.this_frame.capacity() / 4 {
            self.this_frame.shrink_to(used * 2);
        }
    }

    /// Finds the next bounds of this frame in the last one.
    #[inline(always)]
    pub(super) fn find(
        &mut self,
        bounds: &NodeBounds,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> Option<OrderedBounds> {
        let expected = self.last_frame.get(self.next)?;
        if self.missed == 0 && expected.is_same(bounds, kind, max_shared_kind) {
            self.next += 1;
            return Some(*expected);
        }
        self.find_moved(bounds, kind, max_shared_kind)
    }

    #[cold]
    #[inline(never)]
    fn find_moved(
        &mut self,
        bounds: &NodeBounds,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> Option<OrderedBounds> {
        // Bounds were added before the next one, or removed, or others took their place.
        // The longer nothing is found, the less it is worth to look at every bounds.
        let reach = match self.missed {
            0..4 => 4,
            missed if missed % 8 == 4 => 32,
            _ => 0,
        };
        let start = self.next + self.missed.saturating_sub(reach / 2);
        let Some(found) = std::iter::once(self.next)
            .chain(start..start + reach)
            .take_while(|index| *index < self.last_frame.len())
            .find(|index| self.last_frame[*index].is_same(bounds, kind, max_shared_kind))
        else {
            self.missed += 1;
            return None;
        };

        let first_added = self.this_frame.len() - self.missed;
        let mut added = &self.this_frame[first_added..];
        let mut removed = &self.last_frame[self.next..found];
        // Leave out what was the same but wasn't looked for.
        while let ([other_added @ .., new], [other_removed @ .., old]) = (added, removed)
            && old.is_same(&new.bounds, new.kind, new.max_shared_kind)
            && old.ordering == new.ordering
        {
            (added, removed) = (other_added, other_removed);
        }
        let changed = added.iter().chain(removed).map(|inserted| inserted.bounds);
        if let Some(area) = changed.reduce(|a, b| a.union(&b)) {
            self.mark_changed(area, first_added);
        }
        self.next = found + 1;
        self.missed = 0;
        Some(self.last_frame[found])
    }

    /// Whether a bounds that was found in the last frame keeps its ordering.
    #[inline(always)]
    pub(super) fn keeps_ordering(&self, bounds: &NodeBounds) -> bool {
        // The first bounds goes to the index, so the tree sees that the frame has begun.
        !self.this_frame.is_empty() && !self.changed.iter().any(|area| area.intersects(bounds))
    }

    /// Adds the area of the bounds of this frame from `first` on.
    fn mark_changed(&mut self, area: NodeBounds, first: usize) {
        let is_full = self.changed.len() == MAX_CHANGED_AREAS;
        match self.changed.last_mut() {
            Some(last) if is_full || first <= self.changed_until => *last = last.union(&area),
            _ => self.changed.push(area),
        }
        self.changed_until = self.this_frame.len();
    }

    /// Adds a bounds that was searched for, and what it was in the last frame. Returns whether
    /// it goes to the index, which has all bounds before it then.
    pub(super) fn push_searched(
        &mut self,
        inserted: OrderedBounds,
        last: Option<OrderedBounds>,
    ) -> bool {
        let index = self.this_frame.len();
        self.this_frame.push(inserted);
        if last.is_some_and(|last| last.ordering != inserted.ordering) {
            self.mark_changed(inserted.bounds, index);
        }
        self.searched += 1;
        if self.searched > index / 2 + MAX_SEARCHES {
            self.last_frame.clear();
        }
        let is_next = self.indexed == index;
        self.indexed += usize::from(is_next);
        is_next && !inserted.is_covered
    }

    /// Whether looking at every bounds costs less than bringing the index up to date.
    #[inline(always)]
    pub(super) fn is_scanned(&self) -> bool {
        let inserted = self.this_frame.len();
        self.indexed < inserted && self.scanned <= inserted * MAX_SCANS
    }

    /// The greatest key among the bounds of this frame that intersect with the query.
    pub(super) fn find_max_key(&mut self, query: &NodeBounds) -> Option<(Key, WinnerLocation)> {
        self.scanned += self.this_frame.len();
        let mut best_key = Key::MIN;
        let mut best_index = None;
        for (index, inserted) in self.this_frame.iter().enumerate().rev() {
            if inserted.is_covered {
                continue;
            }
            let key = inserted.key();
            if key > best_key && inserted.bounds.intersects(query) {
                best_key = key;
                best_index = Some(index);
            }
        }
        best_index.map(|index| (best_key, WinnerLocation::History { index }))
    }
}

impl BoundsTree {
    /// Adds the bounds that no query needed there until now to the index.
    pub(super) fn index_history(&mut self) {
        for index in self.history.indexed..self.history.this_frame.len() {
            let inserted = self.history.this_frame[index];
            if !inserted.is_covered {
                self.store(inserted.bounds, inserted.key());
            }
        }
        self.history.indexed = self.history.this_frame.len();
    }
}
