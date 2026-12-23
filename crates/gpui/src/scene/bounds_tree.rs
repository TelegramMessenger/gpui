use crate::{
    Bounds, ScaledPixels,
    scene::{BufferRetention, PaintCustom, PrimitiveKind, Quad, shrink_vec},
};
use gpui_util::canonical_float_bits;
use smallvec::SmallVec;
use std::cmp::{self, Ordering};

/// Maximum entries per page. Eight lanes of each coordinate fit in two 16-byte
/// aligned vectors for 32-bit coordinates.
const PAGE_CAPACITY: usize = 8;

/// When a full page receives a ninth entry, this many entries stay in the
/// original page and the rest move to a new sibling page.
const SPLIT_LEFT_LEN: usize = 4;

/// Bounds are stored in separate trees by size relative to everything inserted
/// so far, so that large bounds don't inflate the pages holding small ones.
const TIER_COUNT: usize = 3;
const LARGE_TIER_MIN_FRACTION: f32 = 0.25;
const MEDIUM_TIER_MIN_FRACTION: f32 = 0.0625;

/// How many pages of a [`PaintOrderIndex`] a query may visit on average before
/// the size tiers replace it.
const MAX_PAINT_ORDER_VISITS: usize = 8;

/// Enough levels of a [`PaintOrderIndex`] for more bounds than fit in memory.
const MAX_PAINT_ORDER_LEVELS: usize = 16;

/// Maps between `f32` bits and integers ordered exactly like
/// [`f32::total_cmp`]. The mapping is its own inverse.
///
/// As `i32`, negative floats already sort below non-negative ones, but in
/// reverse order; flipping their low 31 bits corrects that.
#[inline]
fn total_order_bits(bits: i32) -> i32 {
    bits ^ (((bits >> 31) as u32 >> 1) as i32)
}

#[inline]
fn encode_scaled_pixels(value: ScaledPixels) -> i32 {
    // Match ScaledPixels::cmp so edges at -0.0 and 0.0 touch rather than overlap.
    total_order_bits(canonical_float_bits(value.0) as i32)
}

#[inline]
fn decode_scaled_pixels(key: i32) -> f32 {
    f32::from_bits(total_order_bits(key) as u32)
}

fn clamped_extent(min: f32, max: f32) -> f32 {
    let extent = max - min;
    if extent > 0.0 { extent } else { 0.0 }
}

/// The approximate length from `min` to `max`, or zero if `max` isn't greater.
/// Only used to decide where bounds are stored.
fn heuristic_extent(min: i32, max: i32) -> f32 {
    clamped_extent(decode_scaled_pixels(min), decode_scaled_pixels(max))
}

/// The approximate midpoint of `min` and `max`. Only used to decide where
/// bounds are stored.
fn heuristic_center(min: i32, max: i32) -> f32 {
    decode_scaled_pixels(min) * 0.5 + decode_scaled_pixels(max) * 0.5
}

/// A spatial tree optimized for finding the maximum key among intersecting bounds.
///
/// This is specifically designed for assigning z-order to overlapping UI elements.
/// Each bounds has an ordering and a kind; bounds sharing an ordering are drawn in
/// the order of their kinds.
///
/// Bounds go to a [`PaintOrderIndex`], which is cheap to fill. If queries have to
/// visit many of its pages, a paged R-tree replaces it for the rest of the frame.
///
/// Every page of the R-tree stores its entries' bounds in structure-of-arrays lanes along with
/// their keys sorted ascending, so searches can scan from the highest key down and
/// stop as soon as no remaining entry can improve on the best match. Within each
/// size tier, all leaf pages are at the same depth.
///
/// Bounds that can never affect a future query result are not stored: a new
/// bounds contained in an intersecting bounds with an equal or greater key is
/// dropped, and in the R-tree a stored bounds contained in a new bounds with an
/// equal or greater key is overwritten by it.
///
/// Tiers, split axes and subtree choice only affect speed, never orderings.
/// Search pruning requires each internal slot's key to equal its child's
/// maximum key exactly, though its bounds may be looser.
#[derive(Debug, Default)]
pub(super) struct BoundsTree {
    /// Before an overlap can affect ordering, keep just the bounds of the
    /// initial run. Short runs in mixed scenes stay inline.
    pending: SmallVec<[Bounds<ScaledPixels>; 2]>,
    pending_kind: PrimitiveKind,
    /// The next expected bounds once a second pass over the same geometry starts.
    next_repeat: Option<usize>,
    paint_order: PaintOrderIndex,
    /// Whether the bounds are in `tiers` and not in `paint_order`.
    uses_tiers: bool,
    /// From largest to smallest bounds.
    tiers: [PageTree; TIER_COUNT],
    /// The union of every bounds in `tiers`.
    scene_bounds: Option<NodeBounds>,
    /// Cached tier half-perimeter thresholds derived from `scene_bounds`.
    scene_large_threshold: f32,
    scene_medium_threshold: f32,
    /// The bounds and key of a stored bounds with the greatest key, which answers
    /// any query that intersects it without searching.
    max_leaf: Option<(NodeBounds, Key)>,
    /// Reusable stack of the internal pages and slots visited while inserting.
    insert_path: Vec<PathStep>,
    /// Internal pages with intersecting children still to visit.
    search_stack: Vec<(usize, u8)>,
    frame_peak_insert_path: usize,
    frame_peak_search_stack: usize,
    insert_path_retention: BufferRetention,
    search_stack_retention: BufferRetention,
}

#[derive(Debug, Default)]
struct PageTree {
    leaf_pages: Vec<LeafPage>,
    internal_pages: Vec<InternalPage>,
    leaf_retention: BufferRetention,
    internal_retention: BufferRetention,
    root: Option<NodeId>,
    /// The union of every bounds in this tree, valid when `root` is set.
    root_bounds: NodeBounds,
    /// The greatest key in this tree, valid when `root` is set.
    root_max_key: Key,
}

/// The ordering of a bounds in the high bits, then its kind, which orders the
/// bounds that share an ordering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Key(u64);

impl Key {
    /// Orderings start at 1, so this compares below every stored key.
    const MIN: Key = Key(0);

    fn new(ordering: u32, kind: PrimitiveKind) -> Self {
        debug_assert!(
            (kind as u64) < 1 << 8,
            "{kind:?} doesn't fit in the kind bits"
        );
        Self((u64::from(ordering) << 8) | kind as u64)
    }

    fn ordering(self) -> u32 {
        (self.0 >> 8) as u32
    }

    #[inline(always)]
    fn kind(self) -> u8 {
        self.0 as u8
    }
}

/// Identifies a leaf page or an internal page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeId(u32);

enum PageIndex {
    Leaf(usize),
    Internal(usize),
}

impl NodeId {
    const LEAF_PAGE_BIT: u32 = 1 << 31;

    fn leaf_page(index: usize) -> Self {
        debug_assert!(
            index < Self::LEAF_PAGE_BIT as usize,
            "page index {index} collides with the leaf page bit"
        );
        Self(index as u32 | Self::LEAF_PAGE_BIT)
    }

    fn internal_page(index: usize) -> Self {
        debug_assert!(
            index < Self::LEAF_PAGE_BIT as usize,
            "page index {index} collides with the leaf page bit"
        );
        Self(index as u32)
    }

    fn is_leaf_page(self) -> bool {
        self.0 & Self::LEAF_PAGE_BIT != 0
    }

    fn index(self) -> usize {
        (self.0 & !Self::LEAF_PAGE_BIT) as usize
    }

    fn page_index(self) -> PageIndex {
        if self.is_leaf_page() {
            PageIndex::Leaf(self.index())
        } else {
            PageIndex::Internal(self.index())
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PathStep {
    page_index: usize,
    slot: usize,
}

/// Bounds stored as encoded corners.
///
/// Coordinates are encoded by [`encode_scaled_pixels`] so comparisons match
/// `ScaledPixels`'s `Ord`. Empty bounds are skipped before insertion, and
/// corners are not reordered, so `intersects` agrees with [`Bounds::intersects`]
/// for every non-empty input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeBounds {
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
}

impl NodeBounds {
    #[inline(always)]
    fn from_bounds(bounds: &Bounds<ScaledPixels>) -> Self {
        let max_x = bounds.origin.x + bounds.size.width;
        let max_y = bounds.origin.y + bounds.size.height;
        Self {
            min_x: encode_scaled_pixels(bounds.origin.x),
            min_y: encode_scaled_pixels(bounds.origin.y),
            max_x: encode_scaled_pixels(max_x),
            max_y: encode_scaled_pixels(max_y),
        }
    }

    fn heuristic_half_perimeter(&self) -> f32 {
        heuristic_extent(self.min_x, self.max_x) + heuristic_extent(self.min_y, self.max_y)
    }

    #[inline]
    fn intersects(&self, other: &Self) -> bool {
        self.min_x < other.max_x
            && self.max_x > other.min_x
            && self.min_y < other.max_y
            && self.max_y > other.min_y
    }

    /// Whenever this holds, every bounds that intersects `inner` also intersects
    /// `self`, regardless of the sign of either size.
    #[inline]
    fn contains(&self, inner: &Self) -> bool {
        self.min_x <= inner.min_x
            && inner.max_x <= self.max_x
            && self.min_y <= inner.min_y
            && inner.max_y <= self.max_y
    }

    #[inline]
    fn union(&self, other: &Self) -> Self {
        Self {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }
}

#[derive(Clone, Debug)]
#[repr(C, align(16))]
struct BoundsLanes {
    min_x: [i32; PAGE_CAPACITY],
    min_y: [i32; PAGE_CAPACITY],
    max_x: [i32; PAGE_CAPACITY],
    max_y: [i32; PAGE_CAPACITY],
}

impl BoundsLanes {
    fn new() -> Self {
        Self {
            min_x: [0; PAGE_CAPACITY],
            min_y: [0; PAGE_CAPACITY],
            max_x: [0; PAGE_CAPACITY],
            max_y: [0; PAGE_CAPACITY],
        }
    }

    fn get(&self, slot: usize) -> NodeBounds {
        NodeBounds {
            min_x: self.min_x[slot],
            min_y: self.min_y[slot],
            max_x: self.max_x[slot],
            max_y: self.max_y[slot],
        }
    }

    fn set(&mut self, slot: usize, bounds: NodeBounds) {
        self.min_x[slot] = bounds.min_x;
        self.min_y[slot] = bounds.min_y;
        self.max_x[slot] = bounds.max_x;
        self.max_y[slot] = bounds.max_y;
    }

    /// Returns a bit per slot, including unused slots, set when the slot
    /// intersects `query`.
    #[inline(always)]
    fn intersection_mask(&self, query: &NodeBounds) -> u8 {
        let mut mask = 0u8;
        // Non-short-circuiting `&` keeps this loop branch-free so it can be
        // vectorized across all lanes.
        for slot in 0..PAGE_CAPACITY {
            let hit = (self.min_x[slot] < query.max_x)
                & (self.min_y[slot] < query.max_y)
                & (self.max_x[slot] > query.min_x)
                & (self.max_y[slot] > query.min_y);
            mask |= (hit as u8) << slot;
        }
        mask
    }

    #[inline(always)]
    fn slot_contains(&self, slot: usize, inner: &NodeBounds) -> bool {
        self.min_x[slot] <= inner.min_x
            && inner.max_x <= self.max_x[slot]
            && self.min_y[slot] <= inner.min_y
            && inner.max_y <= self.max_y[slot]
    }
}

/// An entry being moved into a page.
#[derive(Clone, Copy, Debug)]
struct Entry<Child> {
    bounds: NodeBounds,
    key: Key,
    child: Child,
}

/// Up to [`PAGE_CAPACITY`] entries, sorted ascending by key.
///
/// Never empty, since splits leave entries on both sides and nothing is removed.
///
/// In a leaf page, each entry is a stored bounds and its key. In an internal
/// page, each entry is a child page with the union of its bounds and its
/// maximum key.
#[derive(Clone, Debug)]
struct Page<Child> {
    lanes: BoundsLanes,
    keys: [Key; PAGE_CAPACITY],
    children: [Child; PAGE_CAPACITY],
    len: u8,
}

type LeafPage = Page<()>;
type InternalPage = Page<NodeId>;

impl<Child: Copy + Default> Page<Child> {
    fn new() -> Self {
        Self {
            lanes: BoundsLanes::new(),
            keys: [Key::MIN; PAGE_CAPACITY],
            children: [Child::default(); PAGE_CAPACITY],
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len as usize
    }

    fn is_full(&self) -> bool {
        self.len() == PAGE_CAPACITY
    }

    fn max_key(&self) -> Key {
        self.keys[self.len() - 1]
    }

    /// Bits of the slots that `query` intersects, excluding unused slots.
    #[inline(always)]
    fn intersection_mask(&self, query: &NodeBounds) -> u8 {
        let used_slots = ((1u16 << self.len) - 1) as u8;
        self.lanes.intersection_mask(query) & used_slots
    }

    #[cfg(test)]
    fn bounds(&self) -> NodeBounds {
        let mut bounds = self.lanes.get(0);
        for slot in 1..self.len() {
            bounds = bounds.union(&self.lanes.get(slot));
        }
        bounds
    }

    #[inline(always)]
    fn copy_slot(&mut self, src: usize, dst: usize) {
        self.lanes.min_x[dst] = self.lanes.min_x[src];
        self.lanes.min_y[dst] = self.lanes.min_y[src];
        self.lanes.max_x[dst] = self.lanes.max_x[src];
        self.lanes.max_y[dst] = self.lanes.max_y[src];
        self.keys[dst] = self.keys[src];
        self.children[dst] = self.children[src];
    }

    #[inline(always)]
    fn write_slot(&mut self, slot: usize, bounds: NodeBounds, key: Key, child: Child) {
        self.lanes.set(slot, bounds);
        self.keys[slot] = key;
        self.children[slot] = child;
    }

    #[inline(never)]
    fn shift_slot_down(&mut self, mut slot: usize, bounds: NodeBounds, key: Key, child: Child) {
        loop {
            self.copy_slot(slot - 1, slot);
            slot -= 1;
            if slot == 0 || self.keys[slot - 1] <= key {
                break;
            }
        }
        self.write_slot(slot, bounds, key, child);
    }

    #[inline(never)]
    fn shift_slot_up(&mut self, mut slot: usize, bounds: NodeBounds, key: Key, child: Child) {
        let len = self.len();
        loop {
            self.copy_slot(slot + 1, slot);
            slot += 1;
            if slot + 1 >= len || self.keys[slot + 1] >= key {
                break;
            }
        }
        self.write_slot(slot, bounds, key, child);
    }

    #[inline(always)]
    fn update_slot(&mut self, slot: usize, bounds: NodeBounds, key: Key) {
        if slot > 0 && self.keys[slot - 1] > key {
            self.shift_slot_down(slot, bounds, key, self.children[slot]);
        } else if slot + 1 < self.len() && self.keys[slot + 1] < key {
            self.shift_slot_up(slot, bounds, key, self.children[slot]);
        } else {
            self.lanes.set(slot, bounds);
            self.keys[slot] = key;
        }
    }

    #[inline(always)]
    fn update_slot_increasing(&mut self, slot: usize, bounds: NodeBounds, key: Key) {
        if slot + 1 < self.len() && self.keys[slot + 1] < key {
            self.shift_slot_up(slot, bounds, key, self.children[slot]);
        } else {
            self.lanes.set(slot, bounds);
            self.keys[slot] = key;
        }
    }

    #[inline(always)]
    fn push(&mut self, entry: Entry<Child>) {
        debug_assert!(!self.is_full());
        let slot = self.len();
        self.len += 1;
        if slot > 0 && self.keys[slot - 1] > entry.key {
            self.shift_slot_down(slot, entry.bounds, entry.key, entry.child);
        } else {
            self.write_slot(slot, entry.bounds, entry.key, entry.child);
        }
    }

    /// Splits this full page and `extra` along the longer axis of their union,
    /// keeping [`SPLIT_LEFT_LEN`] entries here and returning the rest as a new page.
    #[cold]
    #[inline(never)]
    fn split(&mut self, extra: Entry<Child>) -> (Self, NodeBounds, NodeBounds) {
        debug_assert!(self.is_full());
        let lanes = &self.lanes;
        let mut umin_x = extra.bounds.min_x;
        let mut umin_y = extra.bounds.min_y;
        let mut umax_x = extra.bounds.max_x;
        let mut umax_y = extra.bounds.max_y;
        for slot in 0..PAGE_CAPACITY {
            umin_x = umin_x.min(lanes.min_x[slot]);
            umin_y = umin_y.min(lanes.min_y[slot]);
            umax_x = umax_x.max(lanes.max_x[slot]);
            umax_y = umax_y.max(lanes.max_y[slot]);
        }
        let width = heuristic_extent(umin_x, umax_x);
        let height = heuristic_extent(umin_y, umax_y);
        let split_along_x = height.partial_cmp(&width) != Some(Ordering::Greater);

        let (mins, maxs, extra_min, extra_max) = if split_along_x {
            (
                &lanes.min_x,
                &lanes.max_x,
                extra.bounds.min_x,
                extra.bounds.max_x,
            )
        } else {
            (
                &lanes.min_y,
                &lanes.max_y,
                extra.bounds.min_y,
                extra.bounds.max_y,
            )
        };
        let mut ordered = [0u32; PAGE_CAPACITY];
        for slot in 0..PAGE_CAPACITY {
            let center = heuristic_center(mins[slot], maxs[slot]);
            ordered[slot] = (total_order_bits(center.to_bits() as i32) as u32) ^ 0x8000_0000;
        }
        let extra_center = heuristic_center(extra_min, extra_max);
        let extra_ord = (total_order_bits(extra_center.to_bits() as i32) as u32) ^ 0x8000_0000;

        let mut ranked = [0u64; PAGE_CAPACITY + 1];
        for slot in 0..PAGE_CAPACITY {
            ranked[slot] = (u64::from(ordered[slot]) << 4) | (slot as u64);
        }
        ranked[PAGE_CAPACITY] = (u64::from(extra_ord) << 4) | (PAGE_CAPACITY as u64);

        // Select the SPLIT_LEFT_LEN smallest centers (ties broken by original slot,
        // matching stable insertion sort with f32::total_cmp).
        for i in 0..SPLIT_LEFT_LEN {
            for j in (i + 1)..(PAGE_CAPACITY + 1) {
                if ranked[j] < ranked[i] {
                    ranked.swap(i, j);
                }
            }
        }
        let mut left_mask = 0u16;
        for &r in &ranked[..SPLIT_LEFT_LEN] {
            left_mask |= 1u16 << (r & 0xf);
        }

        // Slots 0..PAGE_CAPACITY are already sorted by key, so partitioning them
        // in ascending slot order keeps both pages sorted with only one push for `extra`.
        let mut sibling = Self::new();
        let mut left_len = 0usize;
        let mut right_len = 0usize;
        let mut left_bounds = NodeBounds {
            min_x: i32::MAX,
            min_y: i32::MAX,
            max_x: i32::MIN,
            max_y: i32::MIN,
        };
        let mut right_bounds = left_bounds;
        for slot in 0..PAGE_CAPACITY {
            let b = self.lanes.get(slot);
            let k = self.keys[slot];
            let c = self.children[slot];
            if (left_mask & (1u16 << slot)) != 0 {
                if left_len != slot {
                    self.write_slot(left_len, b, k, c);
                }
                left_bounds = left_bounds.union(&b);
                left_len += 1;
            } else {
                sibling.write_slot(right_len, b, k, c);
                right_bounds = right_bounds.union(&b);
                right_len += 1;
            }
        }
        self.len = left_len as u8;
        sibling.len = right_len as u8;
        if (left_mask & (1u16 << PAGE_CAPACITY)) != 0 {
            self.push(extra);
            left_bounds = left_bounds.union(&extra.bounds);
        } else {
            sibling.push(extra);
            right_bounds = right_bounds.union(&extra.bounds);
        }
        (sibling, left_bounds, right_bounds)
    }
}

impl LeafPage {
    /// Finds a stored bounds that `bounds` with `key` makes redundant.
    ///
    /// Best effort: other pages aren't checked and only the first match is
    /// replaced, so redundant bounds can remain.
    #[inline(always)]
    fn subsumed_slot(&self, bounds: &NodeBounds, key: Key) -> Option<usize> {
        let mut mask = 0u8;
        for slot in 0..PAGE_CAPACITY {
            let hit = (bounds.min_x <= self.lanes.min_x[slot])
                & (self.lanes.max_x[slot] <= bounds.max_x)
                & (bounds.min_y <= self.lanes.min_y[slot])
                & (self.lanes.max_y[slot] <= bounds.max_y);
            mask |= (hit as u8) << slot;
        }
        // Slots ascend by key. If the first contained entry is too new,
        // all later matches are too, and unused slots follow the live ones.
        let slot = mask.trailing_zeros() as usize;
        (slot < self.len() && self.keys[slot] <= key).then_some(slot)
    }

    #[inline(always)]
    fn scan(&self, tier: usize, page_index: usize, query: &NodeBounds, best: &mut SearchResult) {
        debug_assert!(self.max_key() > best.key);
        let mask = self.intersection_mask(query);
        if mask == 0 {
            return;
        }
        // Keys ascend with slots, so the highest set bit has the greatest key.
        let slot = highest_slot(mask);
        if self.keys[slot] > best.key {
            best.key = self.keys[slot];
            best.location = Some(WinnerLocation::Leaf {
                tier: tier as u8,
                page_index: page_index as u32,
                slot: slot as u8,
            });
        }
    }
}

impl InternalPage {
    #[inline(always)]
    fn choose_subtree_lanes<const N: usize>(
        &self,
        bounds: &NodeBounds,
        [bx0, by0, bx1, by1]: [f32; 4],
    ) -> usize {
        let lanes = &self.lanes;
        let mut ordered_enlargements = [0u32; N];
        let mut hp_bits = [0u32; N];
        for slot in 0..N {
            let lx0 = decode_scaled_pixels(lanes.min_x[slot]);
            let ly0 = decode_scaled_pixels(lanes.min_y[slot]);
            let lx1 = decode_scaled_pixels(lanes.max_x[slot]);
            let ly1 = decode_scaled_pixels(lanes.max_y[slot]);
            let hp = clamped_extent(lx0, lx1) + clamped_extent(ly0, ly1);
            let ux0 = if lanes.min_x[slot] < bounds.min_x {
                lx0
            } else {
                bx0
            };
            let ux1 = if lanes.max_x[slot] > bounds.max_x {
                lx1
            } else {
                bx1
            };
            let uy0 = if lanes.min_y[slot] < bounds.min_y {
                ly0
            } else {
                by0
            };
            let uy1 = if lanes.max_y[slot] > bounds.max_y {
                ly1
            } else {
                by1
            };
            let e = clamped_extent(ux0, ux1) + clamped_extent(uy0, uy1) - hp;
            // Adding +0.0 turns -0.0 into +0.0 in round-to-nearest-even without branching.
            let bits = (e + 0.0).to_bits() as i32;
            let ordered = (total_order_bits(bits) as u32) ^ 0x8000_0000;
            // Map every NaN (including negative NaN from inf - inf) to u32::MAX, strictly above +inf.
            ordered_enlargements[slot] = if e.is_nan() { u32::MAX } else { ordered };
            hp_bits[slot] = hp.to_bits();
        }
        if ordered_enlargements[0] == u32::MAX {
            return 0;
        }
        let len = self.len().min(N);
        let mut best_slot = 0;
        let mut best_rank = (u64::from(ordered_enlargements[0]) << 32) | u64::from(hp_bits[0]);
        for slot in 1..len {
            let rank = (u64::from(ordered_enlargements[slot]) << 32) | u64::from(hp_bits[slot]);
            if rank < best_rank {
                best_rank = rank;
                best_slot = slot;
            }
        }
        best_slot
    }

    #[inline(always)]
    fn choose_subtree(&self, bounds: &NodeBounds, bounds_f: [f32; 4]) -> usize {
        if self.len <= 4 {
            self.choose_subtree_lanes::<4>(bounds, bounds_f)
        } else {
            self.choose_subtree_lanes::<PAGE_CAPACITY>(bounds, bounds_f)
        }
    }
}

#[inline(always)]
fn highest_slot(mask: u8) -> usize {
    debug_assert_ne!(mask, 0, "callers skip pages with no intersecting slots");
    (31 - (mask as u32).leading_zeros()) as usize
}

/// Where the bounds with the greatest intersecting key is stored.
#[derive(Clone, Copy, Debug)]
enum WinnerLocation {
    MaxLeaf,
    Backdrop,
    PaintOrder { page_index: u32, slot: u8 },
    Leaf { tier: u8, page_index: u32, slot: u8 },
}

struct SearchResult {
    key: Key,
    location: Option<WinnerLocation>,
}

/// Bounds in the order they were painted, eight to a page, below pages that hold
/// the union and the greatest key of eight pages each.
///
/// Elements that are painted one after the other are usually close to each other,
/// so the pages are compact without choosing a place for each bounds.
#[derive(Debug)]
struct PaintOrderIndex {
    /// A bounds that is kept out of the pages, until one that contains it takes
    /// its place. This is usually the background of the window, which would
    /// otherwise make every query visit its page.
    backdrop: Option<(NodeBounds, Key)>,
    /// Union of bounds across all completed pages in `levels[0]`.
    indexed_bounds: NodeBounds,
    /// Greatest key across all completed pages in `levels[0]`.
    indexed_max_key: Key,
    /// Pages of single bounds in `levels[0]`, then each summary level above
    /// (covering completed pages only).
    levels: Vec<PaintOrderLevel>,
    /// Total number of bounds in `levels[0]`.
    len: usize,
    /// Number of completed `levels[0]` pages summarized in `levels[1..]`.
    indexed_pages: usize,
    /// How many pages the queries visited.
    visits: usize,
}

impl Default for PaintOrderIndex {
    fn default() -> Self {
        Self {
            backdrop: None,
            indexed_bounds: NodeBounds {
                min_x: i32::MAX,
                min_y: i32::MAX,
                max_x: i32::MIN,
                max_y: i32::MIN,
            },
            indexed_max_key: Key::MIN,
            levels: Vec::new(),
            len: 0,
            indexed_pages: 0,
            visits: 0,
        }
    }
}

#[derive(Debug, Default)]
struct PaintOrderLevel {
    pages: Vec<PaintOrderPage>,
    retention: BufferRetention,
}

/// Unlike in a [`Page`], the keys aren't sorted.
#[derive(Debug)]
struct PaintOrderPage {
    lanes: BoundsLanes,
    keys: [Key; PAGE_CAPACITY],
}

impl PaintOrderPage {
    /// A page whose slots intersect nothing.
    fn new() -> Self {
        Self {
            lanes: BoundsLanes {
                min_x: [i32::MAX; PAGE_CAPACITY],
                min_y: [i32::MAX; PAGE_CAPACITY],
                max_x: [i32::MIN; PAGE_CAPACITY],
                max_y: [i32::MIN; PAGE_CAPACITY],
            },
            keys: [Key::MIN; PAGE_CAPACITY],
        }
    }

    #[inline(always)]
    fn set(&mut self, slot: usize, bounds: NodeBounds, key: Key) {
        self.lanes.set(slot, bounds);
        self.keys[slot] = key;
    }

    #[inline(always)]
    fn include_changed(&mut self, slot: usize, bounds: &NodeBounds, key: Key) -> bool {
        let cur = self.lanes.get(slot);
        let cur_key = self.keys[slot];
        if key <= cur_key && cur.contains(bounds) {
            return false;
        }
        self.lanes.set(slot, cur.union(bounds));
        self.keys[slot] = cur_key.max(key);
        true
    }

    #[inline(always)]
    fn scan(
        &self,
        page_index: usize,
        query: &NodeBounds,
        max_key: Key,
        best: &mut SearchResult,
    ) -> bool {
        let mut mask = self.lanes.intersection_mask(query);
        while mask != 0 {
            let slot = highest_slot(mask);
            mask ^= 1u8 << slot;
            let key = self.keys[slot];
            if key > best.key {
                best.key = key;
                best.location = Some(WinnerLocation::PaintOrder {
                    page_index: page_index as u32,
                    slot: slot as u8,
                });
                if key == max_key {
                    return true;
                }
            }
        }
        false
    }
}

impl PaintOrderIndex {
    fn clear(&mut self) {
        for PaintOrderLevel { pages, retention } in &mut self.levels {
            let used = pages.len();
            pages.clear();
            shrink_vec(pages, retention, used);
        }
        self.backdrop = None;
        if self.indexed_pages != 0 {
            self.indexed_bounds = NodeBounds {
                min_x: i32::MAX,
                min_y: i32::MAX,
                max_x: i32::MIN,
                max_y: i32::MIN,
            };
            self.indexed_max_key = Key::MIN;
            self.indexed_pages = 0;
        }
        self.len = 0;
        self.visits = 0;
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.levels
            .iter()
            .map(|level| level.pages.capacity() * size_of::<PaintOrderPage>())
            .sum()
    }

    fn is_scattered(&self) -> bool {
        self.visits > (self.len + PAGE_CAPACITY) * MAX_PAINT_ORDER_VISITS
    }

    fn summarize_page(page: &PaintOrderPage) -> (NodeBounds, Key) {
        let mut bounds = page.lanes.get(0);
        let mut key = page.keys[0];
        for slot in 1..PAGE_CAPACITY {
            bounds = bounds.union(&page.lanes.get(slot));
            key = key.max(page.keys[slot]);
        }
        (bounds, key)
    }

    #[cold]
    #[inline(never)]
    fn push_new_leaf_page(&mut self, bounds: NodeBounds, key: Key) {
        if self.levels.is_empty() {
            self.levels.push(PaintOrderLevel::default());
        }
        let mut page = PaintOrderPage::new();
        page.set(0, bounds, key);
        self.levels[0].pages.push(page);
    }

    #[inline(never)]
    fn index_completed_page(&mut self, completed_page_index: usize) {
        let (bounds, key) = Self::summarize_page(&self.levels[0].pages[completed_page_index]);
        self.indexed_bounds = self.indexed_bounds.union(&bounds);
        self.indexed_max_key = self.indexed_max_key.max(key);
        self.indexed_pages = completed_page_index + 1;
        if completed_page_index == 0 {
            return;
        }
        let mut index = completed_page_index;
        for depth in 1.. {
            if depth == self.levels.len() {
                self.levels.push(PaintOrderLevel::default());
            }
            let (below, level) = self.levels.split_at_mut(depth);
            let pages = &mut level[0].pages;
            let slot = index & (PAGE_CAPACITY - 1);
            index >>= 3;
            if pages.is_empty() {
                let mut page = PaintOrderPage::new();
                let (b0, k0) = Self::summarize_page(&below[depth - 1].pages[0]);
                page.set(0, b0, k0);
                pages.push(page);
            }
            if index == pages.len() {
                pages.push(PaintOrderPage::new());
            }
            if depth == 1 {
                pages[index].set(slot, bounds, key);
            } else if !pages[index].include_changed(slot, &bounds, key) && pages.len() > 1 {
                return;
            }
            if pages.len() == 1 {
                return;
            }
        }
    }

    #[inline(always)]
    fn push(&mut self, bounds: NodeBounds, key: Key) {
        // Every query that intersects the old backdrop also intersects a bounds
        // that contains it, and that has a key at least as great.
        if self
            .backdrop
            .as_ref()
            .is_none_or(|(backdrop, max_key)| bounds.contains(backdrop) && key >= *max_key)
        {
            self.backdrop = Some((bounds, key));
            return;
        }

        let index = self.len;
        self.len = index + 1;
        let slot0 = index & (PAGE_CAPACITY - 1);
        let page_index = index >> 3;
        if slot0 == 0 {
            self.push_new_leaf_page(bounds, key);
            return;
        }
        self.levels[0].pages[page_index].set(slot0, bounds, key);
        if slot0 == PAGE_CAPACITY - 1 {
            self.index_completed_page(page_index);
        }
    }

    #[inline(always)]
    fn find_max_key(&mut self, query: &NodeBounds, max_key: Key) -> SearchResult {
        let mut best = SearchResult {
            key: Key::MIN,
            location: None,
        };
        if let Some((backdrop, key)) = &self.backdrop
            && backdrop.intersects(query)
        {
            best.key = *key;
            best.location = Some(WinnerLocation::Backdrop);
            if *key == max_key {
                return best;
            }
        }
        let mut visits = 0usize;
        if self.len & (PAGE_CAPACITY - 1) != 0 {
            let tail_index = self.len >> 3;
            visits += 1;
            if self.levels[0].pages[tail_index].scan(tail_index, query, max_key, &mut best) {
                self.visits += visits;
                return best;
            }
        }
        if self.indexed_max_key <= best.key || !self.indexed_bounds.intersects(query) {
            self.visits += visits;
            return best;
        }
        let n = self.indexed_pages;
        if n == 1 {
            visits += 1;
            self.levels[0].pages[0].scan(0, query, max_key, &mut best);
            self.visits += visits;
            return best;
        }

        let top = ((usize::BITS - 1 - (n - 1).leading_zeros()) as usize) / 3 + 1;
        let mut stack_page = [0u32; MAX_PAINT_ORDER_LEVELS];
        let mut stack_mask = [0u8; MAX_PAINT_ORDER_LEVELS];
        let mut stack_depth = [0u8; MAX_PAINT_ORDER_LEVELS];
        let mut stack_len = 0usize;
        let mut depth = top;
        let mut page_index = 0usize;
        let mut page = &self.levels[top].pages[0];
        let mut mask = page.lanes.intersection_mask(query);
        visits += 1;
        loop {
            if mask == 0 {
                if stack_len == 0 {
                    self.visits += visits;
                    return best;
                }
                stack_len -= 1;
                depth = stack_depth[stack_len] as usize;
                page_index = stack_page[stack_len] as usize;
                mask = stack_mask[stack_len];
                page = &self.levels[depth].pages[page_index];
                continue;
            }
            // The latest bounds are usually on top.
            let slot = highest_slot(mask);
            mask ^= 1u8 << slot;
            let key = page.keys[slot];
            if key <= best.key {
                continue;
            }
            let child_index = (page_index << 3) | slot;
            if depth == 1 {
                visits += 1;
                if self.levels[0].pages[child_index].scan(child_index, query, max_key, &mut best) {
                    self.visits += visits;
                    return best;
                }
                continue;
            }
            if mask != 0 {
                stack_depth[stack_len] = depth as u8;
                stack_page[stack_len] = page_index as u32;
                stack_mask[stack_len] = mask;
                stack_len += 1;
            }
            depth -= 1;
            page_index = child_index;
            page = &self.levels[depth].pages[page_index];
            mask = page.lanes.intersection_mask(query);
            visits += 1;
        }
    }
}

/// Области чтения фона. Нужны только на время отсечения.
#[derive(Default)]
pub(super) struct TargetReadIndex {
    tree: PageTree,
    built: bool,
    search_stack: Vec<(usize, u8)>,
}

impl TargetReadIndex {
    pub(super) fn overlaps_before(&mut self, readers: &[PaintCustom], quad: &Quad) -> bool {
        if quad.bounds.is_empty()
            || readers
                .first()
                .is_none_or(|first| first.order >= quad.order)
        {
            return false;
        }

        // PageTree ищет строго больший ключ. Инверсия порядка даёт строго более
        // раннее чтение даже при совпадающем порядке нескольких примитивов.
        if !self.built {
            self.built = true;
            let mut path = Vec::new();
            for custom in readers.iter().filter(|custom| custom.reads_target) {
                if custom.bounds.is_empty() {
                    continue;
                }
                let clipped = custom.bounds.intersect(&custom.content_mask.bounds);
                if clipped.is_empty() {
                    continue;
                }
                let raw = NodeBounds::from_bounds(&custom.bounds);
                let mut bounds = NodeBounds::from_bounds(&clipped);
                // Ограничиваем правый и нижний край исходными границами на случай округления.
                bounds.max_x = bounds.max_x.min(raw.max_x);
                bounds.max_y = bounds.max_y.min(raw.max_y);
                self.tree.insert(
                    bounds,
                    Key::new(!custom.order, PrimitiveKind::Custom),
                    &mut path,
                );
            }
        }
        let mut best = SearchResult {
            key: Key::new(!quad.order, PrimitiveKind::Custom),
            location: None,
        };
        self.tree.search(
            0,
            &NodeBounds::from_bounds(&quad.bounds),
            &mut best,
            &mut self.search_stack,
            &mut 0,
        );
        best.location.is_some()
    }
}

/// A page that split while inserting, described for its parent.
struct Split {
    left: Entry<NodeId>,
    right: Entry<NodeId>,
}

impl PageTree {
    fn clear(&mut self) {
        let leaf_used = self.leaf_pages.len();
        let internal_used = self.internal_pages.len();
        self.leaf_pages.clear();
        self.internal_pages.clear();
        self.root = None;
        shrink_vec(&mut self.leaf_pages, &mut self.leaf_retention, leaf_used);
        shrink_vec(
            &mut self.internal_pages,
            &mut self.internal_retention,
            internal_used,
        );
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.leaf_pages.capacity() * size_of::<LeafPage>()
            + self.internal_pages.capacity() * size_of::<InternalPage>()
    }

    #[inline(always)]
    fn search(
        &self,
        tier: usize,
        query: &NodeBounds,
        best: &mut SearchResult,
        search_stack: &mut Vec<(usize, u8)>,
        peak_search_stack: &mut usize,
    ) {
        let Some(root) = self.root else {
            return;
        };
        if self.root_max_key <= best.key || !self.root_bounds.intersects(query) {
            return;
        }
        let mut page_index = match root.page_index() {
            PageIndex::Leaf(page_index) => {
                self.leaf_pages[page_index].scan(tier, page_index, query, best);
                return;
            }
            PageIndex::Internal(index) => index,
        };
        let mut max_depth = 0usize;
        let mut mask = self.internal_pages[page_index].intersection_mask(query);
        'search: loop {
            if mask != 0 {
                let page = &self.internal_pages[page_index];
                if page.children[0].is_leaf_page() {
                    loop {
                        let slot = highest_slot(mask);
                        if page.keys[slot] <= best.key {
                            break;
                        }
                        let index = page.children[slot].index();
                        self.leaf_pages[index].scan(tier, index, query, best);
                        mask ^= 1u8 << slot;
                        if mask == 0 {
                            break;
                        }
                    }
                } else {
                    let slot = highest_slot(mask);
                    if page.keys[slot] > best.key {
                        mask ^= 1u8 << slot;
                        let child_index = page.children[slot].index();
                        if mask != 0 && page.keys[highest_slot(mask)] > best.key {
                            search_stack.push((page_index, mask));
                            max_depth = max_depth.max(search_stack.len());
                        }
                        page_index = child_index;
                        mask = self.internal_pages[child_index].intersection_mask(query);
                        continue 'search;
                    }
                }
            }
            if best.key == self.root_max_key {
                search_stack.clear();
                *peak_search_stack = (*peak_search_stack).max(max_depth);
                return;
            }
            let Some(parent) = search_stack.pop() else {
                *peak_search_stack = (*peak_search_stack).max(max_depth);
                return;
            };
            (page_index, mask) = parent;
        }
    }

    #[cold]
    #[inline(never)]
    fn insert_root(&mut self, bounds: NodeBounds, key: Key) {
        let mut page = LeafPage::new();
        page.push(Entry {
            bounds,
            key,
            child: (),
        });
        self.root = Some(NodeId::leaf_page(self.leaf_pages.len()));
        self.root_bounds = bounds;
        self.root_max_key = key;
        self.leaf_pages.push(page);
    }

    #[inline(always)]
    fn update_ancestors(&mut self, path: &[PathStep], bounds: NodeBounds, key: Key) {
        for &PathStep { page_index, slot } in path.iter().rev() {
            let page = &mut self.internal_pages[page_index];
            if key <= page.keys[slot] {
                if page.lanes.slot_contains(slot, &bounds) {
                    break;
                }
                page.lanes.set(slot, page.lanes.get(slot).union(&bounds));
            } else {
                let merged_bounds = page.lanes.get(slot).union(&bounds);
                page.update_slot_increasing(slot, merged_bounds, key);
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn finish_split(&mut self, mut split: Split, path: &[PathStep], bounds: NodeBounds, key: Key) {
        for (idx, &PathStep { page_index, slot }) in path.iter().enumerate().rev() {
            let page = &mut self.internal_pages[page_index];
            let Split { left, right } = split;
            page.update_slot(slot, left.bounds, left.key);
            if !page.is_full() {
                page.push(right);
                self.update_ancestors(&path[..idx], bounds, key);
                return;
            }
            let (sibling, left_bounds, right_bounds) = page.split(right);
            let left = Entry {
                bounds: left_bounds,
                key: page.max_key(),
                child: NodeId::internal_page(page_index),
            };
            let right = Entry {
                bounds: right_bounds,
                key: sibling.max_key(),
                child: NodeId::internal_page(self.internal_pages.len()),
            };
            self.internal_pages.push(sibling);
            split = Split { left, right };
        }

        let mut new_root = InternalPage::new();
        new_root.push(split.left);
        new_root.push(split.right);
        self.root = Some(NodeId::internal_page(self.internal_pages.len()));
        self.internal_pages.push(new_root);
    }

    #[inline(always)]
    fn insert(&mut self, bounds: NodeBounds, key: Key, path: &mut Vec<PathStep>) {
        let Some(root) = self.root else {
            self.insert_root(bounds, key);
            return;
        };
        self.root_bounds = self.root_bounds.union(&bounds);
        self.root_max_key = cmp::max(self.root_max_key, key);

        path.clear();
        let leaf_index = match root.page_index() {
            PageIndex::Leaf(page_index) => page_index,
            PageIndex::Internal(mut page_index) => {
                let bounds_f = [
                    decode_scaled_pixels(bounds.min_x),
                    decode_scaled_pixels(bounds.min_y),
                    decode_scaled_pixels(bounds.max_x),
                    decode_scaled_pixels(bounds.max_y),
                ];
                loop {
                    let page = &self.internal_pages[page_index];
                    let slot = page.choose_subtree(&bounds, bounds_f);
                    path.push(PathStep { page_index, slot });
                    match page.children[slot].page_index() {
                        PageIndex::Leaf(leaf_index) => break leaf_index,
                        PageIndex::Internal(next_index) => page_index = next_index,
                    }
                }
            }
        };

        let leaf_page = &mut self.leaf_pages[leaf_index];
        // The overwritten bounds is contained in the new one, whose key is at
        // least as great, so it can never decide a future query.
        if let Some(slot) = leaf_page.subsumed_slot(&bounds, key) {
            leaf_page.update_slot_increasing(slot, bounds, key);
        } else if !leaf_page.is_full() {
            leaf_page.push(Entry {
                bounds,
                key,
                child: (),
            });
        } else {
            let (sibling, left_bounds, right_bounds) = leaf_page.split(Entry {
                bounds,
                key,
                child: (),
            });
            let left = Entry {
                bounds: left_bounds,
                key: leaf_page.max_key(),
                child: NodeId::leaf_page(leaf_index),
            };
            let right = Entry {
                bounds: right_bounds,
                key: sibling.max_key(),
                child: NodeId::leaf_page(self.leaf_pages.len()),
            };
            self.leaf_pages.push(sibling);
            self.finish_split(Split { left, right }, path, bounds, key);
            return;
        }

        self.update_ancestors(path, bounds, key);
    }
}

impl BoundsTree {
    /// Clears all bounds from the tree.
    pub(super) fn clear(&mut self) {
        if self.max_leaf.is_none() {
            self.clear_pending();
        }
        self.paint_order.clear();
        self.uses_tiers = false;
        for tier in &mut self.tiers {
            tier.clear();
        }
        self.scene_bounds = None;
        self.max_leaf = None;
        let insert_path_used = self.frame_peak_insert_path.max(self.insert_path.len());
        let search_stack_used = self.frame_peak_search_stack.max(self.search_stack.len());
        self.frame_peak_insert_path = 0;
        self.frame_peak_search_stack = 0;
        self.insert_path.clear();
        shrink_vec(
            &mut self.insert_path,
            &mut self.insert_path_retention,
            insert_path_used,
        );
        self.search_stack.clear();
        shrink_vec(
            &mut self.search_stack,
            &mut self.search_stack_retention,
            search_stack_used,
        );
    }

    #[cfg(test)]
    pub(super) fn allocated_bytes(&self) -> usize {
        self.tiers
            .iter()
            .map(PageTree::allocated_bytes)
            .sum::<usize>()
            + self.paint_order.allocated_bytes()
            + self.insert_path.capacity() * size_of::<PathStep>()
            + self.search_stack.capacity() * size_of::<(usize, u8)>()
    }

    fn clear_pending(&mut self) {
        self.next_repeat = None;
        // Reuse the buffer across similar frames, but release it when the
        // next run uses less than a quarter of its capacity.
        if self.pending.len() < self.pending.capacity() / 4 {
            self.pending = SmallVec::new();
        } else {
            self.pending.clear();
        }
    }

    /// Inserts bounds of the given kind into the tree and returns its assigned
    /// ordering.
    ///
    /// The ordering is one greater than the maximum ordering of any existing
    /// bounds that intersect with the new bounds. The new bounds share that
    /// maximum ordering instead if every intersecting bounds there has a kind
    /// of at most `max_shared_kind`, since those are drawn first.
    #[inline(always)]
    pub(super) fn insert(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        if new_bounds.is_empty() {
            return 1;
        }
        if self.max_leaf.is_some() {
            self.dispatch_indexed(new_bounds, kind, max_shared_kind)
        } else {
            self.insert_initial(new_bounds, kind, max_shared_kind)
        }
    }

    #[inline(always)]
    fn dispatch_indexed(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        if self.uses_tiers {
            self.insert_tiers(NodeBounds::from_bounds(&new_bounds), kind, max_shared_kind)
        } else {
            self.insert_paint_order(new_bounds, kind, max_shared_kind)
        }
    }

    #[inline(never)]
    fn insert_paint_order(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        self.insert_indexed::<false>(NodeBounds::from_bounds(&new_bounds), kind, max_shared_kind)
    }

    #[inline(never)]
    fn insert_tiers(
        &mut self,
        new_bounds: NodeBounds,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        self.insert_indexed::<true>(new_bounds, kind, max_shared_kind)
    }

    fn insert_initial(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        if self.defer(&new_bounds, kind, max_shared_kind) {
            return 1;
        }
        self.flush_pending(new_bounds, kind, max_shared_kind)
    }

    #[cold]
    #[inline(never)]
    fn flush_pending(
        &mut self,
        new_bounds: Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        for index in 0..self.pending.len() {
            self.dispatch_indexed(self.pending[index], self.pending_kind, self.pending_kind);
        }
        self.clear_pending();
        self.dispatch_indexed(new_bounds, kind, max_shared_kind)
    }

    fn defer(
        &mut self,
        new_bounds: &Bounds<ScaledPixels>,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> bool {
        let can_share = kind == self.pending_kind && kind <= max_shared_kind;
        if let Some(next) = self.next_repeat {
            if !can_share || self.pending[next] != *new_bounds {
                return false;
            }
            let next = next + 1;
            self.next_repeat = Some(if next == self.pending.len() { 0 } else { next });
            return true;
        }

        // The first primitive gets order one. More of its kind get the
        // same order regardless of overlap if they can share that kind.
        if self.pending.is_empty() {
            self.pending_kind = kind;
            self.pending.push(*new_bounds);
            return true;
        }
        if !can_share {
            return false;
        }

        let last = self.pending.len() - 1;
        let last_bounds = self.pending[last];
        if new_bounds.is_contained_within(&last_bounds) {
            return true;
        }
        if last_bounds.is_contained_within(new_bounds) {
            self.pending[last] = *new_bounds;
            return true;
        }
        if last > 0 && self.pending[0] == *new_bounds {
            self.next_repeat = Some(1);
            return true;
        }

        // Fall back to the index for out-of-order repeats. Scan only at
        // growth points to keep the cost linear.
        if self.pending.len() == self.pending.capacity()
            && self
                .pending
                .iter()
                .any(|bounds| new_bounds.is_contained_within(bounds))
        {
            return false;
        }
        self.pending.push(*new_bounds);
        true
    }

    #[inline(always)]
    fn insert_indexed<const TIERS: bool>(
        &mut self,
        new_bounds: NodeBounds,
        kind: PrimitiveKind,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        let best = self.find_max_key::<TIERS>(&new_bounds);
        let ordering = match best.location {
            None => 1,
            Some(_) if best.key.kind() <= max_shared_kind as u8 => best.key.ordering(),
            Some(_) => best.key.ordering() + 1,
        };
        let key = Key::new(ordering, kind);

        // Any query intersecting the new bounds would also intersect the winner,
        // whose key is at least as great, so storing the new bounds changes nothing.
        // This holds later too: the winner is only overwritten by bounds that
        // contain it with a key at least as great.
        if let Some(winner) = best.location
            && key <= best.key
            && self.winner_contains::<TIERS>(winner, &new_bounds)
        {
            return ordering;
        }

        let is_new_max = match &self.max_leaf {
            None => true,
            Some((_, max_key)) => key >= *max_key,
        };
        if is_new_max {
            self.max_leaf = Some((new_bounds, key));
        }
        if TIERS {
            self.insert_into_tier(new_bounds, key);
        } else {
            self.paint_order.push(new_bounds, key);
            if self.paint_order.is_scattered() {
                self.move_to_tiers();
            }
        }

        ordering
    }

    #[cold]
    fn move_to_tiers(&mut self) {
        self.uses_tiers = true;
        if let Some((bounds, key)) = self.paint_order.backdrop {
            self.insert_into_tier(bounds, key);
        }
        for index in 0..self.paint_order.len {
            let page = &self.paint_order.levels[0].pages[index / PAGE_CAPACITY];
            let slot = index % PAGE_CAPACITY;
            self.insert_into_tier(page.lanes.get(slot), page.keys[slot]);
        }
    }

    #[inline(never)]
    fn insert_into_tier(&mut self, bounds: NodeBounds, key: Key) {
        match self.scene_bounds {
            Some(scene_bounds) if scene_bounds.contains(&bounds) => {}
            prev => {
                let updated = match prev {
                    None => bounds,
                    Some(scene_bounds) => scene_bounds.union(&bounds),
                };
                self.scene_bounds = Some(updated);
                let scene_half_perimeter = updated.heuristic_half_perimeter();
                self.scene_large_threshold = scene_half_perimeter * LARGE_TIER_MIN_FRACTION;
                self.scene_medium_threshold = scene_half_perimeter * MEDIUM_TIER_MIN_FRACTION;
            }
        }
        let half_perimeter = bounds.heuristic_half_perimeter();
        let tier = if half_perimeter > self.scene_large_threshold {
            0
        } else if half_perimeter > self.scene_medium_threshold {
            1
        } else {
            2
        };
        self.tiers[tier].insert(bounds, key, &mut self.insert_path);
        self.frame_peak_insert_path = self.frame_peak_insert_path.max(self.insert_path.len());
    }

    #[inline(always)]
    fn winner_contains<const TIERS: bool>(
        &self,
        winner: WinnerLocation,
        inner: &NodeBounds,
    ) -> bool {
        match winner {
            WinnerLocation::MaxLeaf => self
                .max_leaf
                .as_ref()
                .is_some_and(|(bounds, _)| bounds.contains(inner)),
            WinnerLocation::Backdrop if !TIERS => self
                .paint_order
                .backdrop
                .as_ref()
                .is_some_and(|(bounds, _)| bounds.contains(inner)),
            WinnerLocation::PaintOrder { page_index, slot } if !TIERS => self.paint_order.levels[0]
                .pages[page_index as usize]
                .lanes
                .slot_contains(slot as usize, inner),
            WinnerLocation::Leaf {
                tier,
                page_index,
                slot,
            } if TIERS => self.tiers[tier as usize].leaf_pages[page_index as usize]
                .lanes
                .slot_contains(slot as usize, inner),
            _ => false,
        }
    }

    /// Finds the maximum key among all bounds that intersect with the query,
    /// along with where the bounds that has it is stored.
    #[inline(always)]
    fn find_max_key<const TIERS: bool>(&mut self, query: &NodeBounds) -> SearchResult {
        let Some((global_max_bounds, global_max_key)) = self.max_leaf.as_ref() else {
            return SearchResult {
                key: Key::MIN,
                location: None,
            };
        };
        if global_max_bounds.intersects(query) {
            return SearchResult {
                key: *global_max_key,
                location: Some(WinnerLocation::MaxLeaf),
            };
        }
        let global_max_key = *global_max_key;
        if !TIERS {
            return self.paint_order.find_max_key(query, global_max_key);
        }
        let mut best = SearchResult {
            key: Key::MIN,
            location: None,
        };
        for (tier_index, tier) in self.tiers.iter().enumerate() {
            tier.search(
                tier_index,
                query,
                &mut best,
                &mut self.search_stack,
                &mut self.frame_peak_search_stack,
            );
            if best.key == global_max_key {
                break;
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Bounds, Point, ScaledPixels, Size};
    use rand::{Rng, SeedableRng};

    #[test]
    fn test_insert() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let bounds1 = bounds(0.0, 0.0, 10.0, 10.0);
        let bounds2 = bounds(5.0, 5.0, 10.0, 10.0);
        let bounds3 = bounds(10.0, 10.0, 10.0, 10.0);

        // Insert the bounds into the tree and verify the order is correct
        assert_eq!(tree.insert(bounds1, quad, shadow), 1);
        assert_eq!(tree.insert(bounds2, quad, shadow), 2);
        assert_eq!(tree.insert(bounds3, quad, shadow), 3);

        // Insert non-overlapping bounds and verify they can reuse orders
        let bounds4 = bounds(20.0, 20.0, 10.0, 10.0);
        let bounds5 = bounds(40.0, 40.0, 10.0, 10.0);
        let bounds6 = bounds(25.0, 25.0, 10.0, 10.0);
        assert_eq!(tree.insert(bounds4, quad, shadow), 1); // bounds4 does not overlap with bounds1, bounds2, or bounds3
        assert_eq!(tree.insert(bounds5, quad, shadow), 1); // bounds5 does not overlap with any other bounds
        assert_eq!(tree.insert(bounds6, quad, shadow), 2); // bounds6 overlaps with bounds4, so it should have a different order
    }

    #[test]
    fn test_random_iterations() {
        let max_bounds = 100;
        for seed in 1..=1000 {
            let mut tree = BoundsTree::default();
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed as u64);
            let mut expected_quads: Vec<(Bounds<ScaledPixels>, u32, PrimitiveKind)> = Vec::new();
            let kinds = [
                PrimitiveKind::Shadow,
                PrimitiveKind::Quad,
                PrimitiveKind::Path,
                PrimitiveKind::Underline,
            ];

            // Insert a random number of random AABBs into the tree.
            let num_bounds = rng.random_range(1..=max_bounds);
            for _ in 0..num_bounds {
                let min_x: f32 = rng.random_range(-100.0..100.0);
                let min_y: f32 = rng.random_range(-100.0..100.0);
                let width: f32 = rng.random_range(0.0..50.0);
                let height: f32 = rng.random_range(0.0..50.0);
                let bounds = bounds(min_x, min_y, width, height);
                let kind = kinds[rng.random_range(0..kinds.len())];
                let max_shared_kind = kinds[rng.random_range(0..kinds.len())];

                let max_intersecting = expected_quads
                    .iter()
                    .filter(|quad| quad.0.intersects(&bounds))
                    .map(|quad| (quad.1, quad.2))
                    .max();
                let expected_ordering = match max_intersecting {
                    None => 1,
                    Some((ordering, max_kind)) if max_kind <= max_shared_kind => ordering,
                    Some((ordering, _)) => ordering + 1,
                };
                expected_quads.push((bounds, expected_ordering, kind));

                let actual_ordering = tree.insert(bounds, kind, max_shared_kind);
                assert_eq!(actual_ordering, expected_ordering);
            }
        }
    }

    const ITEM_COUNT: usize = 2_500;
    const INVARIANT_CHECK_INTERVAL: usize = 97;

    const ALL_KINDS: [PrimitiveKind; 9] = [
        PrimitiveKind::Shadow,
        PrimitiveKind::Quad,
        PrimitiveKind::Path,
        PrimitiveKind::Underline,
        PrimitiveKind::MonochromeSprite,
        PrimitiveKind::SubpixelSprite,
        PrimitiveKind::PolychromeSprite,
        PrimitiveKind::Surface,
        PrimitiveKind::NativeView,
    ];

    #[derive(Clone, Copy, Debug)]
    enum KindMode {
        Shared,
        MonochromeSpriteUnderline,
        QuadShadow,
        AllKinds,
    }

    const KIND_MODES: [KindMode; 4] = [
        KindMode::Shared,
        KindMode::MonochromeSpriteUnderline,
        KindMode::QuadShadow,
        KindMode::AllKinds,
    ];

    impl KindMode {
        fn kinds(self, rng: &mut impl Rng) -> (PrimitiveKind, PrimitiveKind) {
            match self {
                KindMode::Shared => (PrimitiveKind::Quad, PrimitiveKind::Quad),
                KindMode::MonochromeSpriteUnderline => {
                    (PrimitiveKind::MonochromeSprite, PrimitiveKind::Underline)
                }
                KindMode::QuadShadow => (PrimitiveKind::Quad, PrimitiveKind::Shadow),
                KindMode::AllKinds => (
                    ALL_KINDS[rng.random_range(0..ALL_KINDS.len())],
                    ALL_KINDS[rng.random_range(0..ALL_KINDS.len())],
                ),
            }
        }
    }

    fn bounds(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: Point {
                x: ScaledPixels(x),
                y: ScaledPixels(y),
            },
            size: Size {
                width: ScaledPixels(width),
                height: ScaledPixels(height),
            },
        }
    }

    fn expected_ordering(
        inserted: &[(Bounds<ScaledPixels>, u32, PrimitiveKind)],
        new_bounds: &Bounds<ScaledPixels>,
        max_shared_kind: PrimitiveKind,
    ) -> u32 {
        let max_intersecting = inserted
            .iter()
            .filter(|(bounds, _, _)| bounds.intersects(new_bounds))
            .map(|(_, ordering, kind)| (*ordering, *kind))
            .max();
        match max_intersecting {
            None => 1,
            Some((ordering, max_kind)) if max_kind <= max_shared_kind => ordering,
            Some((ordering, _)) => ordering + 1,
        }
    }

    /// Inserts every item into `tree` and a brute-force oracle, asserting that
    /// they agree on every ordering and that the tree stays well-formed.
    fn assert_matches_oracle(
        tree: &mut BoundsTree,
        items: &[(Bounds<ScaledPixels>, PrimitiveKind, PrimitiveKind)],
        label: &str,
    ) {
        let mut inserted: Vec<(Bounds<ScaledPixels>, u32, PrimitiveKind)> =
            Vec::with_capacity(items.len());
        for (item_index, (new_bounds, kind, max_shared_kind)) in items.iter().enumerate() {
            let expected = expected_ordering(&inserted, new_bounds, *max_shared_kind);
            let actual = tree.insert(*new_bounds, *kind, *max_shared_kind);
            assert_eq!(
                actual, expected,
                "{label}: item {item_index} {new_bounds:?} kind {kind:?} max shared {max_shared_kind:?}"
            );
            inserted.push((*new_bounds, expected, *kind));
            if item_index % INVARIANT_CHECK_INTERVAL == 0 {
                assert_invariants(tree, inserted.len(), label);
            }
        }
        assert_invariants(tree, inserted.len(), label);
    }

    fn covers(outer: &NodeBounds, inner: &NodeBounds) -> bool {
        outer.min_x <= inner.min_x
            && inner.max_x <= outer.max_x
            && outer.min_y <= inner.min_y
            && inner.max_y <= outer.max_y
    }

    fn assert_invariants(tree: &BoundsTree, inserted_count: usize, label: &str) {
        assert!(
            tree.pending.is_empty() || tree.max_leaf.is_none(),
            "{label}"
        );
        let (paint_order_count, mut max_key) = assert_paint_order_invariants(tree, label);
        let mut stored_count = tree.pending.len() + paint_order_count;
        for (tier_index, tier) in tree.tiers.iter().enumerate() {
            let label = format!("{label} tier {tier_index}");
            stored_count += assert_tier_invariants(tier, &label);
            if tier.root.is_some() {
                max_key = cmp::max(max_key, Some(tier.root_max_key));
                let Some(scene_bounds) = &tree.scene_bounds else {
                    panic!("{label}: missing scene bounds");
                };
                assert!(covers(scene_bounds, &tier.root_bounds), "{label}");
            }
        }
        assert!(stored_count <= inserted_count, "{label}");
        assert_eq!(
            tree.max_leaf
                .as_ref()
                .map(|(_, max_leaf_key)| *max_leaf_key),
            max_key,
            "{label}"
        );
        if !tree.uses_tiers {
            assert!(tree.scene_bounds.is_none(), "{label}");
        }
    }

    /// Returns the number of bounds outside of the tiers and their greatest key.
    fn assert_paint_order_invariants(tree: &BoundsTree, label: &str) -> (usize, Option<Key>) {
        if tree.uses_tiers {
            return (0, None);
        }
        let index = &tree.paint_order;
        let mut max_key = index.backdrop.as_ref().map(|(_, key)| *key);
        let mut expected_pages = index.len.div_ceil(PAGE_CAPACITY);
        let mut indexed_at_depth = index.indexed_pages;
        let mut prev_indexed = 0usize;
        assert_eq!(index.indexed_pages, index.len / PAGE_CAPACITY, "{label}");
        for (depth, level) in index.levels.iter().enumerate() {
            assert_eq!(level.pages.len(), expected_pages, "{label} level {depth}");
            for (page_index, page) in level.pages.iter().enumerate() {
                max_key = cmp::max(max_key, page.keys.iter().copied().max());
                if depth == 0 && page_index >= index.indexed_pages {
                    continue;
                }
                if depth == 0 {
                    for slot in 0..PAGE_CAPACITY {
                        assert!(
                            covers(&index.indexed_bounds, &page.lanes.get(slot)),
                            "{label} indexed_bounds"
                        );
                        assert!(
                            index.indexed_max_key >= page.keys[slot],
                            "{label} indexed_max_key"
                        );
                    }
                }
                let Some(parent) = index
                    .levels
                    .get(depth + 1)
                    .and_then(|parents| parents.pages.get(page_index / PAGE_CAPACITY))
                else {
                    assert!(indexed_at_depth <= 1, "{label} level {depth}");
                    continue;
                };
                let slot = page_index % PAGE_CAPACITY;
                assert_eq!(Some(parent.keys[slot]), page.keys.iter().copied().max());
                let used = if depth == 0 {
                    PAGE_CAPACITY
                } else {
                    (prev_indexed - page_index * PAGE_CAPACITY).min(PAGE_CAPACITY)
                };
                for child in 0..used {
                    assert!(
                        covers(&parent.lanes.get(slot), &page.lanes.get(child)),
                        "{label} level {depth}"
                    );
                }
            }
            prev_indexed = indexed_at_depth;
            expected_pages = if indexed_at_depth > 1 {
                indexed_at_depth.div_ceil(PAGE_CAPACITY)
            } else {
                0
            };
            indexed_at_depth = expected_pages;
        }
        (index.len + usize::from(index.backdrop.is_some()), max_key)
    }

    /// A tree that doesn't wait for scattered bounds before it uses the tiers.
    fn tree_with_tiers() -> BoundsTree {
        BoundsTree {
            uses_tiers: true,
            ..BoundsTree::default()
        }
    }

    /// Returns the number of stored bounds.
    fn assert_tier_invariants(tier: &PageTree, label: &str) -> usize {
        let Some(root) = tier.root else {
            assert!(tier.leaf_pages.is_empty(), "{label}");
            assert!(tier.internal_pages.is_empty(), "{label}");
            return 0;
        };

        let mut visited_leaf_pages = vec![false; tier.leaf_pages.len()];
        let mut visited_internal_pages = vec![false; tier.internal_pages.len()];
        let mut leaf_depth = None;
        let mut stored_count = 0;
        let mut stack = vec![(root, 0usize)];
        while let Some((node, depth)) = stack.pop() {
            match node.page_index() {
                PageIndex::Leaf(page_index) => {
                    assert!(!visited_leaf_pages[page_index], "{label}: leaf page reused");
                    visited_leaf_pages[page_index] = true;
                    assert_eq!(
                        *leaf_depth.get_or_insert(depth),
                        depth,
                        "{label}: leaf pages at different depths"
                    );
                    let page = &tier.leaf_pages[page_index];
                    assert!((1..=PAGE_CAPACITY).contains(&page.len()), "{label}");
                    assert!(page.keys[..page.len()].is_sorted(), "{label}");
                    assert!(page.keys[0] > Key::MIN, "{label}");
                    stored_count += page.len();
                }
                PageIndex::Internal(page_index) => {
                    assert!(
                        !visited_internal_pages[page_index],
                        "{label}: internal page reused"
                    );
                    visited_internal_pages[page_index] = true;
                    let page = &tier.internal_pages[page_index];
                    let min_len = if node == root { 2 } else { 1 };
                    assert!((min_len..=PAGE_CAPACITY).contains(&page.len()), "{label}");
                    assert!(page.keys[..page.len()].is_sorted(), "{label}");
                    let children_are_leaves = page.children[0].is_leaf_page();
                    for slot in 0..page.len() {
                        let child = page.children[slot];
                        assert_eq!(child.is_leaf_page(), children_are_leaves, "{label}");
                        let (child_bounds, child_max_key) = page_summary(tier, child);
                        assert_eq!(page.keys[slot], child_max_key, "{label}: stale max key");
                        let slot_bounds = page.lanes.get(slot);
                        assert!(
                            covers(&slot_bounds, &child_bounds),
                            "{label}: {slot_bounds:?} does not cover child {child_bounds:?}"
                        );
                        stack.push((child, depth + 1));
                    }
                }
            }
        }

        assert!(visited_leaf_pages.iter().all(|visited| *visited), "{label}");
        assert!(
            visited_internal_pages.iter().all(|visited| *visited),
            "{label}"
        );
        let (root_page_bounds, root_page_max_key) = page_summary(tier, root);
        assert_eq!(tier.root_max_key, root_page_max_key, "{label}");
        assert!(covers(&tier.root_bounds, &root_page_bounds), "{label}");
        stored_count
    }

    fn page_summary(tier: &PageTree, node: NodeId) -> (NodeBounds, Key) {
        match node.page_index() {
            PageIndex::Leaf(page_index) => {
                let page = &tier.leaf_pages[page_index];
                (page.bounds(), page.max_key())
            }
            PageIndex::Internal(page_index) => {
                let page = &tier.internal_pages[page_index];
                (page.bounds(), page.max_key())
            }
        }
    }

    fn stored_count(tree: &BoundsTree) -> usize {
        tree.tiers
            .iter()
            .flat_map(|tier| &tier.leaf_pages)
            .map(|page| page.len())
            .sum::<usize>()
            + tree.pending.len()
            + tree.paint_order.len
            + usize::from(tree.paint_order.backdrop.is_some())
    }

    fn tree_height(tree: &BoundsTree) -> usize {
        tree.tiers
            .iter()
            .map(|tier| {
                let mut height = 0;
                let mut node = tier.root;
                while let Some(current) = node {
                    height += 1;
                    node = match current.page_index() {
                        PageIndex::Leaf(_) => None,
                        PageIndex::Internal(page_index) => {
                            Some(tier.internal_pages[page_index].children[0])
                        }
                    };
                }
                height
            })
            .max()
            .unwrap_or(0)
    }

    fn log_uniform(rng: &mut impl Rng, min: f32, max: f32) -> f32 {
        rng.random_range(min.ln()..max.ln()).exp()
    }

    fn overlap_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|_| {
                bounds(
                    rng.random_range(0.0..200.0),
                    rng.random_range(0.0..200.0),
                    rng.random_range(10.0..100.0),
                    rng.random_range(10.0..100.0),
                )
            })
            .collect()
    }

    fn nested_shrinking_scenario() -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                let inset = item_index as f32 * 0.2;
                bounds(inset, inset, 1_200.0 - inset * 2.0, 1_000.0 - inset * 2.0)
            })
            .collect()
    }

    fn nested_growing_scenario() -> Vec<Bounds<ScaledPixels>> {
        let mut items = nested_shrinking_scenario();
        items.reverse();
        items
    }

    fn clusters_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let centers: Vec<(f32, f32)> = (0..24)
            .map(|_| {
                (
                    rng.random_range(0.0..4_000.0),
                    rng.random_range(0.0..3_000.0),
                )
            })
            .collect();
        (0..ITEM_COUNT)
            .map(|_| {
                let (center_x, center_y) = centers[rng.random_range(0..centers.len())];
                bounds(
                    center_x + rng.random_range(-60.0..60.0),
                    center_y + rng.random_range(-60.0..60.0),
                    rng.random_range(1.0..40.0),
                    rng.random_range(1.0..40.0),
                )
            })
            .collect()
    }

    fn grid_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let columns = 50;
        (0..ITEM_COUNT)
            .map(|item_index| {
                let column = (item_index % columns) as f32;
                let row = (item_index / columns) as f32;
                if rng.random_ratio(1, 10) {
                    bounds(
                        column * 20.0 - 5.0,
                        row * 20.0 - 5.0,
                        rng.random_range(20.0..90.0),
                        rng.random_range(20.0..90.0),
                    )
                } else {
                    bounds(column * 20.0, row * 20.0, 20.0, 20.0)
                }
            })
            .collect()
    }

    fn stripes_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                let offset = (item_index % 200) as f32 * 18.0;
                if item_index % 2 == 0 {
                    bounds(0.0, offset, 3_600.0, rng.random_range(4.0..24.0))
                } else {
                    bounds(offset, 0.0, rng.random_range(4.0..24.0), 3_600.0)
                }
            })
            .collect()
    }

    fn overlay_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|item_index| {
                if item_index % 250 == 249 {
                    bounds(
                        rng.random_range(-50.0..50.0),
                        rng.random_range(-50.0..50.0),
                        rng.random_range(800.0..1_200.0),
                        rng.random_range(600.0..900.0),
                    )
                } else {
                    bounds(
                        rng.random_range(0.0..1_000.0),
                        rng.random_range(0.0..800.0),
                        rng.random_range(2.0..60.0),
                        rng.random_range(2.0..20.0),
                    )
                }
            })
            .collect()
    }

    fn random_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        (0..ITEM_COUNT)
            .map(|_| {
                bounds(
                    rng.random_range(-500.0..3_000.0),
                    rng.random_range(-500.0..2_000.0),
                    log_uniform(rng, 0.5, 2_000.0),
                    log_uniform(rng, 0.5, 2_000.0),
                )
            })
            .collect()
    }

    /// Panes with a background, rows of short bounds and a few that span several
    /// rows, then a menu above them, each painted from top to bottom.
    fn panes_scenario(rng: &mut impl Rng) -> Vec<Bounds<ScaledPixels>> {
        let mut items = vec![bounds(0.0, 0.0, 3_000.0, 2_000.0)];
        for (left, top, width, height) in [
            (0.0, 0.0, 500.0, 2_000.0),
            (500.0, 0.0, 1_500.0, 2_000.0),
            (2_000.0, 0.0, 1_000.0, 2_000.0),
            (700.0, 300.0, 600.0, 700.0),
        ] {
            items.push(bounds(left, top, width, height));
            for row in 0..(height / 20.0) as usize {
                let row_top = top + row as f32 * 20.0;
                if rng.random_ratio(1, 8) {
                    items.push(bounds(left, row_top, width, 20.0));
                }
                let mut x = left + 4.0;
                while x < left + width - 100.0 {
                    let word = rng.random_range(10.0..90.0);
                    items.push(bounds(x, row_top + 2.0, word, 16.0));
                    x += word + rng.random_range(-2.0..60.0);
                }
                if rng.random_ratio(1, 16) {
                    items.push(bounds(left + 30.0, row_top - 30.0, 80.0, 70.0));
                }
            }
        }
        items
    }

    fn with_kinds(
        items: &[Bounds<ScaledPixels>],
        mode: KindMode,
        rng: &mut impl Rng,
    ) -> Vec<(Bounds<ScaledPixels>, PrimitiveKind, PrimitiveKind)> {
        items
            .iter()
            .map(|item| {
                let (kind, max_shared_kind) = mode.kinds(rng);
                (*item, kind, max_shared_kind)
            })
            .collect()
    }

    fn assert_scenario_matches_oracle(name: &str, items: &[Bounds<ScaledPixels>], seed: u64) {
        for mode in KIND_MODES {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let label = format!("{name} {mode:?} seed {seed}");
            let items = with_kinds(items, mode, &mut rng);
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_oracle_overlap() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        assert_scenario_matches_oracle("overlap", &overlap_scenario(&mut rng), 1);
    }

    #[test]
    fn test_oracle_nested_shrinking() {
        assert_scenario_matches_oracle("nested shrinking", &nested_shrinking_scenario(), 2);
    }

    #[test]
    fn test_oracle_nested_growing() {
        assert_scenario_matches_oracle("nested growing", &nested_growing_scenario(), 3);
    }

    #[test]
    fn test_oracle_clusters() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(4);
        assert_scenario_matches_oracle("clusters", &clusters_scenario(&mut rng), 4);
    }

    #[test]
    fn test_oracle_grid() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(5);
        assert_scenario_matches_oracle("grid", &grid_scenario(&mut rng), 5);
    }

    #[test]
    fn test_oracle_stripes() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(6);
        assert_scenario_matches_oracle("stripes", &stripes_scenario(&mut rng), 6);
    }

    #[test]
    fn test_oracle_overlay() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        assert_scenario_matches_oracle("overlay", &overlay_scenario(&mut rng), 7);
    }

    #[test]
    fn test_oracle_panes() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(14);
        let items = panes_scenario(&mut rng);
        assert_scenario_matches_oracle("panes", &items, 14);
        assert!(!uses_tiers_for(&items));
        assert!(uses_tiers_for(&random_scenario(&mut rng)));
    }

    fn uses_tiers_for(items: &[Bounds<ScaledPixels>]) -> bool {
        let mut tree = BoundsTree::default();
        for item in items {
            tree.insert(*item, PrimitiveKind::Quad, PrimitiveKind::Shadow);
        }
        tree.uses_tiers
    }

    #[test]
    fn test_oracle_random() {
        for seed in [8, 9, 10] {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            assert_scenario_matches_oracle("random", &random_scenario(&mut rng), seed);
        }
    }

    #[test]
    fn test_union_keeps_exact_corners() {
        let mut tree = BoundsTree::default();
        let (quad, path, shadow) = (
            PrimitiveKind::Quad,
            PrimitiveKind::Path,
            PrimitiveKind::Shadow,
        );
        assert_eq!(tree.insert(bounds(0.0, 0.0, 0.1, 10.0), quad, shadow), 1);
        // Stored as an origin and size, the union of these would put its right
        // edge at `-1000.0 + 1000.1`, which rounds to just below `0.1`.
        assert_eq!(
            tree.insert(bounds(-1000.0, 0.0, 1.0, 10.0), path, shadow),
            1
        );
        assert_eq!(
            tree.insert(bounds(0.09999, 0.0, 1.0, 10.0), quad, shadow),
            2
        );
    }

    #[test]
    fn test_nested_bounds_are_subsumed() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        let mut shrinking = BoundsTree::default();
        for item in nested_shrinking_scenario() {
            assert_eq!(shrinking.insert(item, quad, quad), 1);
        }
        assert_eq!(stored_count(&shrinking), 1);
        assert_invariants(&shrinking, ITEM_COUNT, "shrinking");

        let mut growing = BoundsTree::default();
        for item in nested_growing_scenario() {
            assert_eq!(growing.insert(item, quad, quad), 1);
        }
        assert_eq!(stored_count(&growing), 1);
        assert_invariants(&growing, ITEM_COUNT, "growing");

        // Each bounds needs a new ordering, so it can never be dropped in favor
        // of the bounds containing it, but it does replace the one it contains.
        let mut incrementing = BoundsTree::default();
        for (item_index, item) in nested_growing_scenario().into_iter().enumerate() {
            assert_eq!(
                incrementing.insert(item, quad, shadow),
                item_index as u32 + 1
            );
        }
        assert_eq!(stored_count(&incrementing), 1);

        let mut disjoint = tree_with_tiers();
        for item_index in 0..ITEM_COUNT {
            let item = bounds(item_index as f32 * 10.0, 0.0, 5.0, 5.0);
            assert_eq!(disjoint.insert(item, quad, shadow), 1);
        }
        assert_eq!(stored_count(&disjoint), ITEM_COUNT);
        assert_invariants(&disjoint, ITEM_COUNT, "disjoint");
        assert!(
            tree_height(&disjoint) <= 6,
            "height {}",
            tree_height(&disjoint)
        );
    }

    #[test]
    fn signed_zero_edges_touch_without_overlapping() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(-1.0, 0.0, 1.0, 1.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(-0.0, 0.0, 1.0, 1.0), quad, shadow), 1);
    }

    #[test]
    fn test_touching_edges() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 0.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(0.0, 10.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 10.0, 10.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(-10.0, -10.0, 10.0, 10.0), quad, shadow),
            1
        );
        assert_eq!(tree.insert(bounds(9.0, 9.0, 2.0, 2.0), quad, shadow), 2);

        let mut rng = rand::rngs::StdRng::seed_from_u64(11);
        let items: Vec<_> = (0..ITEM_COUNT)
            .map(|_| {
                let (kind, max_shared_kind) = KindMode::AllKinds.kinds(&mut rng);
                let item = bounds(
                    rng.random_range(0..40) as f32 * 5.0,
                    rng.random_range(0..40) as f32 * 5.0,
                    rng.random_range(0..6) as f32 * 5.0,
                    rng.random_range(0..6) as f32 * 5.0,
                );
                (item, kind, max_shared_kind)
            })
            .collect();
        assert_matches_oracle(&mut BoundsTree::default(), &items, "touching");
        assert_matches_oracle(&mut tree_with_tiers(), &items, "touching");
    }

    #[test]
    fn test_zero_and_negative_sizes() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        assert_eq!(tree.insert(bounds(0.0, 0.0, 100.0, 100.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(10.0, 10.0, 0.0, 10.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(50.0, 50.0, -10.0, -10.0), quad, shadow),
            1
        );
        assert_eq!(tree.insert(bounds(50.0, 50.0, 10.0, 10.0), quad, shadow), 2);
        assert_eq!(tree.insert(bounds(200.0, 200.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(tree.insert(bounds(200.0, 200.0, 0.0, 0.0), quad, shadow), 1);
        assert_eq!(
            tree.insert(bounds(300.0, 300.0, -10.0, -10.0), quad, shadow),
            1
        );
        assert_eq!(
            tree.insert(bounds(300.0, 300.0, -10.0, -10.0), quad, shadow),
            1
        );

        let mut rng = rand::rngs::StdRng::seed_from_u64(12);
        for mode in KIND_MODES {
            let items: Vec<_> = (0..ITEM_COUNT)
                .map(|_| {
                    let (kind, max_shared_kind) = mode.kinds(&mut rng);
                    let item = bounds(
                        rng.random_range(-300.0..300.0),
                        rng.random_range(-300.0..300.0),
                        rng.random_range(-80.0..80.0),
                        rng.random_range(-80.0..80.0),
                    );
                    (item, kind, max_shared_kind)
                })
                .collect();
            let label = format!("negative sizes {mode:?}");
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_negative_coordinates() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(13);
        let items: Vec<_> = (0..ITEM_COUNT)
            .map(|_| {
                let (kind, max_shared_kind) = KindMode::AllKinds.kinds(&mut rng);
                let item = bounds(
                    rng.random_range(-5_000.0..-1_000.0),
                    rng.random_range(-5_000.0..-1_000.0),
                    log_uniform(&mut rng, 1.0, 1_500.0),
                    log_uniform(&mut rng, 1.0, 1_500.0),
                );
                (item, kind, max_shared_kind)
            })
            .collect();
        assert_matches_oracle(&mut BoundsTree::default(), &items, "negative coordinates");
        assert_matches_oracle(&mut tree_with_tiers(), &items, "negative coordinates");
    }

    #[test]
    fn shared_order_preserves_disjoint_bounds_until_indexing() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let mut tree = BoundsTree::default();
        let item = |index: usize| bounds(index as f32 * 10.0, 0.0, 5.0, 5.0);
        for index in 0..100 {
            assert_eq!(tree.insert(item(index), quad, quad), 1);
        }
        assert!(tree.tiers.iter().all(|tier| tier.root.is_none()));

        assert_eq!(tree.insert(item(0), quad, shadow), 2);
        assert_eq!(tree.insert(item(50), shadow, shadow), 2);
        assert_eq!(tree.insert(item(99), shadow, shadow), 2);
        assert_eq!(tree.insert(bounds(5.0, 0.0, 5.0, 5.0), shadow, shadow), 1);

        tree.clear();
        tree.insert(item(0), quad, quad);
        tree.insert(item(1), quad, quad);
        tree.clear();
        assert!(!tree.pending.spilled());
        assert_eq!(tree.insert(item(0), shadow, shadow), 1);
        assert_eq!(tree.insert(item(1), shadow, shadow), 1);
    }

    #[test]
    fn repeated_bounds_only_need_indexing_when_the_sequence_changes() {
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);
        let mut tree = BoundsTree::default();
        let item = |index: usize| bounds(index as f32 * 10.0, 0.0, 5.0, 5.0);
        for count in [2, 7, 128] {
            tree.clear();
            for index in 0..ITEM_COUNT {
                assert_eq!(tree.insert(item(index % count), quad, quad), 1);
            }
            assert_eq!(tree.pending.len(), count);
            assert!(tree.max_leaf.is_none());

            assert_eq!(tree.insert(item(count), quad, quad), 1);
            assert!(tree.max_leaf.is_some());
            assert_eq!(tree.insert(item(count), shadow, shadow), 2);
            assert_eq!(tree.insert(item(count - 1), shadow, shadow), 2);
        }

        for _ in 0..2 {
            tree.clear();
            for index in [0, 1, 0] {
                assert_eq!(tree.insert(item(index), quad, quad), 1);
            }
            assert!(tree.max_leaf.is_none());
        }
        assert_eq!(tree.insert(item(1), quad, shadow), 2);
    }

    #[test]
    fn test_clear_reuse() {
        let mut tree = BoundsTree::default();
        for seed in 15..18 {
            let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
            let items = with_kinds(&random_scenario(&mut rng), KindMode::AllKinds, &mut rng);
            tree.clear();
            assert_invariants(&tree, 0, "cleared");
            assert_matches_oracle(&mut tree, &items, &format!("clear reuse seed {seed}"));
        }
    }

    #[test]
    fn test_scaled_pixels_edge_values() {
        let edge_values = [
            -0.0,
            0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::MAX,
            f32::MIN,
            f32::NAN,
            -f32::NAN,
            f32::from_bits(0x7fc0_0001),
            f32::from_bits(0xffc0_0001),
        ];
        let mut rng = rand::rngs::StdRng::seed_from_u64(20);
        let value = |rng: &mut rand::rngs::StdRng, min: f32, max: f32| {
            if rng.random_ratio(1, 6) {
                edge_values[rng.random_range(0..edge_values.len())]
            } else {
                rng.random_range(min..max)
            }
        };
        for mode in KIND_MODES {
            let items: Vec<_> = (0..ITEM_COUNT)
                .map(|_| {
                    let (kind, max_shared_kind) = mode.kinds(&mut rng);
                    let item = bounds(
                        value(&mut rng, -200.0, 200.0),
                        value(&mut rng, -200.0, 200.0),
                        value(&mut rng, -20.0, 100.0),
                        value(&mut rng, -20.0, 100.0),
                    );
                    (item, kind, max_shared_kind)
                })
                .collect();
            let label = format!("scaled pixels edge values {mode:?}");
            assert_matches_oracle(&mut BoundsTree::default(), &items, &label);
            assert_matches_oracle(&mut tree_with_tiers(), &items, &label);
        }
    }

    #[test]
    fn test_shrinks_pages_after_sustained_low_usage() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        // Populate enough disjoint bounds to grow page storage well past 16 KiB.
        for i in 0..2_000 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        let peak_bytes = tree.allocated_bytes();
        assert!(peak_bytes > crate::scene::MAX_IDLE_SCENE_BUFFER_BYTES * 2);

        // First clear records the spike frame and must keep capacity intact.
        tree.clear();
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // Sustained low usage must wait for the full hysteresis window.
        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            for i in 0..4 {
                tree.insert(bounds(i as f32 * 20.0, 0.0, 10.0, 10.0), quad, shadow);
            }
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // One more low-usage frame crosses the threshold and shrinks page storage.
        for i in 0..4 {
            tree.insert(bounds(i as f32 * 20.0, 0.0, 10.0, 10.0), quad, shadow);
        }
        tree.clear();
        assert!(
            tree.allocated_bytes() < peak_bytes / 4,
            "expected bounds tree capacity to shrink from {peak_bytes}, got {}",
            tree.allocated_bytes()
        );

        // Tree remains correct after shrinking.
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        let items = with_kinds(&random_scenario(&mut rng), KindMode::AllKinds, &mut rng);
        assert_matches_oracle(&mut tree, &items, "after shrink");
    }

    #[test]
    fn test_hysteresis_resets_when_usage_recovers() {
        let mut tree = BoundsTree::default();
        let (quad, shadow) = (PrimitiveKind::Quad, PrimitiveKind::Shadow);

        for i in 0..2_000 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        let peak_bytes = tree.allocated_bytes();
        tree.clear();

        // Almost exhaust the shrink window.
        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        // A recovery frame resets the counter so another full window is required.
        for i in 0..1_200 {
            let x = (i % 50) as f32 * 20.0;
            let y = (i / 50) as f32 * 20.0;
            tree.insert(bounds(x, y, 10.0, 10.0), quad, shadow);
        }
        tree.clear();
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        for _ in 0..(crate::scene::SCENE_BUFFER_SHRINK_FRAMES - 1) {
            tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
            tree.clear();
        }
        assert_eq!(tree.allocated_bytes(), peak_bytes);

        tree.insert(bounds(0.0, 0.0, 10.0, 10.0), quad, shadow);
        tree.clear();
        assert!(tree.allocated_bytes() < peak_bytes / 4);
    }
}
