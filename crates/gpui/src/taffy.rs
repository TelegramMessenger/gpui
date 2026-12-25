use crate::{
    AbsoluteLength, Along as _, App, Axis, Bounds, DefiniteLength, Edges, GridTemplate, Length,
    Pixels, Point, Size, Style, Window,
    element::PathHash,
    size,
    util::{
        DEVICE_PIXEL_TOLERANCE, round_half_toward_zero, round_stroke_to_device_pixel,
        round_to_device_pixel, scale_to_device_pixels,
    },
};
use gpui_util::collections::FxHashMap;
use slotmap::{DefaultKey, KeyData, SecondaryMap};
use smallvec::SmallVec;
use std::{any::Any, fmt::Debug, ops::Range};
use taffy::{
    MaybeMath as _, MaybeResolve as _, ResolveOrZero as _, TaffyTree, TraversePartialTree as _,
    geometry::{Point as TaffyPoint, Rect as TaffyRect, Size as TaffySize},
    prelude::{max_content, min_content},
    style::AvailableSpace as TaffyAvailableSpace,
    tree::NodeId,
};

#[cfg(feature = "stacker")]
type StackSafe<T> = stacksafe::StackSafe<T>;
#[cfg(not(feature = "stacker"))]
type StackSafe<T> = T;

type NodeContext = StackSafe<Box<dyn Measure>>;

/// Lets a node hold any [`KeyedMeasure`] in a single allocation.
trait Measure: Any {
    /// `final_layout` is false when Taffy is only probing the node's size.
    fn measure(
        &mut self,
        known_dimensions: Size<Option<Pixels>>,
        available_space: Size<AvailableSpace>,
        final_layout: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> LeafMeasurement;

    /// Optional fast hash of the measure key for O(1) lookup when a scope shifts.
    /// Must agree for any two keys where `reuse` can return `true`.
    fn cache_hash(&self) -> Option<u64>;
}

/// What a measure function found for a leaf node's content.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LeafMeasurement {
    pub size: Size<Pixels>,
    /// The distance from the top of the content to its first baseline, such as that of
    /// the first line of text. Flex items aligned with `items_baseline` line up on it.
    pub first_baseline: Option<Pixels>,
}

/// How a new measure key relates to an existing cached node's measure key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeasureReuse {
    /// Cached measurement still applies; keep the Taffy node clean.
    Reuse,
    /// Same element with changed measurement inputs (for example, font size or highlights on
    /// identical text); update this node in place and mark it dirty without diverging the scope.
    ReplaceInPlace,
    /// Different element; leave the previous node unclaimed so a shifted or scrolled sibling
    /// can still match it.
    Mismatch,
}

enum ReuseCheck<K> {
    Bool(fn(&mut K, &mut K) -> bool),
    Classified(fn(&mut K, &mut K) -> MeasureReuse),
}

impl<K> Clone for ReuseCheck<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for ReuseCheck<K> {}

impl<K> ReuseCheck<K> {
    #[inline(always)]
    fn check(self, key: &mut K, previous: &mut K) -> MeasureReuse {
        match self {
            Self::Bool(f) => {
                if f(key, previous) {
                    MeasureReuse::Reuse
                } else {
                    MeasureReuse::Mismatch
                }
            }
            Self::Classified(f) => f(key, previous),
        }
    }
}

/// Replaces `previous` in place when it already holds a `KeyedMeasure<K, F>` and `reuse`
/// returns [`MeasureReuse::Reuse`]. Otherwise leaves `previous` untouched and returns the
/// [`MeasureReuse`] decision alongside `(key, measure)`.
///
/// Unlike the rest of a layout request, this reads the node's context, which with the
/// `stacker` feature may only be done from a stack-safe function.
#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn try_reuse_measure_in_place<K, F>(
    previous: &mut NodeContext,
    mut key: K,
    reuse: ReuseCheck<K>,
    hash_key: Option<fn(&K) -> u64>,
    measure: F,
) -> Result<(), (MeasureReuse, K, F)>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let previous: &mut Box<dyn Measure> = previous;
    let Some(previous) = (&mut **previous as &mut dyn Any).downcast_mut::<KeyedMeasure<K, F>>()
    else {
        return Err((MeasureReuse::Mismatch, key, measure));
    };
    let decision = reuse.check(&mut key, &mut previous.key);
    if decision != MeasureReuse::Reuse {
        return Err((decision, key, measure));
    }
    previous.key = key;
    previous.measure = measure;
    previous.hash_key = hash_key;
    Ok(())
}

/// Replaces `previous` in place when it already holds a `KeyedMeasure<K, F>`, returning
/// whether `reuse` said its cached sizes still apply. Returns `Err((key, measure))` when
/// the node held a measure of a different type and needs a fresh allocation.
#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn replace_measure_in_place<K, F>(
    previous: &mut NodeContext,
    mut key: K,
    reuse: ReuseCheck<K>,
    hash_key: Option<fn(&K) -> u64>,
    measure: F,
) -> Result<bool, (K, F)>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let previous: &mut Box<dyn Measure> = previous;
    let Some(previous) = (&mut **previous as &mut dyn Any).downcast_mut::<KeyedMeasure<K, F>>()
    else {
        return Err((key, measure));
    };
    let reused = reuse.check(&mut key, &mut previous.key) == MeasureReuse::Reuse;
    previous.key = key;
    previous.measure = measure;
    previous.hash_key = hash_key;
    Ok(reused)
}

/// Overwrites `previous` in place when it already holds a `KeyedMeasure<K, F>`, without
/// re-invoking `reuse`.
#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn overwrite_measure_in_place<K, F>(
    previous: &mut NodeContext,
    key: K,
    hash_key: Option<fn(&K) -> u64>,
    measure: F,
) -> Result<(), (K, F)>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let previous: &mut Box<dyn Measure> = previous;
    let Some(previous) = (&mut **previous as &mut dyn Any).downcast_mut::<KeyedMeasure<K, F>>()
    else {
        return Err((key, measure));
    };
    previous.key = key;
    previous.measure = measure;
    previous.hash_key = hash_key;
    Ok(())
}

#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn context_cache_hash(context: &NodeContext) -> Option<u64> {
    context.cache_hash()
}

#[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
fn with_context_measure_key_mut<K, F, R>(
    context: &mut NodeContext,
    f: impl FnOnce(&mut K) -> R,
) -> Option<R>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let context: &mut Box<dyn Measure> = context;
    let measure = (&mut **context as &mut dyn Any).downcast_mut::<KeyedMeasure<K, F>>()?;
    Some(f(&mut measure.key))
}

fn box_measure<K, F>(key: K, hash_key: Option<fn(&K) -> u64>, measure: F) -> NodeContext
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    let measure: Box<dyn Measure> = Box::new(KeyedMeasure {
        key,
        measure,
        hash_key,
    });
    #[cfg(feature = "stacker")]
    let measure = StackSafe::new(measure);
    measure
}

/// A measure function and the key describing what its measured size depends on.
struct KeyedMeasure<K, F> {
    key: K,
    measure: F,
    hash_key: Option<fn(&K) -> u64>,
}

impl<K, F> Measure for KeyedMeasure<K, F>
where
    K: 'static,
    F: FnMut(
            &K,
            Size<Option<Pixels>>,
            Size<AvailableSpace>,
            bool,
            &mut Window,
            &mut App,
        ) -> LeafMeasurement
        + 'static,
{
    fn measure(
        &mut self,
        known_dimensions: Size<Option<Pixels>>,
        available_space: Size<AvailableSpace>,
        final_layout: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> LeafMeasurement {
        (self.measure)(
            &self.key,
            known_dimensions,
            available_space,
            final_layout,
            window,
            cx,
        )
    }

    fn cache_hash(&self) -> Option<u64> {
        self.hash_key.map(|hash| hash(&self.key))
    }
}

pub(crate) struct TaffyLayoutEngine {
    taffy: TaffyTree,
    /// Kept outside of Taffy, whose context map hashes every access and marks a node dirty
    /// whenever its context is replaced.
    contexts: SecondaryMap<DefaultKey, NodeContext>,
    /// Keeps layout nodes alive from one frame to the next, so Taffy's layout cache can
    /// skip subtrees whose styles and children didn't change.
    cache: LayoutCache,
    absolute_layouts: SecondaryMap<DefaultKey, (u64, AbsoluteLayout)>,
    absolute_layout_generation: u64,
    has_absolute_layouts: bool,
    layout_bounds_scratch_space: Vec<LayoutId>,
    frame_peak_scratch: usize,
    node_retention: BufferRetention,
    scratch_retention: BufferRetention,
}

/// Where a node ended up in window coordinates, computed from its ancestors' layouts.
#[derive(Clone, Copy)]
struct AbsoluteLayout {
    /// Pixel-snapped bounds in logical pixels.
    bounds: Bounds<Pixels>,
    /// Unrounded border-box top-left in device pixels, which children are placed from.
    outer_origin: Point<f32>,
}

const NO_DIVERGED_SCOPE: u32 = u32::MAX;
const EMPTY_MEASURE_SLOT: u32 = u32::MAX;
const MAX_PLAIN_LEAF_LOOKAHEAD: usize = 6;
const MAX_PLAIN_LEAF_SCAN_SLOTS: usize = 16;
const MAX_MEASURE_FAST_SCAN: usize = 8;
const MAX_UNHASHED_MEASURE_SCAN: usize = 16;
const MIN_PREV_FOR_MEASURE_INDEX: usize = 16;
const MAX_MEASURE_INDEX_MISSES_BEFORE_IN_PLACE: u8 = 4;

/// Layout nodes requested by elements under one element ID path, in request order.
///
/// Elements without IDs are distinguished only by their order within the nearest ancestor
/// with one. Which node a request reuses only affects how much of Taffy's cache survives:
/// a reused node's style, children and measure function are always brought up to date.
struct LayoutScope {
    /// How many of `nodes` were requested in `frame`.
    requested: u32,
    /// Index into `LayoutCache::diverged_scopes` while this scope is matching against a
    /// shifted previous-frame suffix, or [`NO_DIVERGED_SCOPE`] on the steady-state fast path.
    diverged: u32,
    frame: u64,
    nodes: SmallVec<[NodeId; 4]>,
}

impl Default for LayoutScope {
    fn default() -> Self {
        Self {
            requested: 0,
            diverged: NO_DIVERGED_SCOPE,
            frame: 0,
            nodes: SmallVec::new(),
        }
    }
}

/// Temporary matching state for a [`LayoutScope`] whose request sequence diverged from the
/// previous frame (an element was inserted, removed, or scrolled).
#[derive(Default)]
struct DivergedScope {
    /// Remaining previous-frame nodes starting at `prev_base`.
    prev: Vec<NodeId>,
    /// Ordinal in the previous frame that `prev[0]` occupied.
    prev_base: usize,
    /// Next expected unclaimed index in `prev`.
    prev_cursor: usize,
    /// Exclusive upper bound for stealing doomed tail measure nodes on bulk misses,
    /// keeping surviving front nodes intact during upward scrolls.
    prev_tail: usize,
    /// Open-addressed hash table of `(hash, prev_index)` for unclaimed measure nodes in `prev`.
    /// Empty slots store [`EMPTY_MEASURE_SLOT`].
    measure_index: Vec<(u64, u32)>,
    measure_index_built: bool,
    /// Consecutive measure misses that exhausted the fast forward scan.
    measure_scan_misses: u8,
    /// Consecutive measure misses after `measure_index` was built.
    measure_index_misses: u8,
    /// Consecutive misses of plain leaves against plain leaves at `prev[prev_cursor]`.
    plain_leaf_misses: u8,
    prev_retention: BufferRetention,
    measure_index_retention: BufferRetention,
}

impl DivergedScope {
    fn advance_cursor(&mut self, nodes: &SecondaryMap<DefaultKey, CachedNode>, frame: u64) {
        while self.prev_cursor < self.prev.len()
            && nodes[node_key(self.prev[self.prev_cursor])].frame == frame
        {
            self.prev_cursor += 1;
        }
    }

    fn build_measure_index(
        &mut self,
        nodes: &SecondaryMap<DefaultKey, CachedNode>,
        contexts: &SecondaryMap<DefaultKey, NodeContext>,
        frame: u64,
    ) {
        if self.measure_index_built {
            return;
        }
        self.measure_index_built = true;
        let mut measure_count = 0usize;
        for &id in &self.prev {
            let node = &nodes[node_key(id)];
            if node.frame != frame && node.has_measure() {
                measure_count += 1;
            }
        }
        if measure_count == 0 {
            self.measure_index.clear();
            return;
        }
        let table_len = (measure_count * 2).next_power_of_two().max(16);
        self.measure_index.clear();
        self.measure_index
            .resize(table_len, (0, EMPTY_MEASURE_SLOT));
        let mask = table_len - 1;
        for (idx, &id) in self.prev.iter().enumerate() {
            let key_id = node_key(id);
            let node = &nodes[key_id];
            if node.frame == frame || !node.has_measure() {
                continue;
            }
            let Some(context) = contexts.get(key_id) else {
                continue;
            };
            let Some(hash) = context_cache_hash(context) else {
                continue;
            };
            let mut slot = (hash as usize) & mask;
            while self.measure_index[slot].1 != EMPTY_MEASURE_SLOT {
                slot = (slot + 1) & mask;
            }
            self.measure_index[slot] = (hash, idx as u32);
        }
    }

    fn finish(
        &mut self,
        nodes: &SecondaryMap<DefaultKey, CachedNode>,
        frame: u64,
        free_nodes: &mut Vec<NodeId>,
    ) {
        for &id in &self.prev {
            if nodes[node_key(id)].frame != frame {
                free_nodes.push(id);
            }
        }
        let prev_used = self.prev.len();
        let index_used = self.measure_index.len();
        self.prev.clear();
        self.measure_index.clear();
        self.measure_index_built = false;
        self.prev_cursor = 0;
        self.prev_tail = 0;
        self.measure_scan_misses = 0;
        self.measure_index_misses = 0;
        self.plain_leaf_misses = 0;
        shrink_vec(&mut self.prev, &mut self.prev_retention, prev_used);
        shrink_vec(
            &mut self.measure_index,
            &mut self.measure_index_retention,
            index_used,
        );
    }

    fn take_tail_measure(
        &mut self,
        nodes: &SecondaryMap<DefaultKey, CachedNode>,
        frame: u64,
    ) -> Option<NodeId> {
        while self.prev_tail > self.prev_cursor {
            self.prev_tail -= 1;
            let cand = self.prev[self.prev_tail];
            let node = &nodes[node_key(cand)];
            if node.frame != frame && node.has_measure() && !node.has_children() {
                return Some(cand);
            }
        }
        None
    }

    fn shrink_idle(&mut self) {
        shrink_vec(&mut self.prev, &mut self.prev_retention, 0);
        shrink_vec(
            &mut self.measure_index,
            &mut self.measure_index_retention,
            0,
        );
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.prev.capacity() * size_of::<NodeId>()
            + self.measure_index.capacity() * size_of::<(u64, u32)>()
    }
}

struct CachedNode {
    /// The last frame the node was requested in.
    frame: u64,
    /// Index of this node in its scope's `nodes` slice as of `frame`.
    ordinal: u32,
    /// Compact per-node flags not represented on `taffy::style::Style`.
    flags: u8,
}

impl CachedNode {
    const IS_REPLACED: u8 = 1 << 0;
    const FRACTIONAL_X: u8 = 1 << 1;
    const FRACTIONAL_Y: u8 = 1 << 2;
    const HAS_MEASURE: u8 = 1 << 3;
    const HAS_CHILDREN: u8 = 1 << 4;
    const IS_DEFAULT_STYLE: u8 = 1 << 5;

    fn flags_for(request: LayoutRequest<'_>, has_measure: bool, has_children: bool) -> u8 {
        let mut flags = 0;
        if request.is_replaced {
            flags |= Self::IS_REPLACED;
        }
        if is_fractional_along(request.style, Axis::Horizontal) {
            flags |= Self::FRACTIONAL_X;
        }
        if is_fractional_along(request.style, Axis::Vertical) {
            flags |= Self::FRACTIONAL_Y;
        }
        if has_measure {
            flags |= Self::HAS_MEASURE;
        }
        if has_children {
            flags |= Self::HAS_CHILDREN;
        }
        flags
    }

    fn flags_for_default(has_measure: bool, has_children: bool) -> u8 {
        let mut flags = Self::IS_DEFAULT_STYLE;
        if has_measure {
            flags |= Self::HAS_MEASURE;
        }
        if has_children {
            flags |= Self::HAS_CHILDREN;
        }
        flags
    }

    fn is_replaced(&self) -> bool {
        self.flags & Self::IS_REPLACED != 0
    }

    fn is_fractional_along(&self, axis: Axis) -> bool {
        let bit = match axis {
            Axis::Horizontal => Self::FRACTIONAL_X,
            Axis::Vertical => Self::FRACTIONAL_Y,
        };
        self.flags & bit != 0
    }

    fn has_measure(&self) -> bool {
        self.flags & Self::HAS_MEASURE != 0
    }

    fn has_children(&self) -> bool {
        self.flags & Self::HAS_CHILDREN != 0
    }

    fn is_default_style(&self) -> bool {
        self.flags & Self::IS_DEFAULT_STYLE != 0
    }
}

struct LayoutCache {
    scopes: FxHashMap<PathHash, LayoutScope>,
    /// Scopes requested for the first time during the current frame.
    requested_scopes: Vec<PathHash>,
    /// Reusable per-frame scratch entries for scopes that diverged from the previous frame.
    diverged_scopes: Vec<DivergedScope>,
    active_diverged_scopes: usize,
    nodes: SecondaryMap<DefaultKey, CachedNode>,
    /// Nodes no element requested last frame, detached from the tree. A request that
    /// misses reuses one before allocating, and those still unused at the end of this
    /// frame are removed.
    free_nodes: Vec<NodeId>,
    scopes_retention: BufferRetention,
    requested_scopes_retention: BufferRetention,
    diverged_scopes_retention: BufferRetention,
    free_nodes_retention: BufferRetention,
    frame: u64,
    /// Scale factor Taffy's cached device-pixel styles and measurements were computed at.
    scale_factor: Option<f32>,
}

impl Default for LayoutCache {
    fn default() -> Self {
        Self {
            scopes: FxHashMap::default(),
            requested_scopes: Vec::new(),
            diverged_scopes: Vec::new(),
            active_diverged_scopes: 0,
            nodes: SecondaryMap::new(),
            free_nodes: Vec::new(),
            scopes_retention: BufferRetention::default(),
            requested_scopes_retention: BufferRetention::default(),
            diverged_scopes_retention: BufferRetention::default(),
            free_nodes_retention: BufferRetention::default(),
            frame: 1,
            scale_factor: None,
        }
    }
}

const LAYOUT_BUFFER_SHRINK_DIVISOR: usize = 4;
const LAYOUT_BUFFER_SHRINK_FRAMES: u32 = 64;
const MAX_IDLE_LAYOUT_BUFFER_BYTES: usize = 16 * 1024;
const MIN_TAFFY_NODE_CAPACITY: usize = 64;

#[derive(Default)]
struct BufferRetention {
    low_usage_frames: u32,
    peak_low_usage: usize,
}

impl BufferRetention {
    fn reset(&mut self) {
        self.low_usage_frames = 0;
        self.peak_low_usage = 0;
    }

    fn shrink_target(
        &mut self,
        capacity: usize,
        used: usize,
        min_capacity: usize,
    ) -> Option<usize> {
        if capacity > min_capacity && used <= capacity / LAYOUT_BUFFER_SHRINK_DIVISOR {
            self.peak_low_usage = self.peak_low_usage.max(used);
            self.low_usage_frames += 1;
            if self.low_usage_frames >= LAYOUT_BUFFER_SHRINK_FRAMES {
                let target = self.peak_low_usage.saturating_mul(2);
                self.reset();
                if target <= capacity / 2 {
                    return Some(target);
                }
            }
        } else {
            self.reset();
        }
        None
    }
}

fn shrink_vec<T>(vec: &mut Vec<T>, retention: &mut BufferRetention, used: usize) {
    let min_capacity = MAX_IDLE_LAYOUT_BUFFER_BYTES / size_of::<T>().max(1);
    if let Some(target) = retention.shrink_target(vec.capacity(), used, min_capacity) {
        vec.shrink_to(target);
    }
}

fn shrink_map<K: Eq + std::hash::Hash, V>(
    map: &mut FxHashMap<K, V>,
    retention: &mut BufferRetention,
    used: usize,
) {
    let min_capacity = MAX_IDLE_LAYOUT_BUFFER_BYTES / size_of::<(K, V)>().max(1);
    if let Some(target) = retention.shrink_target(map.capacity(), used, min_capacity) {
        map.shrink_to(target);
    }
}

fn new_taffy_tree(capacity: usize) -> TaffyTree {
    let mut taffy = TaffyTree::with_capacity(capacity);
    taffy.disable_rounding();
    taffy
}

fn node_key(id: NodeId) -> DefaultKey {
    KeyData::from_ffi(id.into()).into()
}

const EXPECT_MESSAGE: &str = "we should avoid taffy layout errors by construction if possible";

impl TaffyLayoutEngine {
    pub(crate) fn new() -> Self {
        TaffyLayoutEngine {
            taffy: new_taffy_tree(16),
            contexts: SecondaryMap::new(),
            cache: LayoutCache::default(),
            absolute_layouts: SecondaryMap::new(),
            absolute_layout_generation: 1,
            has_absolute_layouts: false,
            layout_bounds_scratch_space: Vec::new(),
            frame_peak_scratch: 0,
            node_retention: BufferRetention::default(),
            scratch_retention: BufferRetention::default(),
        }
    }

    /// Drops every layout node kept from earlier frames, so the next frame builds its
    /// tree from scratch.
    pub(crate) fn clear_layout_cache(&mut self) {
        self.taffy = new_taffy_tree(0);
        self.contexts = SecondaryMap::new();
        self.cache = LayoutCache::default();
        self.absolute_layouts = SecondaryMap::new();
        self.absolute_layout_generation = 1;
        self.has_absolute_layouts = false;
        self.layout_bounds_scratch_space = Vec::new();
        self.frame_peak_scratch = 0;
        self.node_retention.reset();
        self.scratch_retention.reset();
    }

    /// Clears the layout cache when the window's scale factor changes. Taffy stores styles
    /// and measured leaf sizes in device pixels, so none of the cached layouts apply at a
    /// different scale factor.
    pub(crate) fn clear_if_scale_factor_changed(&mut self, scale_factor: f32) {
        if self
            .cache
            .scale_factor
            .is_some_and(|previous| previous != scale_factor)
        {
            self.clear_layout_cache();
        }
        self.cache.scale_factor = Some(scale_factor);
    }

    #[cfg(test)]
    pub(crate) fn node_count(&self) -> usize {
        self.taffy.total_node_count()
    }

    /// Ends a full frame: nodes that weren't requested during it are evicted.
    pub(crate) fn clear(&mut self) {
        self.cache
            .evict_unrequested(&mut self.taffy, &mut self.contexts, None);
        self.finish_frame();
    }

    /// Ends a frame where reused cached views kept their layout nodes: evicts only
    /// unrequested nodes from scopes requested this frame or explicitly dropped.
    pub(crate) fn clear_dropping(&mut self, dropped: &[PathHash]) {
        self.cache
            .evict_unrequested(&mut self.taffy, &mut self.contexts, Some(dropped));
        self.finish_frame();
    }

    fn finish_frame(&mut self) {
        self.absolute_layout_generation = self.absolute_layout_generation.wrapping_add(1);
        if self.absolute_layout_generation == 0 {
            self.absolute_layouts.clear();
            self.absolute_layout_generation = 1;
        }
        self.has_absolute_layouts = false;

        let scratch_used = self.frame_peak_scratch;
        self.frame_peak_scratch = 0;
        shrink_vec(
            &mut self.layout_bounds_scratch_space,
            &mut self.scratch_retention,
            scratch_used,
        );

        // `TaffyTree` and `SecondaryMap` never shrink their slot arrays in place, so
        // rebuild them once live node counts stay low across the hysteresis window.
        let live_nodes = self.taffy.total_node_count();
        let node_capacity = self
            .cache
            .nodes
            .capacity()
            .max(self.contexts.capacity())
            .max(self.absolute_layouts.capacity());
        if let Some(raw_target) =
            self.node_retention
                .shrink_target(node_capacity, live_nodes, MIN_TAFFY_NODE_CAPACITY)
        {
            let target = if raw_target == 0 {
                0
            } else {
                raw_target.max(MIN_TAFFY_NODE_CAPACITY)
            };
            if target <= node_capacity / 2 {
                self.taffy = new_taffy_tree(target);
                self.contexts = SecondaryMap::new();
                self.absolute_layouts = SecondaryMap::new();
                self.cache.compact_nodes(target);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn node_capacity(&self) -> usize {
        self.cache
            .nodes
            .capacity()
            .max(self.contexts.capacity())
            .max(self.absolute_layouts.capacity())
    }

    #[cfg(test)]
    pub(crate) fn aux_allocated_bytes(&self) -> usize {
        self.absolute_layouts.capacity() * size_of::<(u64, AbsoluteLayout)>()
            + self.layout_bounds_scratch_space.capacity() * size_of::<LayoutId>()
            + self.cache.scopes.capacity() * size_of::<(PathHash, LayoutScope)>()
            + self.cache.requested_scopes.capacity() * size_of::<PathHash>()
            + self.cache.diverged_scopes.capacity() * size_of::<DivergedScope>()
            + self
                .cache
                .diverged_scopes
                .iter()
                .map(DivergedScope::allocated_bytes)
                .sum::<usize>()
            + self.cache.free_nodes.capacity() * size_of::<NodeId>()
    }

    pub(crate) fn requested_scope_count(&self) -> usize {
        self.cache.requested_scopes.len()
    }

    pub(crate) fn parent(&self, id: LayoutId) -> Option<LayoutId> {
        self.taffy.parent(id.0).map(LayoutId::from)
    }

    pub(crate) fn request_layout(
        &mut self,
        scope_hash: PathHash,
        style: LayoutRequest<'_>,
        rem_size: Pixels,
        scale_factor: f32,
        children: &[LayoutId],
    ) -> LayoutId {
        // This is safe because LayoutId is repr(transparent) to taffy::tree::NodeId.
        let children = LayoutId::to_taffy_slice(children);
        let wraps_fractions = self.cache.wraps_fractions(style.style, children);
        let frame = self.cache.frame;
        let has_children = !children.is_empty();

        let (id, style_known_matching, children_known_matching, is_fresh) = if has_children {
            self.acquire_container_node(
                scope_hash,
                style,
                wraps_fractions,
                rem_size,
                scale_factor,
                children,
                frame,
            )
        } else {
            self.acquire_plain_leaf_node(
                scope_hash,
                style,
                wraps_fractions,
                rem_size,
                scale_factor,
                frame,
            )
        };

        if !is_fresh {
            let key_id = node_key(id);
            let node = &mut self.cache.nodes[key_id];
            debug_assert_ne!(
                node.frame, frame,
                "layout node requested twice in one frame"
            );
            let old_is_replaced = node.is_replaced();
            let old_has_measure = node.has_measure();
            node.flags = CachedNode::flags_for(style, false, has_children);
            node.frame = frame;

            if old_has_measure {
                self.contexts.remove(key_id);
                self.taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
            }

            let style_matches = style_known_matching.unwrap_or_else(|| {
                taffy_style_matches(
                    self.taffy.style(id).expect(EXPECT_MESSAGE),
                    style,
                    wraps_fractions,
                    rem_size,
                    scale_factor,
                )
            });
            if !style_matches {
                let taffy_style = to_taffy_style(style, wraps_fractions, rem_size, scale_factor);
                self.taffy.set_style(id, taffy_style).expect(EXPECT_MESSAGE);
            } else if old_is_replaced != style.is_replaced {
                // `is_replaced` alters how `compute_layout` resolves available space
                // even when explicit dimensions produce the same Taffy style.
                self.taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
            }

            let children_changed = match children_known_matching {
                Some(true) => false,
                Some(false) => true,
                None => !self.taffy.child_ids(id).eq(children.iter().copied()),
            };
            if children_changed {
                // Unlike `new_with_children`, this detaches children from their previous parents.
                self.taffy.set_children(id, children).expect(EXPECT_MESSAGE);
                // A child may have been measured as a root before its parent was requested.
                if self.has_absolute_layouts {
                    for &child in children {
                        self.invalidate_absolute_layout(child.into());
                    }
                }
            }
        } else if has_children {
            self.taffy.set_children(id, children).expect(EXPECT_MESSAGE);
            if self.has_absolute_layouts {
                for &child in children {
                    self.invalidate_absolute_layout(child.into());
                }
            }
        }
        id.into()
    }

    /// See [`Window::request_keyed_measure`].
    pub(crate) fn request_keyed_measure<K, F>(
        &mut self,
        scope: PathHash,
        style: LayoutRequest<'_>,
        rem_size: Pixels,
        scale_factor: f32,
        key: K,
        reuse: fn(&mut K, &mut K) -> bool,
        measure: F,
    ) -> LayoutId
    where
        K: 'static,
        F: FnMut(
                &K,
                Size<Option<Pixels>>,
                Size<AvailableSpace>,
                bool,
                &mut Window,
                &mut App,
            ) -> LeafMeasurement
            + 'static,
    {
        self.request_keyed_measure_inner(
            scope,
            Some(style),
            rem_size,
            scale_factor,
            key,
            ReuseCheck::Bool(reuse),
            None,
            measure,
        )
    }

    /// Like [`Self::request_keyed_measure`], with default layout style (`Style::default()`),
    /// a classified [`MeasureReuse`] check, and a fast hash of `K` for O(1) lookup when
    /// unnamed elements shift or scroll within a [`LayoutScope`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_default_hashed_measure<K, F>(
        &mut self,
        scope: PathHash,
        rem_size: Pixels,
        scale_factor: f32,
        key: K,
        reuse: fn(&mut K, &mut K) -> MeasureReuse,
        hash_key: fn(&K) -> u64,
        measure: F,
    ) -> LayoutId
    where
        K: 'static,
        F: FnMut(
                &K,
                Size<Option<Pixels>>,
                Size<AvailableSpace>,
                bool,
                &mut Window,
                &mut App,
            ) -> LeafMeasurement
            + 'static,
    {
        self.request_keyed_measure_inner(
            scope,
            None,
            rem_size,
            scale_factor,
            key,
            ReuseCheck::Classified(reuse),
            Some(hash_key),
            measure,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn request_keyed_measure_inner<K, F>(
        &mut self,
        scope_hash: PathHash,
        style: Option<LayoutRequest<'_>>,
        rem_size: Pixels,
        scale_factor: f32,
        mut key: K,
        reuse: ReuseCheck<K>,
        hash_key: Option<fn(&K) -> u64>,
        mut measure: F,
    ) -> LayoutId
    where
        K: 'static,
        F: FnMut(
                &K,
                Size<Option<Pixels>>,
                Size<AvailableSpace>,
                bool,
                &mut Window,
                &mut App,
            ) -> LeafMeasurement
            + 'static,
    {
        let measure_style = MeasureStyle {
            style,
            wraps_fractions: style.is_some_and(|s| self.cache.wraps_fractions(s.style, &[])),
            rem_size,
            scale_factor,
        };
        let frame = self.cache.frame;
        let taffy = &mut self.taffy;
        let contexts = &mut self.contexts;
        let cache = &mut self.cache;

        let scope = cache.scopes.entry(scope_hash).or_default();
        if scope.frame != frame {
            scope.frame = frame;
            scope.requested = 0;
            scope.diverged = NO_DIVERGED_SCOPE;
            cache.requested_scopes.push(scope_hash);
        }

        let new_ordinal = scope.requested;

        if scope.diverged == NO_DIVERGED_SCOPE {
            let ordinal = new_ordinal as usize;
            if let Some(&cand) = scope.nodes.get(ordinal) {
                let key_id = node_key(cand);
                let node = &cache.nodes[key_id];
                debug_assert_eq!(node.ordinal, new_ordinal);
                if node.has_measure() && !node.has_children() {
                    if let Some(previous) = contexts.get_mut(key_id) {
                        if ordinal + 1 == scope.nodes.len() {
                            // Last node in the scope: no later sibling can claim it, so update
                            // in place without diverging or allocating a new Box.
                            let reused = match replace_measure_in_place(
                                previous, key, reuse, hash_key, measure,
                            ) {
                                Ok(reused) => reused,
                                Err((k, m)) => {
                                    *previous = box_measure(k, hash_key, m);
                                    false
                                }
                            };
                            scope.requested += 1;
                            return Self::finish_reused_measure_node(
                                taffy,
                                &mut cache.nodes[key_id],
                                cand,
                                measure_style,
                                frame,
                                new_ordinal,
                                reused,
                            );
                        }
                        match try_reuse_measure_in_place(previous, key, reuse, hash_key, measure) {
                            Ok(()) => {
                                scope.requested += 1;
                                return Self::finish_reused_measure_node(
                                    taffy,
                                    &mut cache.nodes[key_id],
                                    cand,
                                    measure_style,
                                    frame,
                                    new_ordinal,
                                    true,
                                );
                            }
                            Err((MeasureReuse::ReplaceInPlace, k, m)) => {
                                if let Err((k, m)) =
                                    overwrite_measure_in_place(previous, k, hash_key, m)
                                {
                                    *previous = box_measure(k, hash_key, m);
                                }
                                scope.requested += 1;
                                return Self::finish_reused_measure_node(
                                    taffy,
                                    &mut cache.nodes[key_id],
                                    cand,
                                    measure_style,
                                    frame,
                                    new_ordinal,
                                    false,
                                );
                            }
                            Err((MeasureReuse::Mismatch | MeasureReuse::Reuse, k, m)) => {
                                key = k;
                                measure = m;
                            }
                        }
                    }
                }
                // Diverge: keep `scope.nodes[ordinal..]` in `prev` so shifted or scrolled
                // siblings can still match their previous nodes.
                diverge_scope(
                    scope,
                    &mut cache.diverged_scopes,
                    &mut cache.active_diverged_scopes,
                );
            } else {
                // Past the end of previous nodes: allocate fresh.
                let id = Self::alloc_fresh_measure_node(
                    taffy,
                    &mut cache.nodes,
                    &mut cache.free_nodes,
                    measure_style,
                    frame,
                    new_ordinal,
                );
                scope.nodes.push(id);
                scope.requested += 1;
                contexts.insert(node_key(id), box_measure(key, hash_key, measure));
                taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
                return id.into();
            }
        }

        let diverged = &mut cache.diverged_scopes[scope.diverged as usize];
        diverged.advance_cursor(&cache.nodes, frame);

        let mut cursor_replace_in_place = false;
        let (key, measure) = match 'search: {
            // 1. Check the next expected slot in `prev` first (O(1) lockstep after resync).
            if diverged.prev_cursor < diverged.prev.len() {
                let idx = diverged.prev_cursor;
                let cand = diverged.prev[idx];
                let key_id = node_key(cand);
                let node = &cache.nodes[key_id];
                if node.frame != frame
                    && node.has_measure()
                    && !node.has_children()
                    && let Some(previous) = contexts.get_mut(key_id)
                {
                    match try_reuse_measure_in_place(previous, key, reuse, hash_key, measure) {
                        Ok(()) => break 'search Ok((cand, idx)),
                        Err((decision, k, m)) => {
                            cursor_replace_in_place = decision == MeasureReuse::ReplaceInPlace;
                            key = k;
                            measure = m;
                        }
                    }
                }
            }

            // 2. Fast forward scan before building the hash index: small scrolls (1..8 rows),
            // cursor blinks, and single-line edits find their match or exit without hashing the
            // entire remaining scope. Unhashed measures always use the bounded scan even if a
            // hashed sibling in the same scope already built `measure_index`.
            let use_index = hash_key.is_some()
                && (diverged.measure_index_built
                    || (diverged.measure_scan_misses >= 2
                        && diverged.prev.len() >= MIN_PREV_FOR_MEASURE_INDEX));

            if !use_index {
                let scan_limit = if hash_key.is_some() {
                    MAX_MEASURE_FAST_SCAN
                } else {
                    MAX_UNHASHED_MEASURE_SCAN
                };
                let mut checked = 0usize;
                for idx in (diverged.prev_cursor + 1)..diverged.prev.len() {
                    let cand = diverged.prev[idx];
                    let key_id = node_key(cand);
                    let node = &cache.nodes[key_id];
                    if node.frame == frame || !node.has_measure() || node.has_children() {
                        continue;
                    }
                    checked += 1;
                    if let Some(previous) = contexts.get_mut(key_id) {
                        match try_reuse_measure_in_place(previous, key, reuse, hash_key, measure) {
                            Ok(()) => break 'search Ok((cand, idx)),
                            Err((_, k, m)) => {
                                key = k;
                                measure = m;
                            }
                        }
                    }
                    if checked >= scan_limit {
                        break;
                    }
                }
                if checked > 0 {
                    diverged.measure_scan_misses = diverged.measure_scan_misses.saturating_add(1);
                }
            }

            // 3. After repeated misses on a large scope, lazily index remaining measure nodes
            // for O(1) lookup across large scrolls, upward scrolls, and reorders.
            if let Some(hash_fn) = hash_key
                && use_index
            {
                diverged.build_measure_index(&cache.nodes, contexts, frame);
                if !diverged.measure_index.is_empty() {
                    let target_hash = hash_fn(&key);
                    let mask = diverged.measure_index.len() - 1;
                    let mut slot = (target_hash as usize) & mask;
                    let mut backward_matches = SmallVec::<[usize; 4]>::new();
                    loop {
                        let (slot_hash, raw_idx) = diverged.measure_index[slot];
                        if raw_idx == EMPTY_MEASURE_SLOT {
                            break;
                        }
                        if slot_hash == target_hash {
                            let idx = raw_idx as usize;
                            let cand = diverged.prev[idx];
                            let key_id = node_key(cand);
                            if cache.nodes[key_id].frame != frame {
                                if idx >= diverged.prev_cursor {
                                    if let Some(previous) = contexts.get_mut(key_id) {
                                        match try_reuse_measure_in_place(
                                            previous, key, reuse, hash_key, measure,
                                        ) {
                                            Ok(()) => break 'search Ok((cand, idx)),
                                            Err((_, k, m)) => {
                                                key = k;
                                                measure = m;
                                            }
                                        }
                                    }
                                } else {
                                    backward_matches.push(idx);
                                }
                            }
                        }
                        slot = (slot + 1) & mask;
                    }
                    for idx in backward_matches {
                        let cand = diverged.prev[idx];
                        let key_id = node_key(cand);
                        if cache.nodes[key_id].frame != frame
                            && let Some(previous) = contexts.get_mut(key_id)
                        {
                            match try_reuse_measure_in_place(
                                previous, key, reuse, hash_key, measure,
                            ) {
                                Ok(()) => break 'search Ok((cand, idx)),
                                Err((_, k, m)) => {
                                    key = k;
                                    measure = m;
                                }
                            }
                        }
                    }
                    diverged.measure_index_misses = diverged.measure_index_misses.saturating_add(1);
                }
            }
            Err((key, measure))
        } {
            Ok((cand, idx)) => {
                diverged.prev_cursor = idx + 1;
                diverged.measure_scan_misses = 0;
                diverged.measure_index_misses = 0;
                scope.nodes.push(cand);
                scope.requested += 1;
                return Self::finish_reused_measure_node(
                    taffy,
                    &mut cache.nodes[node_key(cand)],
                    cand,
                    measure_style,
                    frame,
                    new_ordinal,
                    true,
                );
            }
            Err(unmatched) => unmatched,
        };

        // 4. Update an existing measure node in place when `prev[prev_cursor]` is the same
        // element with changed measurement inputs, or when repeated index misses indicate a
        // bulk replacement (stealing from `prev_tail` so upward scrolls do not overwrite
        // surviving front rows).
        let in_place_cand = if cursor_replace_in_place {
            let cand = diverged.prev[diverged.prev_cursor];
            diverged.prev_cursor += 1;
            Some(cand)
        } else if diverged.measure_index_misses >= MAX_MEASURE_INDEX_MISSES_BEFORE_IN_PLACE {
            diverged.take_tail_measure(&cache.nodes, frame)
        } else {
            None
        };
        if let Some(cand) = in_place_cand {
            let key_id = node_key(cand);
            if let Some(previous) = contexts.get_mut(key_id) {
                if let Err((k, m)) = overwrite_measure_in_place(previous, key, hash_key, measure) {
                    *previous = box_measure(k, hash_key, m);
                }
            } else {
                contexts.insert(key_id, box_measure(key, hash_key, measure));
            }
            scope.nodes.push(cand);
            scope.requested += 1;
            return Self::finish_reused_measure_node(
                taffy,
                &mut cache.nodes[key_id],
                cand,
                measure_style,
                frame,
                new_ordinal,
                false,
            );
        }

        // 5. No matching previous node: allocate fresh without stealing `prev[prev_cursor]`.
        let id = Self::alloc_fresh_measure_node(
            taffy,
            &mut cache.nodes,
            &mut cache.free_nodes,
            measure_style,
            frame,
            new_ordinal,
        );
        scope.nodes.push(id);
        scope.requested += 1;
        contexts.insert(node_key(id), box_measure(key, hash_key, measure));
        taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
        id.into()
    }

    fn finish_reused_measure_node(
        taffy: &mut TaffyTree,
        node: &mut CachedNode,
        id: NodeId,
        measure_style: MeasureStyle<'_>,
        frame: u64,
        new_ordinal: u32,
        reused: bool,
    ) -> LayoutId {
        debug_assert_ne!(
            node.frame, frame,
            "layout node requested twice in one frame"
        );
        let old_is_replaced = node.is_replaced();
        let old_is_default = node.is_default_style();
        node.frame = frame;
        node.ordinal = new_ordinal;
        match measure_style.style {
            None => {
                node.flags = CachedNode::flags_for_default(true, false);
                if !old_is_default {
                    let default_style = default_taffy_style();
                    if *taffy.style(id).expect(EXPECT_MESSAGE) != default_style {
                        taffy.set_style(id, default_style).expect(EXPECT_MESSAGE);
                    } else if old_is_replaced || !reused {
                        taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
                    }
                } else if !reused {
                    taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
                }
            }
            Some(style) => {
                node.flags = CachedNode::flags_for(style, true, false);
                if !taffy_style_matches(
                    taffy.style(id).expect(EXPECT_MESSAGE),
                    style,
                    measure_style.wraps_fractions,
                    measure_style.rem_size,
                    measure_style.scale_factor,
                ) {
                    let taffy_style = to_taffy_style(
                        style,
                        measure_style.wraps_fractions,
                        measure_style.rem_size,
                        measure_style.scale_factor,
                    );
                    taffy.set_style(id, taffy_style).expect(EXPECT_MESSAGE);
                } else if old_is_replaced != style.is_replaced || !reused {
                    taffy.mark_dirty(id).expect(EXPECT_MESSAGE);
                }
            }
        }
        id.into()
    }

    fn alloc_fresh_measure_node(
        taffy: &mut TaffyTree,
        nodes: &mut SecondaryMap<DefaultKey, CachedNode>,
        free_nodes: &mut Vec<NodeId>,
        measure_style: MeasureStyle<'_>,
        frame: u64,
        ordinal: u32,
    ) -> NodeId {
        match measure_style.style {
            None => {
                let flags = CachedNode::flags_for_default(true, false);
                if let Some(id) = free_nodes.pop() {
                    let node = &mut nodes[node_key(id)];
                    if !node.is_default_style() {
                        taffy
                            .set_style(id, default_taffy_style())
                            .expect(EXPECT_MESSAGE);
                    }
                    node.frame = frame;
                    node.ordinal = ordinal;
                    node.flags = flags;
                    id
                } else {
                    let id = taffy.new_leaf(default_taffy_style()).expect(EXPECT_MESSAGE);
                    nodes.insert(
                        node_key(id),
                        CachedNode {
                            frame,
                            ordinal,
                            flags,
                        },
                    );
                    id
                }
            }
            Some(style) => Self::alloc_fresh_node(
                taffy,
                nodes,
                free_nodes,
                style,
                measure_style.wraps_fractions,
                measure_style.rem_size,
                measure_style.scale_factor,
                frame,
                ordinal,
                true,
                false,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn alloc_fresh_node(
        taffy: &mut TaffyTree,
        nodes: &mut SecondaryMap<DefaultKey, CachedNode>,
        free_nodes: &mut Vec<NodeId>,
        style: LayoutRequest<'_>,
        wraps_fractions: bool,
        rem_size: Pixels,
        scale_factor: f32,
        frame: u64,
        ordinal: u32,
        has_measure: bool,
        has_children: bool,
    ) -> NodeId {
        let taffy_style = to_taffy_style(style, wraps_fractions, rem_size, scale_factor);
        let flags = CachedNode::flags_for(style, has_measure, has_children);
        if let Some(id) = free_nodes.pop() {
            taffy.set_style(id, taffy_style).expect(EXPECT_MESSAGE);
            let node = &mut nodes[node_key(id)];
            node.frame = frame;
            node.ordinal = ordinal;
            node.flags = flags;
            id
        } else {
            let id = taffy.new_leaf(taffy_style).expect(EXPECT_MESSAGE);
            nodes.insert(
                node_key(id),
                CachedNode {
                    frame,
                    ordinal,
                    flags,
                },
            );
            id
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_container_node(
        &mut self,
        scope_hash: PathHash,
        style: LayoutRequest<'_>,
        wraps_fractions: bool,
        rem_size: Pixels,
        scale_factor: f32,
        children: &[NodeId],
        frame: u64,
    ) -> (NodeId, Option<bool>, Option<bool>, bool) {
        let taffy = &mut self.taffy;
        let cache = &mut self.cache;
        let scope = cache.scopes.entry(scope_hash).or_default();
        if scope.frame != frame {
            scope.frame = frame;
            scope.requested = 0;
            scope.diverged = NO_DIVERGED_SCOPE;
            cache.requested_scopes.push(scope_hash);
        }
        let new_ordinal = scope.requested;

        if scope.diverged == NO_DIVERGED_SCOPE {
            let ordinal = new_ordinal as usize;
            if let Some(&cand) = scope.nodes.get(ordinal) {
                let node = &cache.nodes[node_key(cand)];
                debug_assert_eq!(node.ordinal, new_ordinal);
                let mut suffix_parent = None;
                if !node.has_measure() && node.has_children() {
                    let style_matches = taffy_style_matches(
                        taffy.style(cand).expect(EXPECT_MESSAGE),
                        style,
                        wraps_fractions,
                        rem_size,
                        scale_factor,
                    );
                    let children_match = taffy.child_ids(cand).eq(children.iter().copied());
                    if style_matches && children_match {
                        scope.requested += 1;
                        return (cand, Some(true), Some(true), false);
                    }
                    // Check whether any child points to `cand` or to another unclaimed container
                    // in this scope.
                    match Self::find_parent_in_scope_suffix(
                        taffy,
                        &cache.nodes,
                        children,
                        &scope.nodes,
                        ordinal,
                        frame,
                    ) {
                        Some((parent_id, _)) if parent_id == cand => {
                            scope.requested += 1;
                            return (cand, Some(style_matches), Some(children_match), false);
                        }
                        Some(hint) => suffix_parent = Some(hint),
                        None => {
                            // If `cand` is the last node in the scope or its previous children
                            // were already replaced in this frame, reuse `cand` in place.
                            if ordinal + 1 == scope.nodes.len()
                                || taffy
                                    .child_ids(cand)
                                    .any(|child| cache.nodes[node_key(child)].frame == frame)
                            {
                                scope.requested += 1;
                                return (cand, Some(style_matches), Some(children_match), false);
                            }
                        }
                    }
                } else {
                    // `cand` was a leaf, not a container: check if a child points directly to
                    // our previous container ahead in `scope.nodes`.
                    suffix_parent = Self::find_parent_in_scope_suffix(
                        taffy,
                        &cache.nodes,
                        children,
                        &scope.nodes,
                        ordinal,
                        frame,
                    );
                }
                let idx = diverge_scope(
                    scope,
                    &mut cache.diverged_scopes,
                    &mut cache.active_diverged_scopes,
                );
                if let Some((parent_id, parent_ord)) = suffix_parent {
                    let diverged = &mut cache.diverged_scopes[idx];
                    diverged.prev_cursor = parent_ord - diverged.prev_base + 1;
                    scope.nodes.push(parent_id);
                    scope.requested += 1;
                    cache.nodes[node_key(parent_id)].ordinal = new_ordinal;
                    return (parent_id, None, None, false);
                }
            } else {
                let id = Self::alloc_fresh_node(
                    taffy,
                    &mut cache.nodes,
                    &mut cache.free_nodes,
                    style,
                    wraps_fractions,
                    rem_size,
                    scale_factor,
                    frame,
                    new_ordinal,
                    false,
                    true,
                );
                scope.nodes.push(id);
                scope.requested += 1;
                return (id, Some(true), Some(false), true);
            }
        }

        let diverged = &mut cache.diverged_scopes[scope.diverged as usize];
        diverged.advance_cursor(&cache.nodes, frame);

        // 1. Check `prev[prev_cursor]` first: after a child measure resynced `prev_cursor`,
        // `prev[prev_cursor]` is usually this exact container.
        if diverged.prev_cursor < diverged.prev.len() {
            let cand = diverged.prev[diverged.prev_cursor];
            let node = &cache.nodes[node_key(cand)];
            if node.frame != frame && !node.has_measure() && node.has_children() {
                let children_match = taffy.child_ids(cand).eq(children.iter().copied());
                if children_match
                    || children
                        .iter()
                        .rev()
                        .any(|&c| taffy.parent(c) == Some(cand))
                {
                    diverged.prev_cursor += 1;
                    scope.nodes.push(cand);
                    scope.requested += 1;
                    cache.nodes[node_key(cand)].ordinal = new_ordinal;
                    return (cand, None, Some(children_match), false);
                }
            }
        }

        // 2. O(1) parent-pointer recovery from reused children.
        let mut recovered_parent: Option<(NodeId, usize)> = None;
        for &child in children.iter().rev() {
            let Some(parent_id) = taffy.parent(child) else {
                continue;
            };
            let Some(parent_node) = cache.nodes.get(node_key(parent_id)) else {
                continue;
            };
            if parent_node.frame == frame || parent_node.has_measure() {
                continue;
            }
            let Some(prev_idx) = (parent_node.ordinal as usize).checked_sub(diverged.prev_base)
            else {
                continue;
            };
            if diverged.prev.get(prev_idx) != Some(&parent_id) {
                continue;
            }
            if prev_idx >= diverged.prev_cursor {
                recovered_parent = Some((parent_id, prev_idx));
                break;
            } else if recovered_parent.is_none() {
                recovered_parent = Some((parent_id, prev_idx));
            }
        }
        if let Some((parent_id, prev_idx)) = recovered_parent {
            if prev_idx < diverged.prev_tail {
                diverged.prev_cursor = prev_idx + 1;
            }
            scope.nodes.push(parent_id);
            scope.requested += 1;
            cache.nodes[node_key(parent_id)].ordinal = new_ordinal;
            return (parent_id, None, None, false);
        }

        // 3. No matching previous container: allocate fresh without stealing `prev[prev_cursor]`.
        let id = Self::alloc_fresh_node(
            taffy,
            &mut cache.nodes,
            &mut cache.free_nodes,
            style,
            wraps_fractions,
            rem_size,
            scale_factor,
            frame,
            new_ordinal,
            false,
            true,
        );
        scope.nodes.push(id);
        scope.requested += 1;
        (id, Some(true), Some(false), true)
    }

    fn find_parent_in_scope_suffix(
        taffy: &TaffyTree,
        nodes: &SecondaryMap<DefaultKey, CachedNode>,
        children: &[NodeId],
        scope_nodes: &[NodeId],
        start: usize,
        frame: u64,
    ) -> Option<(NodeId, usize)> {
        for &child in children.iter().rev() {
            let Some(parent_id) = taffy.parent(child) else {
                continue;
            };
            let Some(parent_node) = nodes.get(node_key(parent_id)) else {
                continue;
            };
            if parent_node.frame == frame || parent_node.has_measure() {
                continue;
            }
            let parent_ord = parent_node.ordinal as usize;
            if parent_ord >= start && scope_nodes.get(parent_ord) == Some(&parent_id) {
                return Some((parent_id, parent_ord));
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn acquire_plain_leaf_node(
        &mut self,
        scope_hash: PathHash,
        style: LayoutRequest<'_>,
        wraps_fractions: bool,
        rem_size: Pixels,
        scale_factor: f32,
        frame: u64,
    ) -> (NodeId, Option<bool>, Option<bool>, bool) {
        let taffy = &mut self.taffy;
        let cache = &mut self.cache;
        let scope = cache.scopes.entry(scope_hash).or_default();
        if scope.frame != frame {
            scope.frame = frame;
            scope.requested = 0;
            scope.diverged = NO_DIVERGED_SCOPE;
            cache.requested_scopes.push(scope_hash);
        }
        let new_ordinal = scope.requested;

        if scope.diverged == NO_DIVERGED_SCOPE {
            let ordinal = new_ordinal as usize;
            if let Some(&cand) = scope.nodes.get(ordinal) {
                let node = &cache.nodes[node_key(cand)];
                debug_assert_eq!(node.ordinal, new_ordinal);
                if !node.has_measure() && !node.has_children() {
                    if taffy_style_matches(
                        taffy.style(cand).expect(EXPECT_MESSAGE),
                        style,
                        wraps_fractions,
                        rem_size,
                        scale_factor,
                    ) {
                        scope.requested += 1;
                        return (cand, Some(true), Some(true), false);
                    }
                    if ordinal + 1 == scope.nodes.len() {
                        scope.requested += 1;
                        return (cand, Some(false), Some(true), false);
                    }
                }
                diverge_scope(
                    scope,
                    &mut cache.diverged_scopes,
                    &mut cache.active_diverged_scopes,
                );
            } else {
                let id = Self::alloc_fresh_node(
                    taffy,
                    &mut cache.nodes,
                    &mut cache.free_nodes,
                    style,
                    wraps_fractions,
                    rem_size,
                    scale_factor,
                    frame,
                    new_ordinal,
                    false,
                    false,
                );
                scope.nodes.push(id);
                scope.requested += 1;
                return (id, Some(true), Some(true), true);
            }
        }

        let diverged = &mut cache.diverged_scopes[scope.diverged as usize];
        diverged.advance_cursor(&cache.nodes, frame);

        // 1. Check `prev[prev_cursor]` first.
        let mut cursor_is_plain_leaf = false;
        if diverged.prev_cursor < diverged.prev.len() {
            let cand = diverged.prev[diverged.prev_cursor];
            let node = &cache.nodes[node_key(cand)];
            if node.frame != frame && !node.has_measure() && !node.has_children() {
                cursor_is_plain_leaf = true;
                if taffy_style_matches(
                    taffy.style(cand).expect(EXPECT_MESSAGE),
                    style,
                    wraps_fractions,
                    rem_size,
                    scale_factor,
                ) {
                    diverged.prev_cursor += 1;
                    diverged.plain_leaf_misses = 0;
                    scope.nodes.push(cand);
                    scope.requested += 1;
                    cache.nodes[node_key(cand)].ordinal = new_ordinal;
                    return (cand, Some(true), Some(true), false);
                }
            }
        }

        // 2. Bounded forward scan for a matching plain leaf.
        let mut checked = 0usize;
        let scan_end =
            (diverged.prev_cursor + 1 + MAX_PLAIN_LEAF_SCAN_SLOTS).min(diverged.prev.len());
        for idx in (diverged.prev_cursor + 1)..scan_end {
            let cand = diverged.prev[idx];
            let node = &cache.nodes[node_key(cand)];
            if node.frame == frame || node.has_measure() || node.has_children() {
                continue;
            }
            checked += 1;
            if taffy_style_matches(
                taffy.style(cand).expect(EXPECT_MESSAGE),
                style,
                wraps_fractions,
                rem_size,
                scale_factor,
            ) {
                diverged.prev_cursor = idx + 1;
                diverged.plain_leaf_misses = 0;
                scope.nodes.push(cand);
                scope.requested += 1;
                cache.nodes[node_key(cand)].ordinal = new_ordinal;
                return (cand, Some(true), Some(true), false);
            }
            if checked >= MAX_PLAIN_LEAF_LOOKAHEAD {
                break;
            }
        }

        // 3. If several consecutive plain leaves missed against plain leaves at `prev_cursor`,
        // reuse `prev[prev_cursor]` in place so bulk style updates don't thrash.
        if cursor_is_plain_leaf {
            if diverged.plain_leaf_misses >= 2 {
                let cand = diverged.prev[diverged.prev_cursor];
                diverged.prev_cursor += 1;
                scope.nodes.push(cand);
                scope.requested += 1;
                cache.nodes[node_key(cand)].ordinal = new_ordinal;
                return (cand, Some(false), Some(true), false);
            }
            diverged.plain_leaf_misses = diverged.plain_leaf_misses.saturating_add(1);
        }

        let id = Self::alloc_fresh_node(
            taffy,
            &mut cache.nodes,
            &mut cache.free_nodes,
            style,
            wraps_fractions,
            rem_size,
            scale_factor,
            frame,
            new_ordinal,
            false,
            false,
        );
        scope.nodes.push(id);
        scope.requested += 1;
        (id, Some(true), Some(true), true)
    }

    pub(crate) fn with_measure_key_mut<K, F, R>(
        &mut self,
        id: LayoutId,
        f: impl FnOnce(&mut K) -> R,
    ) -> Option<R>
    where
        K: 'static,
        F: FnMut(
                &K,
                Size<Option<Pixels>>,
                Size<AvailableSpace>,
                bool,
                &mut Window,
                &mut App,
            ) -> LeafMeasurement
            + 'static,
    {
        let context = self.contexts.get_mut(node_key(id.into()))?;
        with_context_measure_key_mut::<K, F, R>(context, f)
    }

    /// Treats any `auto` dimension of the given node's style as filling `size`.
    ///
    /// This is applied to window roots before layout so they behave like the
    /// root element on the web, which stretches to fill the initial containing
    /// block (the viewport) unless given an explicit size. The node's margins are
    /// kept inside `size`. Explicitly styled dimensions are preserved.
    ///
    /// If the node has an aspect ratio and one explicit dimension, those determine
    /// the other dimension instead.
    pub(crate) fn stretch_auto_size_to_fill(
        &mut self,
        id: LayoutId,
        size: Size<Pixels>,
        scale_factor: f32,
    ) {
        let style = self.taffy.style(id.0).expect(EXPECT_MESSAGE);
        let stretch_width = style.size.width.is_auto();
        let stretch_height = style.size.height.is_auto();
        if !stretch_width && !stretch_height {
            return;
        }
        if stretch_width != stretch_height && style.aspect_ratio.is_some() {
            return;
        }
        // Layout moves an absolutely positioned root by its insets, so they take up space too.
        let insets = if style.position == taffy::style::Position::Absolute {
            let size = size.map(|side| Some(round_to_device_pixel(side.0, scale_factor)));
            style
                .inset
                .resolve_or_zero(TaffySize::from(size), |_, _| 0.0)
        } else {
            TaffyRect::zero()
        };
        let mut style = style.clone();
        let size = size.map(|length| round_to_device_pixel(length.0, scale_factor));
        let margin = style.margin.resolve_or_zero(Some(size.width), |_, _| 0.0);
        if stretch_width {
            let width = size.width - margin.left - margin.right;
            style.size.width = taffy::style::Dimension::length(width.max(0.0));
        }
        if stretch_height {
            let height = size.height - margin.top - margin.bottom;
            style.size.height = taffy::style::Dimension::length(height.max(0.0));
        }
        if stretch_width {
            let width = style.size.width.value() - insets.left - insets.right;
            style.size.width = taffy::style::Dimension::length(width.max(0.0));
        }
        if stretch_height {
            let height = style.size.height.value() - insets.top - insets.bottom;
            style.size.height = taffy::style::Dimension::length(height.max(0.0));
        }
        self.taffy.set_style(id.0, style).expect(EXPECT_MESSAGE);
        if let Some(node) = self.cache.nodes.get_mut(node_key(id.0)) {
            node.flags &= !CachedNode::IS_DEFAULT_STYLE;
        }
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn count_all_children(&self, parent: LayoutId) -> anyhow::Result<u32> {
        let mut count = 0;

        for child in self.taffy.children(parent.0)? {
            // Count this child.
            count += 1;

            // Count all of this child's children.
            count += self.count_all_children(LayoutId(child))?
        }

        Ok(count)
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn max_depth(&self, depth: u32, parent: LayoutId) -> anyhow::Result<u32> {
        println!(
            "{parent:?} at depth {depth} has {} children",
            self.taffy.child_count(parent.0)
        );

        let mut max_child_depth = 0;

        for child in self.taffy.children(parent.0)? {
            max_child_depth = std::cmp::max(max_child_depth, self.max_depth(0, LayoutId(child))?);
        }

        Ok(depth + 1 + max_child_depth)
    }

    // Used to understand performance
    #[allow(dead_code)]
    fn get_edges(&self, parent: LayoutId) -> anyhow::Result<Vec<(LayoutId, LayoutId)>> {
        let mut edges = Vec::new();

        for child in self.taffy.children(parent.0)? {
            edges.push((parent, LayoutId(child)));

            edges.extend(self.get_edges(LayoutId(child))?);
        }

        Ok(edges)
    }

    #[cfg_attr(feature = "stacker", stacksafe::stacksafe)]
    pub(crate) fn compute_layout(
        &mut self,
        id: LayoutId,
        available_space: Size<AvailableSpace>,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Leaving this here until we have a better instrumentation approach.
        // println!("Laying out {} children", self.count_all_children(id)?);
        // println!("Max layout depth: {}", self.max_depth(0, id)?);

        // Output the edges (branches) of the tree in Mermaid format for visualization.
        // println!("Edges:");
        // for (a, b) in self.get_edges(id)? {
        //     println!("N{} --> N{}", u64::from(a), u64::from(b));
        // }
        //

        // A node computed as a root may still be attached to a parent from an earlier
        // frame that no element requested in this one. Its layout must not be relative to
        // that parent.
        let cache = &self.cache;
        if let Some(parent) = self.taffy.parent(id.0)
            && cache
                .nodes
                .get(node_key(parent))
                .is_none_or(|node| node.frame != cache.frame)
        {
            self.taffy.remove_child(parent, id.0).expect(EXPECT_MESSAGE);
        }

        self.invalidate_absolute_layout(id);

        let scale_factor = window.scale_factor();

        let transform = |v: AvailableSpace| match v {
            AvailableSpace::Definite(pixels) => {
                AvailableSpace::Definite(Pixels(scale_to_device_pixels(pixels.0, scale_factor)))
            }
            AvailableSpace::MinContent => AvailableSpace::MinContent,
            AvailableSpace::MaxContent => AvailableSpace::MaxContent,
        };
        let available_space = size(
            transform(available_space.width),
            // Both constraints mean the same height in CSS, but Taffy collapses rows of a grid
            // under a min-content one: <https://github.com/DioxusLabs/taffy/issues/1403>
            match transform(available_space.height) {
                AvailableSpace::MinContent => AvailableSpace::MaxContent,
                height @ (AvailableSpace::Definite(_) | AvailableSpace::MaxContent) => height,
            },
        );

        let nodes = &self.cache.nodes;
        let contexts = &mut self.contexts;
        self.taffy
            .compute_layout_with_measure(
                id.into(),
                available_space.into(),
                |input, id, _, style| {
                    let node_context = contexts.get_mut(node_key(id));
                    let mut first_baseline = None;
                    let mut output = taffy::compute_leaf_layout(
                        input,
                        style,
                        |_, _| 0.0,
                        |known_dimensions, available_space| {
                            let Some(node_context) = node_context else {
                                return taffy::geometry::Size::default();
                            };

                            let insets = nodes[node_key(id)]
                                .is_replaced()
                                .then(|| replaced_element_insets(style, input.parent_size.width));
                            let available_space = if let Some(insets) = insets {
                                replaced_element_space(&input, style, available_space, insets)
                            } else {
                                available_space
                            };
                            let to_logical = |d| logical_measurement_limit(d, scale_factor);
                            // На заданной оси используем доступное место с учётом
                            // того, измеряет элемент содержимое или внешнюю рамку.
                            let known_size =
                                |known: Option<f32>, available: TaffyAvailableSpace| {
                                    known.and(available.into_option()).map(to_logical)
                                };
                            let known_dimensions = Size {
                                width: known_size(known_dimensions.width, available_space.width),
                                height: known_size(known_dimensions.height, available_space.height),
                            };

                            let available_space: Size<AvailableSpace> = available_space.into();
                            let untransform = |ev: AvailableSpace| match ev {
                                AvailableSpace::Definite(pixels) => {
                                    AvailableSpace::Definite(to_logical(pixels.0))
                                }
                                AvailableSpace::MinContent => AvailableSpace::MinContent,
                                AvailableSpace::MaxContent => AvailableSpace::MaxContent,
                            };
                            let available_space = size(
                                untransform(available_space.width),
                                untransform(available_space.height),
                            );

                            let final_layout = input.run_mode == taffy::RunMode::PerformLayout;
                            let LeafMeasurement {
                                size,
                                first_baseline: measured_baseline,
                            } = node_context.measure(
                                known_dimensions,
                                available_space,
                                final_layout,
                                window,
                                cx,
                            );
                            first_baseline = measured_baseline
                                .map(|baseline| round_to_device_pixel(baseline.0, scale_factor));
                            let measured: TaffySize<f32> =
                                snap_measured_size_to_device_pixels(size, scale_factor).into();
                            if let Some(insets) = insets {
                                (measured - insets).map(|d| d.max(0.))
                            } else {
                                measured
                            }
                        },
                    );
                    // Taffy makes a flex container without a set size as large as the content of
                    // its items. It limits an item with children to its maximum size, but not a
                    // leaf such as a list: <https://github.com/DioxusLabs/taffy/issues/1424>
                    if input.sizing_mode == taffy::SizingMode::ContentSize {
                        let maximum =
                            input
                                .known_dimensions
                                .zip_map(style.max_size, |known, maximum| match known {
                                    Some(_) => None,
                                    None => taffy::style::Dimension::from(maximum).into_option(),
                                });
                        output.size = output.size.maybe_min(maximum);
                    }
                    // The measured content starts below the node's top padding and border.
                    let inset = |edge: taffy::style::LengthPercentage| {
                        edge.resolve_or_zero(input.parent_size.width, |_, _| 0.0)
                    };
                    let content_top = inset(style.padding.top) + inset(style.border.top);
                    output.baselines.first = first_baseline.map(|baseline| content_top + baseline);
                    output
                },
            )
            .expect(EXPECT_MESSAGE);

        if let AvailableSpace::Definite(width) = available_space.width {
            self.resolve_auto_margins_of_root(id, width.0, scale_factor);
        }
    }

    /// Taffy counts the `auto` margins of a root as zero, so it always starts at the left.
    /// Gives them the free width, as they get in any other block element.
    fn resolve_auto_margins_of_root(
        &mut self,
        id: LayoutId,
        available_width: f32,
        scale_factor: f32,
    ) {
        if self.taffy.parent(id.0).is_some() {
            return;
        }
        let style = self.taffy.style(id.0).expect(EXPECT_MESSAGE);
        // Taffy does resolve the margins of absolute roots.
        if !style.margin.left.is_auto() || style.position == taffy::style::Position::Absolute {
            return;
        }
        let share = if style.margin.right.is_auto() {
            0.5
        } else {
            1.
        };
        let layout = self.taffy.layout(id.0).expect(EXPECT_MESSAGE);
        let free_width = available_width - layout.size.width - layout.margin.right;
        let mut outer_origin = Point::<f32>::from(layout.location);
        outer_origin.x += free_width.max(0.) * share;
        let bounds = Self::snap_absolute_bounds(outer_origin, layout.size.into(), scale_factor);
        self.absolute_layouts.insert(
            node_key(id.0),
            (
                self.absolute_layout_generation,
                AbsoluteLayout {
                    bounds,
                    outer_origin,
                },
            ),
        );
        self.has_absolute_layouts = true;
    }

    // Pixel snapping
    //
    // Painting primitives at non-integer pixel coordinates produces blurry
    // output. Pixel snapping converts layout coordinates into integer
    // device-pixel coordinates so painted edges land exactly on physical
    // pixel boundaries.
    //
    // Non-integer coordinates can arise for several reasons, including:
    //   - flex distribution, percentages, centering, and text measurement
    //     can produce fractional element sizes and positions;
    //   - at fractional scale factors (for example 125% or 150%), integer
    //     logical-pixel values can map to non-integer device-pixel values.
    //
    // We pixel-snap by rounding in device-pixel space, after multiplying
    // by `scale_factor`, so that snapping targets physical pixels. Bounds
    // are divided by `scale_factor` before being returned to GPUI.
    //
    // Midpoints are rounded toward zero. This is a stylistic choice: a
    // 1-logical-pixel line at 150% scale should render as 1 dp rather than
    // 2 dp.
    //
    // Pixel snapping is done in two phases:
    //
    //  1. Pre-layout metric snapping. Before Taffy computes layout, all
    //     authored absolute lengths are rounded in `to_taffy`. This
    //     includes borders, padding, gaps, and explicit sizes.
    //     Custom-measured leaf nodes have their measured sizes rounded up
    //     to integer device-pixel lengths.
    //
    //  2. Post-layout edge snapping. After Taffy resolves the tree, layout
    //     relationships such as flex shares, grid tracks, percentages, and
    //     centering can produce new fractional edge positions. Boxes now
    //     have edges in absolute coordinates, and snapping must decide
    //     where those edges land on the device-pixel grid.
    //
    // Ideally, post-layout snapping would satisfy:
    //
    //  - Edge closure. Two raw layout edges at the same absolute position
    //    should snap to the same pixel column.
    //  - Translation stability. A component's internal geometry should not
    //    change when it moves to a new absolute position.
    //
    // These goals are in tension because rounding is not associative.
    // The simple local schemes make different tradeoffs:
    //
    //  - Absolute edge rounding gives each window coordinate one answer,
    //    so coincident edges always close globally. But a span's snapped
    //    length is `round(far) - round(near)`, which may change by 1 dp
    //    as its absolute origin moves.
    //
    //  - Parent-relative edge rounding rounds each child inside its
    //    parent's coordinate space. This guarantees translation stability,
    //    but a shared edge reached through different parents can
    //    accumulate different rounding, causing non-closure between
    //    cousins.
    //
    //  - Length rounding rounds each width, height, and thickness
    //    independently and then places boxes from those rounded lengths.
    //    Sizes stay stable under translation, but neighboring boxes derive
    //    their shared boundary from different sources, so closure is not
    //    guaranteed.
    //
    // We apply absolute edge rounding for each element's outer box in
    // post-layout rounding to preserve closure. Absolute border and padding
    // lengths keep their pre-layout snapped values regardless of position.
    //
    // The distance between snapped edges can nevertheless differ from
    // the resolved padding by a device pixel. For example, -0.5 and 1.5
    // snap to 0 and 1. Scroll containers and lists use these distances
    // so their content bounds agree with the snapped positions of children.

    /// The size of a root's margin box, which Taffy puts at the origin in place of the
    /// root itself.
    pub(crate) fn snapped_root_size(&self, id: LayoutId, scale_factor: f32) -> Size<Pixels> {
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let style = self.taffy.style(id.into()).expect(EXPECT_MESSAGE);
        let mut size = Size::from(layout.size);
        if style.display != taffy::Display::None {
            size = size + Size::from(layout.margin.sum_axes());
        }
        size.map(|length: f32| Pixels(round_edge(length.max(0.)) / scale_factor))
    }

    pub(crate) fn layout_bounds(&mut self, id: LayoutId, scale_factor: f32) -> Bounds<Pixels> {
        self.absolute_layout(id, scale_factor).bounds
    }

    pub(crate) fn content_layout(
        &mut self,
        id: LayoutId,
        scale_factor: f32,
    ) -> (Bounds<Pixels>, Edges<bool>) {
        let outer_origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        // Округляем края после применения обоих отступов, как для обычного дочернего элемента.
        let insets = layout.padding + layout.border;
        let origin = outer_origin
            + Point {
                x: insets.left,
                y: insets.top,
            };
        let size = Size::<f32>::from(layout.size - insets.sum_axes()).map(|length| length.max(0.));
        let padding = layout.padding;
        let negative_padding = Edges {
            top: padding.top < 0.,
            right: padding.right < 0.,
            bottom: padding.bottom < 0.,
            left: padding.left < 0.,
        };
        (
            Self::snap_absolute_bounds(origin, size, scale_factor),
            negative_padding,
        )
    }

    pub(crate) fn layout_is_hidden(&self, id: LayoutId) -> bool {
        self.taffy.style(id.into()).expect(EXPECT_MESSAGE).display == taffy::Display::None
    }

    pub(crate) fn snapped_padding(&mut self, id: LayoutId, scale_factor: f32) -> Edges<Pixels> {
        let origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let far = origin + Point::from(Size::from(layout.size));
        let padding = layout.padding;
        let span = |start, end| Pixels((round_edge(end) - round_edge(start)) / scale_factor);
        Edges {
            top: span(origin.y, origin.y + padding.top),
            right: span(far.x - padding.right, far.x),
            bottom: span(far.y - padding.bottom, far.y),
            left: span(origin.x, origin.x + padding.left),
        }
    }

    /// The distance from the snapped bottom right corner to that of the margin box.
    /// Negative margins don't shrink it, and an absolute element's margins don't count.
    pub(crate) fn snapped_end_margin(&mut self, id: LayoutId, scale_factor: f32) -> Size<Pixels> {
        let style = self.taffy.style(id.into()).expect(EXPECT_MESSAGE);
        if style.position == taffy::style::Position::Absolute {
            return Size::default();
        }
        let origin = self.absolute_layout(id, scale_factor).outer_origin;
        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let far = origin + Point::from(Size::from(layout.size));
        let span = |edge: f32, margin: f32| {
            let end = round_edge(edge + margin.max(0.));
            Pixels((end - round_edge(edge)) / scale_factor)
        };
        Size {
            width: span(far.x, layout.margin.right),
            height: span(far.y, layout.margin.bottom),
        }
    }

    /// Border widths are snapped to device pixels before layout, so they only need unscaling.
    pub(crate) fn snapped_border(&self, id: LayoutId, scale_factor: f32) -> Edges<Pixels> {
        let border = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE).border;
        Edges {
            top: Pixels(border.top / scale_factor),
            right: Pixels(border.right / scale_factor),
            bottom: Pixels(border.bottom / scale_factor),
            left: Pixels(border.left / scale_factor),
        }
    }

    /// The space reserved for scrollbars, which is also snapped to device pixels before layout.
    pub(crate) fn scrollbar_gutter(&self, id: LayoutId, scale_factor: f32) -> Size<Pixels> {
        let gutter = self
            .taffy
            .layout(id.into())
            .expect(EXPECT_MESSAGE)
            .scrollbar_size;
        Size {
            width: Pixels(gutter.width / scale_factor),
            height: Pixels(gutter.height / scale_factor),
        }
    }

    fn invalidate_absolute_layout(&mut self, id: LayoutId) {
        if !self.has_absolute_layouts {
            return;
        }
        let generation = self.absolute_layout_generation;
        // Computing absolute bounds caches every ancestor, so an uncached node
        // cannot have a cached descendant.
        let Some(entry) = self.absolute_layouts.get_mut(node_key(id.0)) else {
            return;
        };
        if entry.0 != generation {
            return;
        }
        entry.0 = 0;
        let stack = &mut self.layout_bounds_scratch_space;
        stack.push(id);
        self.frame_peak_scratch = self.frame_peak_scratch.max(stack.len());
        while let Some(parent) = stack.pop() {
            for child in self.taffy.child_ids(parent.0).map(LayoutId::from) {
                if let Some(child_entry) = self.absolute_layouts.get_mut(node_key(child.0))
                    && child_entry.0 == generation
                {
                    child_entry.0 = 0;
                    stack.push(child);
                }
            }
            self.frame_peak_scratch = self.frame_peak_scratch.max(stack.len());
        }
    }

    fn absolute_layout(&mut self, id: LayoutId, scale_factor: f32) -> AbsoluteLayout {
        let key = node_key(id.0);
        let generation = self.absolute_layout_generation;
        if let Some(&(entry_generation, layout)) = self.absolute_layouts.get(key)
            && entry_generation == generation
        {
            return layout;
        }

        let layout = self.taffy.layout(id.into()).expect(EXPECT_MESSAGE);
        let mut layout_location = Point::from(layout.location);
        let layout_size = Size::from(layout.size);
        let margin = layout.margin;
        if margin.left < 0. || margin.top < 0. {
            // Taffy gives `auto` margins the free space across a flex container even when it is
            // negative, which moves an item that doesn't fit out of reach. In CSS, such an item
            // starts at the edge: <https://github.com/DioxusLabs/taffy/pull/1467>
            let style = self.taffy.style(id.0).expect(EXPECT_MESSAGE);
            if style.position != taffy::style::Position::Absolute {
                if style.margin.left.is_auto() {
                    layout_location.x -= margin.left.min(0.);
                }
                if style.margin.top.is_auto() {
                    layout_location.y -= margin.top.min(0.);
                }
            }
        }
        let outer_origin = match self.taffy.parent(id.0) {
            Some(parent_id) => {
                let parent_origin = if let Some(&(entry_generation, parent_layout)) =
                    self.absolute_layouts.get(node_key(parent_id))
                    && entry_generation == generation
                {
                    parent_layout.outer_origin
                } else {
                    self.absolute_layout(parent_id.into(), scale_factor)
                        .outer_origin
                };
                parent_origin + layout_location
            }
            None => layout_location,
        };

        let layout = AbsoluteLayout {
            bounds: Self::snap_absolute_bounds(outer_origin, layout_size, scale_factor),
            outer_origin,
        };
        self.absolute_layouts.insert(key, (generation, layout));
        self.has_absolute_layouts = true;
        layout
    }

    fn snap_absolute_bounds(
        origin: Point<f32>,
        size: Size<f32>,
        scale_factor: f32,
    ) -> Bounds<Pixels> {
        let far = origin + Point::from(size);
        let bounds = Bounds::from_corners(origin.map(round_edge), far.map(round_edge));
        (bounds / scale_factor).map(Pixels)
    }
}

impl LayoutCache {
    fn wraps_fractions(&self, style: &Style, children: &[NodeId]) -> bool {
        let wraps = match style.flex_wrap {
            crate::FlexWrap::NoWrap => false,
            crate::FlexWrap::Wrap | crate::FlexWrap::WrapReverse => true,
        };
        let axis = main_axis(style.flex_direction);
        wraps
            && style.display == crate::Display::Flex
            && children.iter().any(|&child| {
                self.nodes
                    .get(node_key(child))
                    .is_some_and(|node| node.is_fractional_along(axis))
            })
    }

    fn compact_nodes(&mut self, target_nodes: usize) {
        self.nodes = SecondaryMap::with_capacity(target_nodes);
        self.scopes = FxHashMap::default();
        self.diverged_scopes = Vec::new();
        self.active_diverged_scopes = 0;
        self.free_nodes = Vec::new();
        self.scopes_retention.reset();
        self.diverged_scopes_retention.reset();
        self.free_nodes_retention.reset();
    }

    fn evict_unrequested(
        &mut self,
        taffy: &mut TaffyTree,
        contexts: &mut SecondaryMap<DefaultKey, NodeContext>,
        dropped: Option<&[PathHash]>,
    ) {
        let mut peak_free_nodes = self.free_nodes.len();
        for id in self.free_nodes.drain(..) {
            self.nodes.remove(node_key(id));
            taffy.remove(id).expect(EXPECT_MESSAGE);
        }

        let frame = self.frame;
        let free_nodes = &mut self.free_nodes;
        let nodes = &self.nodes;
        let diverged_scopes = &mut self.diverged_scopes;
        match dropped {
            Some(dropped) => {
                for scope_hash in self.requested_scopes.iter().chain(dropped) {
                    let Some(scope) = self.scopes.get_mut(scope_hash) else {
                        continue;
                    };
                    if scope.frame == frame && scope.diverged != NO_DIVERGED_SCOPE {
                        diverged_scopes[scope.diverged as usize].finish(nodes, frame, free_nodes);
                        scope.diverged = NO_DIVERGED_SCOPE;
                    }
                    let requested = if scope.frame == frame {
                        scope.requested as usize
                    } else {
                        0
                    };
                    free_nodes.extend(scope.nodes.drain(requested..));
                    if requested == 0 {
                        self.scopes.remove(scope_hash);
                    }
                }
                // Detach whole evicted subtrees before removing individual links to
                // retained parents, avoiding repeated searches through sibling lists.
                for &id in free_nodes.iter() {
                    if taffy.child_count(id) > 0 {
                        taffy.set_children(id, &[]).expect(EXPECT_MESSAGE);
                    }
                }
            }
            None => {
                self.scopes.retain(|_, scope| {
                    if scope.frame == frame && scope.diverged != NO_DIVERGED_SCOPE {
                        diverged_scopes[scope.diverged as usize].finish(nodes, frame, free_nodes);
                        scope.diverged = NO_DIVERGED_SCOPE;
                    }
                    let requested = if scope.frame == frame {
                        scope.requested as usize
                    } else {
                        0
                    };
                    free_nodes.extend(scope.nodes.drain(requested..));
                    requested > 0
                });
            }
        }
        let diverged_used = self.active_diverged_scopes;
        self.active_diverged_scopes = 0;
        for diverged in &mut self.diverged_scopes[diverged_used..] {
            diverged.shrink_idle();
        }
        if let Some(target) = self.diverged_scopes_retention.shrink_target(
            self.diverged_scopes.capacity(),
            diverged_used,
            0,
        ) {
            self.diverged_scopes.truncate(target);
            self.diverged_scopes.shrink_to(target);
        }

        let requested_scopes_used = self.requested_scopes.len();
        self.requested_scopes.clear();
        shrink_vec(
            &mut self.requested_scopes,
            &mut self.requested_scopes_retention,
            requested_scopes_used,
        );

        let scopes_used = self.scopes.len();
        shrink_map(&mut self.scopes, &mut self.scopes_retention, scopes_used);

        // Every node an element requested this frame had its children set to nodes also
        // requested this frame, so an unrequested node's parent is unrequested too (or it
        // has none). During partial eviction, however, an untouched scope can retain
        // a parent. Measure functions can hold on to anything, so they're
        // dropped now rather than when the node is reused or removed.
        for &id in &self.free_nodes {
            contexts.remove(node_key(id));
            if dropped.is_some() {
                if let Some(parent) = taffy.parent(id) {
                    taffy.remove_child(parent, id).expect(EXPECT_MESSAGE);
                }
            } else if taffy.child_count(id) > 0 {
                taffy.set_children(id, &[]).expect(EXPECT_MESSAGE);
            }
        }
        peak_free_nodes = peak_free_nodes.max(self.free_nodes.len());
        shrink_vec(
            &mut self.free_nodes,
            &mut self.free_nodes_retention,
            peak_free_nodes,
        );
        debug_assert!(self.free_nodes.iter().all(|&id| taffy.parent(id).is_none()));
        self.frame += 1;
    }
}

fn diverge_scope(
    scope: &mut LayoutScope,
    diverged_scopes: &mut Vec<DivergedScope>,
    active_diverged_scopes: &mut usize,
) -> usize {
    let idx = *active_diverged_scopes;
    *active_diverged_scopes += 1;
    if idx == diverged_scopes.len() {
        diverged_scopes.push(DivergedScope::default());
    }
    let diverged = &mut diverged_scopes[idx];
    let split = scope.requested as usize;
    diverged.prev.clear();
    diverged.prev.extend_from_slice(&scope.nodes[split..]);
    scope.nodes.truncate(split);
    diverged.prev_base = split;
    diverged.prev_cursor = 0;
    diverged.prev_tail = diverged.prev.len();
    diverged.measure_index.clear();
    diverged.measure_index_built = false;
    diverged.measure_scan_misses = 0;
    diverged.measure_index_misses = 0;
    diverged.plain_leaf_misses = 0;
    scope.diverged = idx as u32;
    idx
}

/// A unique identifier for a layout node, generated when requesting a layout from Taffy
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct LayoutId(NodeId);

impl LayoutId {
    fn to_taffy_slice(node_ids: &[Self]) -> &[taffy::NodeId] {
        // SAFETY: LayoutId is repr(transparent) to taffy::tree::NodeId.
        unsafe { std::mem::transmute::<&[LayoutId], &[taffy::NodeId]>(node_ids) }
    }
}

impl std::hash::Hash for LayoutId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        u64::from(self.0).hash(state);
    }
}

impl From<NodeId> for LayoutId {
    fn from(node_id: NodeId) -> Self {
        Self(node_id)
    }
}

impl From<LayoutId> for NodeId {
    fn from(layout_id: LayoutId) -> NodeId {
        layout_id.0
    }
}

fn replaced_element_space(
    input: &taffy::LayoutInput,
    style: &taffy::style::Style,
    available: TaffySize<TaffyAvailableSpace>,
    insets: TaffySize<f32>,
) -> TaffySize<TaffyAvailableSpace> {
    // Stretch может подставить размер предка даже в known_dimensions.
    // Без размера родителя процент не вычисляется.
    let mut resolved = input.parent_size.map(|parent| parent.is_some());
    if input.sizing_mode == taffy::SizingMode::ContentSize {
        // В этом режиме Taffy игнорирует стиль и передаёт размер после flex-shrink.
        resolved = resolved
            .zip_map(input.known_dimensions, |has_parent, size| {
                has_parent && size.is_some()
            })
            .zip_map(input.known_dimensions_are_definite, |used, definite| {
                used && definite
            });
    }

    let space = available
        .zip_map(insets, |space, inset| {
            space.map_definite_value(|d| d + inset)
        })
        .zip_map(resolved, |space, resolved| {
            if resolved {
                space
            } else {
                TaffyAvailableSpace::MaxContent
            }
        });

    // Until layout sets the length of an automatic side, only its maximum limits it.
    let limits = input
        .known_dimensions
        .or(style.max_size.maybe_resolve(input.parent_size, |_, _| 0.))
        .map(|limit| {
            limit.map_or(
                TaffyAvailableSpace::MaxContent,
                TaffyAvailableSpace::Definite,
            )
        });
    let automatic = style
        .size
        .map(|side| side == taffy::style::Dimension::max_content());
    TaffySize {
        width: if automatic.width {
            limits.width
        } else {
            space.width
        },
        height: if automatic.height {
            limits.height
        } else {
            space.height
        },
    }
}

// Процентные отступы по обеим осям вычисляются от ширины родителя.
// Возвращаем те же отступы, которые Taffy вычел перед измерением содержимого.
fn replaced_element_insets(
    style: &taffy::style::Style,
    parent_width: Option<f32>,
) -> TaffySize<f32> {
    let padding = style.padding.resolve_or_zero(parent_width, |_, _| 0.);
    let border = style.border.resolve_or_zero(parent_width, |_, _| 0.);
    let gutter = |overflow| {
        if overflow == taffy::style::Overflow::Scroll {
            style.scrollbar_width
        } else {
            0.
        }
    };
    (padding + border).sum_axes()
        + TaffySize {
            width: gutter(style.overflow.y),
            height: gutter(style.overflow.x),
        }
}

// A leaf given the device pixels it requested must still fit. Division can
// round down (36 / 1.2 = 29.999998), even though 30 * 1.2 rounds to 36.
fn logical_measurement_limit(device: f32, scale_factor: f32) -> Pixels {
    let logical = device / scale_factor;
    let next = logical.next_up();
    Pixels(if next * scale_factor == device {
        next
    } else {
        logical
    })
}

/// Rounds an edge of a box to a device pixel. The boxes that meet at an edge add it up from
/// different lengths, so a float error can put an edge at half a pixel past the tie for only one
/// of them.
fn round_edge(edge: f32) -> f32 {
    round_half_toward_zero((edge.abs() - DEVICE_PIXEL_TOLERANCE).copysign(edge))
}

fn snap_measured_size_to_device_pixels(size: Size<Pixels>, scale_factor: f32) -> Size<f32> {
    size.map(|d| {
        let logical = d.0.max(0.);
        let device = logical * scale_factor;
        // Conversely, returning the given limit must not request another
        // pixel when multiplication rounds up (27 / 1.2 * 1.2 = 27.000002).
        let floor = device.floor();
        if floor / scale_factor == logical {
            floor
        } else {
            device.ceil()
        }
    })
}

#[inline]
fn border_widths_to_taffy(
    widths: &Edges<AbsoluteLength>,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffyRect<taffy::style::LengthPercentage> {
    let snap = |w: &AbsoluteLength| {
        taffy::style::LengthPercentage::length(if w.is_zero() {
            0.0
        } else {
            round_stroke_to_device_pixel(w.to_pixels(rem_size).0, scale_factor)
        })
    };
    TaffyRect {
        top: snap(&widths.top),
        right: snap(&widths.right),
        bottom: snap(&widths.bottom),
        left: snap(&widths.left),
    }
}

trait ToTaffy<Output> {
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> Output;

    /// Converts the width or the height of a [`Size`].
    fn side_to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> Output {
        self.to_taffy(rem_size, scale_factor)
    }
}

#[derive(Clone, Copy)]
struct MeasureStyle<'a> {
    style: Option<LayoutRequest<'a>>,
    wraps_fractions: bool,
    rem_size: Pixels,
    scale_factor: f32,
}

#[derive(Clone, Copy)]
pub(crate) struct LayoutRequest<'a> {
    pub style: &'a Style,
    /// Измерять внешнюю рамку и брать размер автоматической стороны из содержимого.
    pub is_replaced: bool,
    /// Whether the caller computed the sides from the ratio, so that it still applies when
    /// layout changes one of them.
    pub sides_follow_ratio: bool,
}

impl<'a> From<&'a Style> for LayoutRequest<'a> {
    fn from(style: &'a Style) -> Self {
        Self {
            style,
            is_replaced: false,
            sides_follow_ratio: false,
        }
    }
}

fn to_grid_line(placement: &Range<crate::GridPlacement>) -> taffy::Line<taffy::GridPlacement> {
    taffy::Line {
        start: placement.start.into(),
        end: placement.end.into(),
    }
}

fn grid_template_track(min_size: crate::GridTemplateMinSize) -> taffy::TrackSizingFunction {
    use taffy::style_helpers::{fr, length, minmax};

    match min_size {
        // grid-template-*: repeat(<number>, minmax(0, 1fr));
        crate::GridTemplateMinSize::Zero => minmax(length(0.0_f32), fr(1.0_f32)),
        // grid-template-*: repeat(<number>, minmax(min-content, 1fr));
        crate::GridTemplateMinSize::MinContent => minmax(min_content(), fr(1.0_f32)),
        // grid-template-*: repeat(<number>, minmax(0, max-content))
        crate::GridTemplateMinSize::MaxContent => minmax(length(0.0_f32), max_content()),
    }
}

fn to_grid_repeat<T: taffy::style::CheapCloneStr>(
    unit: &Option<GridTemplate>,
) -> Vec<taffy::GridTemplateComponent<T>> {
    unit.map(|template| {
        vec![taffy::style_helpers::repeat(
            template.repeat,
            vec![grid_template_track(template.min_size)],
        )]
    })
    .unwrap_or_default()
}

#[inline(always)]
fn grid_repeat_matches<T: taffy::style::CheapCloneStr>(
    existing: &[taffy::GridTemplateComponent<T>],
    unit: &Option<GridTemplate>,
) -> bool {
    match unit {
        None => existing.is_empty(),
        Some(template) => matches!(
            existing,
            [taffy::GridTemplateComponent::Repeat(rep)]
                if rep.count == taffy::RepetitionCount::Count(template.repeat)
                    && rep.tracks.as_slice() == [grid_template_track(template.min_size)]
                    && rep.line_names.is_empty()
        ),
    }
}

#[inline(always)]
fn grid_line_matches(
    existing: &taffy::Line<taffy::GridPlacement>,
    placement: Option<&Range<crate::GridPlacement>>,
) -> bool {
    match placement {
        None => matches!(
            (&existing.start, &existing.end),
            (taffy::GridPlacement::Auto, taffy::GridPlacement::Auto)
        ),
        Some(placement) => *existing == to_grid_line(placement),
    }
}

#[inline(always)]
fn length_percentage_auto_matches(
    existing: taffy::style::LengthPercentageAuto,
    length: Length,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    match length {
        Length::Auto => existing.is_auto(),
        Length::Definite(DefiniteLength::Absolute(length)) => {
            existing
                == taffy::style::LengthPercentageAuto::length(
                    length.to_taffy(rem_size, scale_factor),
                )
        }
        Length::Definite(DefiniteLength::Fraction(fraction)) => {
            existing == taffy::style::LengthPercentageAuto::percent(fraction)
        }
    }
}

#[inline(always)]
fn definite_length_percentage_matches(
    existing: taffy::style::LengthPercentage,
    length: DefiniteLength,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    match length {
        DefiniteLength::Absolute(length) => {
            existing
                == taffy::style::LengthPercentage::length(length.to_taffy(rem_size, scale_factor))
        }
        DefiniteLength::Fraction(fraction) => {
            existing == taffy::style::LengthPercentage::percent(fraction)
        }
    }
}

#[inline(always)]
fn dimension_matches(
    existing: taffy::style::Dimension,
    length: Length,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    match length {
        Length::Auto => existing.is_auto(),
        Length::Definite(DefiniteLength::Absolute(length)) => {
            existing == taffy::style::Dimension::length(length.to_taffy(rem_size, scale_factor))
        }
        Length::Definite(DefiniteLength::Fraction(fraction)) => {
            existing == taffy::style::Dimension::percent(fraction)
        }
    }
}

#[inline(always)]
fn edges_length_auto_matches(
    existing: &TaffyRect<taffy::style::LengthPercentageAuto>,
    edges: &Edges<Length>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    length_percentage_auto_matches(existing.top, edges.top, rem_size, scale_factor)
        && length_percentage_auto_matches(existing.right, edges.right, rem_size, scale_factor)
        && length_percentage_auto_matches(existing.bottom, edges.bottom, rem_size, scale_factor)
        && length_percentage_auto_matches(existing.left, edges.left, rem_size, scale_factor)
}

#[inline(always)]
fn edges_definite_matches(
    existing: &TaffyRect<taffy::style::LengthPercentage>,
    edges: &Edges<DefiniteLength>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    definite_length_percentage_matches(existing.top, edges.top, rem_size, scale_factor)
        && definite_length_percentage_matches(existing.right, edges.right, rem_size, scale_factor)
        && definite_length_percentage_matches(existing.bottom, edges.bottom, rem_size, scale_factor)
        && definite_length_percentage_matches(existing.left, edges.left, rem_size, scale_factor)
}

#[inline(always)]
fn border_width_matches(
    existing: taffy::style::LengthPercentage,
    width: AbsoluteLength,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    let expected = taffy::style::LengthPercentage::length(if width.is_zero() {
        0.0
    } else {
        round_stroke_to_device_pixel(width.to_pixels(rem_size).0, scale_factor)
    });
    existing == expected
}

#[inline(always)]
fn border_widths_matches(
    existing: &TaffyRect<taffy::style::LengthPercentage>,
    widths: &Edges<AbsoluteLength>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    border_width_matches(existing.top, widths.top, rem_size, scale_factor)
        && border_width_matches(existing.right, widths.right, rem_size, scale_factor)
        && border_width_matches(existing.bottom, widths.bottom, rem_size, scale_factor)
        && border_width_matches(existing.left, widths.left, rem_size, scale_factor)
}

#[inline(always)]
fn size_length_auto_matches(
    existing: &TaffySize<taffy::style::LengthPercentageAuto>,
    size: &Size<Length>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    length_percentage_auto_matches(existing.width, size.width, rem_size, scale_factor)
        && length_percentage_auto_matches(existing.height, size.height, rem_size, scale_factor)
}

#[inline(always)]
fn size_dimension_matches(
    existing: &TaffySize<taffy::style::Dimension>,
    size: &Size<Length>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    dimension_matches(existing.width, size.width, rem_size, scale_factor)
        && dimension_matches(existing.height, size.height, rem_size, scale_factor)
}

#[inline(always)]
fn resolved_size_matches(
    existing: &TaffySize<taffy::style::Dimension>,
    request: LayoutRequest<'_>,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    if !request.is_replaced {
        return size_dimension_matches(existing, &request.style.size, rem_size, scale_factor);
    }
    let axis_matches = |existing: taffy::style::Dimension, length: Length| match length {
        Length::Auto => existing == taffy::style::Dimension::max_content(),
        Length::Definite(_) => dimension_matches(existing, length, rem_size, scale_factor),
    };
    axis_matches(existing.width, request.style.size.width)
        && axis_matches(existing.height, request.style.size.height)
}

#[inline(always)]
fn gap_side_matches(
    existing: taffy::style::LengthPercentage,
    length: DefiniteLength,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    const TOLERANCE: f32 = 2. * f32::EPSILON;
    match length {
        DefiniteLength::Absolute(length) => {
            existing
                == taffy::style::LengthPercentage::length(length.to_taffy(rem_size, scale_factor))
        }
        DefiniteLength::Fraction(gap) if gap > TOLERANCE => {
            existing == taffy::style::LengthPercentage::percent(gap - TOLERANCE)
        }
        DefiniteLength::Fraction(gap) => existing == taffy::style::LengthPercentage::percent(gap),
    }
}

#[inline(always)]
fn gap_matches(
    existing: &TaffySize<taffy::style::LengthPercentage>,
    style: &Style,
    wraps_fractions: bool,
    rem_size: Pixels,
    scale_factor: f32,
) -> bool {
    if !wraps_fractions {
        gap_side_matches(existing.width, style.gap.width, rem_size, scale_factor)
            && gap_side_matches(existing.height, style.gap.height, rem_size, scale_factor)
    } else {
        *existing == gap_to_taffy(style, true, rem_size, scale_factor)
    }
}

#[inline(always)]
fn aspect_ratio_matches(existing: &Option<f32>, request: LayoutRequest<'_>) -> bool {
    if request.style.aspect_ratio.is_none() {
        existing.is_none()
    } else {
        *existing == used_aspect_ratio(request)
    }
}

fn resolved_taffy_size(
    request: LayoutRequest<'_>,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffySize<taffy::style::Dimension> {
    let mut size: TaffySize<taffy::style::Dimension> =
        request.style.size.to_taffy(rem_size, scale_factor);
    if request.is_replaced {
        size = size.map(|axis| {
            if axis.is_auto() {
                taffy::style::Dimension::max_content()
            } else {
                axis
            }
        });
    }
    size
}

/// The gap between flex items. Fractional items that exactly fill a line of a wrapping
/// container, such as three thirds, can add up to slightly more than its size in `f32`,
/// and Taffy then moves the last one to another line. A slightly narrower gap absorbs that
/// error until Taffy does: <https://github.com/DioxusLabs/taffy/pull/1319>
fn gap_to_taffy(
    style: &Style,
    wraps_fractions: bool,
    rem_size: Pixels,
    scale_factor: f32,
) -> TaffySize<taffy::style::LengthPercentage> {
    // In device pixels. Sums of whole pixels and multiples of this power of two stay exact.
    const LINE_BREAK_TOLERANCE: f32 = 1. / 1024.;

    let mut gap = style.gap.to_taffy(rem_size, scale_factor);
    if !wraps_fractions {
        return gap;
    }
    let axis = main_axis(style.flex_direction);
    if let DefiniteLength::Absolute(length) = style.gap.along(axis) {
        let length: f32 = length.to_taffy(rem_size, scale_factor);
        let narrower = taffy::style::LengthPercentage::length(length - LINE_BREAK_TOLERANCE);
        match axis {
            Axis::Horizontal => gap.width = narrower,
            Axis::Vertical => gap.height = narrower,
        }
    }
    gap
}

/// Whether the size along `axis` is a fraction of the container. Absolute lengths and
/// measured content are whole device pixels, which add up exactly.
fn is_fractional_along(style: &Style, axis: Axis) -> bool {
    [
        style.size.along(axis),
        style.min_size.along(axis),
        style.max_size.along(axis),
        style.flex_basis,
    ]
    .into_iter()
    .any(|length| matches!(length, Length::Definite(DefiniteLength::Fraction(_))))
}

/// As in CSS, a ratio that isn't a positive number behaves as `auto`, and a ratio only
/// sizes an `auto` side. Taffy would still grow the height of a childless node to fit it
/// when both sides are set. Percentages keep it, since they can behave as `auto`.
fn used_aspect_ratio(request: LayoutRequest<'_>) -> Option<f32> {
    let style = request.style;
    let is_length = |side: Length| matches!(side, Length::Definite(DefiniteLength::Absolute(_)));
    if !request.sides_follow_ratio && is_length(style.size.width) && is_length(style.size.height) {
        return None;
    }
    style
        .aspect_ratio
        .filter(|ratio| ratio.is_finite() && *ratio > 0.0)
}

// Single source of truth for building and comparing `taffy::style::Style` so no
// field can affect layout without also being compared against the cached Taffy style.
macro_rules! taffy_style_fields {
    (
        ($request:ident, $style:ident, $wraps_fractions:ident, $rem_size:ident, $scale_factor:ident)
        direct {
            $($field:ident: $value:expr),* $(,)?
        }
        custom {
            $($cfield:ident: build = $build:expr, matches($existing:ident) = $matches:expr),* $(,)?
        }
    ) => {
        fn to_taffy_style(
            $request: LayoutRequest<'_>,
            $wraps_fractions: bool,
            $rem_size: Pixels,
            $scale_factor: f32,
        ) -> taffy::style::Style {
            let $style = $request.style;
            taffy::style::Style {
                $($field: $value,)*
                $($cfield: $build,)*
                ..Default::default()
            }
        }

        #[cfg(test)]
        const TAFFY_STYLE_FIELDS: &[(
            &str,
            fn(&taffy::style::Style, &taffy::style::Style) -> bool,
        )] = &[
            $((stringify!($field), |a, b| a.$field == b.$field),)*
            $((stringify!($cfield), |a, b| a.$cfield == b.$cfield),)*
        ];

        #[inline(never)]
        fn taffy_style_matches(
            existing: &taffy::style::Style,
            $request: LayoutRequest<'_>,
            $wraps_fractions: bool,
            $rem_size: Pixels,
            $scale_factor: f32,
        ) -> bool {
            let $style = $request.style;
            true
                $(&& existing.$field == $value)*
                $(&& {
                    let $existing = &existing.$cfield;
                    $matches
                })*
        }
    };
}

taffy_style_fields! {
    (request, style, wraps_fractions, rem_size, scale_factor)
    direct {
        display: style.display.into(),
        overflow: style.overflow.into(),
        scrollbar_width: <AbsoluteLength as ToTaffy<f32>>::to_taffy(
            &style.scrollbar_width,
            rem_size,
            scale_factor,
        ),
        position: style.position.into(),
        align_items: style.align_items.map(Into::into).unwrap_or_default(),
        align_self: style.align_self.map(|x| x.into()),
        align_content: style.align_content.map(Into::into).unwrap_or_default(),
        justify_content: style.justify_content.map(Into::into).unwrap_or_default(),
        flex_direction: style.flex_direction.into(),
        flex_wrap: style.flex_wrap.into(),
        flex_grow: style.flex_grow,
        flex_shrink: style.flex_shrink,
    }
    custom {
        inset:
            build = style.inset.to_taffy(rem_size, scale_factor),
            matches(existing) = edges_length_auto_matches(existing, &style.inset, rem_size, scale_factor),
        size:
            build = resolved_taffy_size(request, rem_size, scale_factor),
            matches(existing) = resolved_size_matches(existing, request, rem_size, scale_factor),
        min_size:
            build = style.min_size.to_taffy(rem_size, scale_factor),
            matches(existing) = size_length_auto_matches(existing, &style.min_size, rem_size, scale_factor),
        max_size:
            build = style.max_size.to_taffy(rem_size, scale_factor),
            matches(existing) = size_length_auto_matches(existing, &style.max_size, rem_size, scale_factor),
        aspect_ratio:
            build = used_aspect_ratio(request),
            matches(existing) = aspect_ratio_matches(existing, request),
        margin:
            build = style.margin.to_taffy(rem_size, scale_factor),
            matches(existing) = edges_length_auto_matches(existing, &style.margin, rem_size, scale_factor),
        padding:
            build = style.padding.to_taffy(rem_size, scale_factor),
            matches(existing) = edges_definite_matches(existing, &style.padding, rem_size, scale_factor),
        border:
            build = border_widths_to_taffy(&style.border_widths, rem_size, scale_factor),
            matches(existing) = border_widths_matches(existing, &style.border_widths, rem_size, scale_factor),
        gap:
            build = gap_to_taffy(style, wraps_fractions, rem_size, scale_factor),
            matches(existing) = gap_matches(existing, style, wraps_fractions, rem_size, scale_factor),
        flex_basis:
            build = style.flex_basis.to_taffy(rem_size, scale_factor),
            matches(existing) = dimension_matches(*existing, style.flex_basis, rem_size, scale_factor),
        grid_row:
            build = style
                .grid_location
                .as_ref()
                .map(|location| to_grid_line(&location.row))
                .unwrap_or_default(),
            matches(existing) = grid_line_matches(
                existing,
                style.grid_location.as_ref().map(|location| &location.row),
            ),
        grid_column:
            build = style
                .grid_location
                .as_ref()
                .map(|location| to_grid_line(&location.column))
                .unwrap_or_default(),
            matches(existing) = grid_line_matches(
                existing,
                style.grid_location.as_ref().map(|location| &location.column),
            ),
        grid_template_rows:
            build = to_grid_repeat(&style.grid_rows),
            matches(existing) = grid_repeat_matches(existing, &style.grid_rows),
        grid_template_columns:
            build = to_grid_repeat(&style.grid_cols),
            matches(existing) = grid_repeat_matches(existing, &style.grid_cols),
    }
}

fn default_taffy_style() -> taffy::style::Style {
    taffy::style::Style {
        display: taffy::style::Display::Block,
        position: taffy::style::Position::Relative,
        ..Default::default()
    }
}

fn main_axis(direction: crate::FlexDirection) -> Axis {
    match direction {
        crate::FlexDirection::Row | crate::FlexDirection::RowReverse => Axis::Horizontal,
        crate::FlexDirection::Column | crate::FlexDirection::ColumnReverse => Axis::Vertical,
    }
}

impl ToTaffy<f32> for AbsoluteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> f32 {
        // Every field of every style gets here, and most lengths are zero.
        if self.is_zero() {
            return 0.0;
        }
        snapped_length(*self, rem_size, scale_factor)
    }
}

#[inline(never)]
fn snapped_length(length: AbsoluteLength, rem_size: Pixels, scale_factor: f32) -> f32 {
    round_to_device_pixel(length.to_pixels(rem_size).0, scale_factor)
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for Length {
    #[inline]
    fn to_taffy(
        &self,
        rem_size: Pixels,
        scale_factor: f32,
    ) -> taffy::prelude::LengthPercentageAuto {
        match self {
            Length::Definite(length) => length.to_taffy(rem_size, scale_factor),
            Length::Auto => taffy::prelude::LengthPercentageAuto::auto(),
        }
    }
}

impl ToTaffy<taffy::style::Dimension> for Length {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::prelude::Dimension {
        match self {
            Length::Definite(length) => length.to_taffy(rem_size, scale_factor),
            Length::Auto => taffy::prelude::Dimension::auto(),
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentage> for DefiniteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentage {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => {
                taffy::style::LengthPercentage::percent(*fraction)
            }
        }
    }

    /// The only size of this type is the gap. Items and gaps that exactly fill a line of a
    /// wrapping container can add up to slightly more than its size in `f32`, and Taffy then
    /// moves the last item to another line. A slightly narrower gap absorbs that error.
    fn side_to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentage {
        const TOLERANCE: f32 = 2. * f32::EPSILON;
        match self {
            DefiniteLength::Fraction(gap) if *gap > TOLERANCE => {
                taffy::style::LengthPercentage::percent(gap - TOLERANCE)
            }
            _ => self.to_taffy(rem_size, scale_factor),
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for DefiniteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentageAuto {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => {
                taffy::style::LengthPercentageAuto::percent(*fraction)
            }
        }
    }
}

impl ToTaffy<taffy::style::Dimension> for DefiniteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::Dimension {
        match self {
            DefiniteLength::Absolute(length) => length.to_taffy(rem_size, scale_factor),
            DefiniteLength::Fraction(fraction) => taffy::style::Dimension::percent(*fraction),
        }
    }
}

impl ToTaffy<taffy::style::LengthPercentage> for AbsoluteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentage {
        taffy::style::LengthPercentage::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl ToTaffy<taffy::style::LengthPercentageAuto> for AbsoluteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::LengthPercentageAuto {
        taffy::style::LengthPercentageAuto::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl ToTaffy<taffy::style::Dimension> for AbsoluteLength {
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> taffy::style::Dimension {
        taffy::style::Dimension::length(self.to_taffy(rem_size, scale_factor))
    }
}

impl<T, T2> From<TaffyPoint<T>> for Point<T2>
where
    T: Into<T2>,
    T2: Clone + Debug + Default + PartialEq,
{
    fn from(point: TaffyPoint<T>) -> Point<T2> {
        Point {
            x: point.x.into(),
            y: point.y.into(),
        }
    }
}

impl<T, T2> From<Point<T>> for TaffyPoint<T2>
where
    T: Into<T2> + Clone + Debug + Default + PartialEq,
{
    fn from(val: Point<T>) -> Self {
        TaffyPoint {
            x: val.x.into(),
            y: val.y.into(),
        }
    }
}

impl<T, U> ToTaffy<TaffySize<U>> for Size<T>
where
    T: ToTaffy<U> + Clone + Debug + Default + PartialEq,
{
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> TaffySize<U> {
        TaffySize {
            width: self.width.side_to_taffy(rem_size, scale_factor),
            height: self.height.side_to_taffy(rem_size, scale_factor),
        }
    }
}

impl<T, U> ToTaffy<TaffyRect<U>> for Edges<T>
where
    T: ToTaffy<U> + Clone + Debug + Default + PartialEq,
{
    #[inline]
    fn to_taffy(&self, rem_size: Pixels, scale_factor: f32) -> TaffyRect<U> {
        TaffyRect {
            top: self.top.to_taffy(rem_size, scale_factor),
            right: self.right.to_taffy(rem_size, scale_factor),
            bottom: self.bottom.to_taffy(rem_size, scale_factor),
            left: self.left.to_taffy(rem_size, scale_factor),
        }
    }
}

impl<T, U> From<TaffySize<T>> for Size<U>
where
    T: Into<U>,
    U: Clone + Debug + Default + PartialEq,
{
    fn from(taffy_size: TaffySize<T>) -> Self {
        Size {
            width: taffy_size.width.into(),
            height: taffy_size.height.into(),
        }
    }
}

impl<T, U> From<Size<T>> for TaffySize<U>
where
    T: Into<U> + Clone + Debug + Default + PartialEq,
{
    fn from(size: Size<T>) -> Self {
        TaffySize {
            width: size.width.into(),
            height: size.height.into(),
        }
    }
}

/// The space available for an element to be laid out in
#[derive(Copy, Clone, Default, Debug, Eq, PartialEq)]
pub enum AvailableSpace {
    /// The amount of space available is the specified number of pixels
    Definite(Pixels),
    /// The amount of space available is indefinite and the node should be laid out under a min-content constraint
    #[default]
    MinContent,
    /// The amount of space available is indefinite and the node should be laid out under a max-content constraint
    MaxContent,
}

impl AvailableSpace {
    /// Returns a `Size` with both width and height set to `AvailableSpace::MinContent`.
    ///
    /// This function is useful when you want to create a `Size` with the minimum content constraints
    /// for both dimensions.
    ///
    /// # Examples
    ///
    /// ```
    /// use gpui::AvailableSpace;
    /// let min_content_size = AvailableSpace::min_size();
    /// assert_eq!(min_content_size.width, AvailableSpace::MinContent);
    /// assert_eq!(min_content_size.height, AvailableSpace::MinContent);
    /// ```
    pub const fn min_size() -> Size<Self> {
        Size {
            width: Self::MinContent,
            height: Self::MinContent,
        }
    }
}

impl From<AvailableSpace> for TaffyAvailableSpace {
    fn from(space: AvailableSpace) -> TaffyAvailableSpace {
        match space {
            AvailableSpace::Definite(Pixels(value)) => TaffyAvailableSpace::Definite(value),
            AvailableSpace::MinContent => TaffyAvailableSpace::MinContent,
            AvailableSpace::MaxContent => TaffyAvailableSpace::MaxContent,
        }
    }
}

impl From<TaffyAvailableSpace> for AvailableSpace {
    fn from(space: TaffyAvailableSpace) -> AvailableSpace {
        match space {
            TaffyAvailableSpace::Definite(value) => AvailableSpace::Definite(Pixels(value)),
            TaffyAvailableSpace::MinContent => AvailableSpace::MinContent,
            TaffyAvailableSpace::MaxContent => AvailableSpace::MaxContent,
        }
    }
}

impl From<Pixels> for AvailableSpace {
    fn from(pixels: Pixels) -> Self {
        AvailableSpace::Definite(pixels)
    }
}

impl From<Size<Pixels>> for Size<AvailableSpace> {
    fn from(size: Size<Pixels>) -> Self {
        Size {
            width: AvailableSpace::Definite(size.width),
            height: AvailableSpace::Definite(size.height),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnyElement, AnyWindowHandle, AppContext as _, Context, Element, ElementId, GlobalElementId,
        InspectorElementId, InteractiveElement as _, IntoElement, ParentElement as _, Render,
        Styled as _, StyledText, TestAppContext, TextAlign, TextLayout, container_query, div,
        point, px,
        randomized_element_tree::{RandomizedElementTree, RandomizedElementTreeConfig},
        relative, rems,
    };
    use proptest::prelude::*;
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    type Frame = Box<dyn Fn(&mut Window) -> AnyElement>;

    struct FrameView {
        frame: Rc<Cell<usize>>,
        frames: Rc<Vec<Frame>>,
    }

    impl Render for FrameView {
        fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            (self.frames[self.frame.get()])(window)
        }
    }

    #[test]
    fn clear_dropping_detaches_evicted_child_from_retained_parent() {
        let mut engine = TaffyLayoutEngine::new();
        let leaf = engine.taffy.new_leaf(Default::default()).unwrap();
        let child = engine
            .taffy
            .new_with_children(Default::default(), &[leaf])
            .unwrap();
        let parent = engine
            .taffy
            .new_with_children(Default::default(), &[child])
            .unwrap();
        let key = PathHash::EMPTY.mix_depth(1);
        let scopes = &mut engine.cache.scopes;
        scopes.entry(key).or_default().nodes.extend([leaf, child]);
        scopes
            .entry(PathHash::EMPTY)
            .or_default()
            .nodes
            .push(parent);

        engine.clear_dropping(&[key]);
        assert_eq!(engine.taffy.child_count(parent), 0);
        assert_eq!(engine.taffy.child_count(child), 0);
        assert_eq!(engine.taffy.parent(child), None);
        assert_eq!(engine.taffy.parent(leaf), None);
        assert_eq!(engine.cache.free_nodes, [leaf, child]);
    }

    /// Draws each frame in a window that keeps its layout nodes and in one that rebuilds
    /// them, checking that every element with a debug selector has the same bounds in
    /// both.
    fn assert_frames_match_uncached(cx: &mut TestAppContext, frames: Vec<Frame>) {
        assert_frames_match_uncached_with(cx, frames, |_| {}, |_| ());
    }

    /// Observes each frame after drawing it with retained and rebuilt layout nodes.
    fn assert_frames_match_uncached_with<T>(
        cx: &mut TestAppContext,
        frames: Vec<Frame>,
        mut before_cached: impl FnMut(&Window),
        mut after_draw: impl FnMut(&Window) -> T,
    ) -> Vec<[T; 2]> {
        let frames = Rc::new(frames);
        let frame = Rc::new(Cell::new(0));
        let windows = [false, true].map(|rebuild| {
            let frames = frames.clone();
            let frame = frame.clone();
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame,
                frames,
            });
            (AnyWindowHandle::from(window), rebuild)
        });
        let mut observations = Vec::new();
        for index in 0..frames.len() {
            frame.set(index);
            let [cached, uncached] = windows.map(|(window, rebuild)| {
                cx.update_window(window, |_, window, cx| {
                    if rebuild {
                        window.clear_layout_cache();
                    } else {
                        before_cached(window);
                    }
                    window.refresh();
                    window.draw(cx).clear(cx);
                    let observation = after_draw(window);
                    let mut bounds = window
                        .rendered_frame
                        .debug_bounds
                        .iter()
                        .map(|(selector, bounds)| (selector.clone(), *bounds))
                        .collect::<Vec<_>>();
                    bounds.sort_by(|a, b| a.0.cmp(&b.0));
                    (bounds, observation)
                })
                .expect("window should remain open")
            });
            assert!(
                !uncached.0.is_empty(),
                "frame {index} has no debug selectors"
            );
            assert_eq!(cached.0, uncached.0, "frame {index}");
            observations.push([cached.1, uncached.1]);
        }
        observations
    }

    fn frame(render: impl Fn(&mut Window) -> AnyElement + 'static) -> Frame {
        Box::new(render)
    }

    /// A leaf whose size comes from its measure function, which captures it and is keyed
    /// by it.
    struct MeasuredLeaf {
        size: Size<Pixels>,
        measurements: Option<Rc<Cell<usize>>>,
    }

    impl MeasuredLeaf {
        fn new(size: Size<Pixels>) -> Self {
            Self {
                size,
                measurements: None,
            }
        }

        fn with_counter(size: Size<Pixels>, measurements: Rc<Cell<usize>>) -> Self {
            Self {
                size,
                measurements: Some(measurements),
            }
        }
    }

    impl Element for MeasuredLeaf {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            window: &mut Window,
            _: &mut App,
        ) -> (LayoutId, ()) {
            let measured = self.size;
            let measurements = self.measurements.clone();
            let layout_id = window.request_keyed_measured_layout(
                Style::default(),
                measured,
                move |_, _, _, _| {
                    if let Some(measurements) = &measurements {
                        measurements.set(measurements.get() + 1);
                    }
                    measured
                },
            );
            (layout_id, ())
        }

        fn prepaint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }

        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }
    }

    #[crate::test]
    fn stretched_root_style_is_restored_when_its_node_is_reused(cx: &mut TestAppContext) {
        // Elements without IDs are matched by request order, and children request first,
        // so the second frame's child reuses the first frame's root node.
        assert_frames_match_uncached(
            cx,
            vec![
                frame(|_| div().debug_selector(|| "root".into()).into_any_element()),
                frame(|_| {
                    div()
                        .size(px(100.))
                        .child(div().debug_selector(|| "child".into()))
                        .into_any_element()
                }),
            ],
        );
    }

    #[crate::test]
    fn stretched_root_leaves_room_for_its_margin(cx: &mut TestAppContext) {
        let root = frame(|_| {
            div()
                .mt(px(10.))
                .mr(px(20.))
                .mb(px(30.))
                .ml(relative(0.05))
                .debug_selector(|| "root".into())
                .into_any_element()
        });
        assert_frames_match_uncached_with(
            cx,
            vec![root],
            |_| {},
            |window| {
                let bounds = window.rendered_frame.debug_bounds["root"];
                assert_eq!(bounds.origin, point(px(40.), px(10.)));
                assert_eq!(bounds.size, size(px(740.), px(560.)));
            },
        );
    }

    #[crate::test]
    fn root_with_one_explicit_dimension_keeps_its_aspect_ratio(cx: &mut TestAppContext) {
        let root_size = |cx: &mut TestAppContext, root: fn() -> crate::Div| {
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame: Rc::default(),
                frames: Rc::new(vec![frame(move |_| {
                    root().debug_selector(|| "root".into()).into_any_element()
                })]),
            });
            window
                .update(cx, |_, window, _| {
                    window.rendered_frame.debug_bounds["root"].size
                })
                .unwrap()
        };

        assert_eq!(
            root_size(cx, || div().w_full().aspect_ratio(4.)),
            size(px(800.), px(200.))
        );
        assert_eq!(
            root_size(cx, || div().flex().h(px(100.)).aspect_square()),
            size(px(100.), px(100.))
        );
    }

    #[crate::test]
    fn root_is_detached_from_a_parent_no_longer_requested(cx: &mut TestAppContext) {
        // The second frame's root reuses the first frame's innermost node, whose parent
        // sat inside padding.
        assert_frames_match_uncached(
            cx,
            vec![
                frame(|_| {
                    div()
                        .p(px(10.))
                        .child(
                            div()
                                .p(px(7.))
                                .child(div().size(px(5.)).debug_selector(|| "leaf".into())),
                        )
                        .into_any_element()
                }),
                frame(|_| {
                    div()
                        .size(px(50.))
                        .debug_selector(|| "root".into())
                        .into_any_element()
                }),
            ],
        );
    }

    #[crate::test]
    fn parent_layout_updates_bounds_of_a_separately_measured_subtree(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let viewport = size(px(200.), px(200.));
        cx.draw(point(px(0.), px(0.)), viewport, |window, cx| {
            for (attach_first, has_auto_margin) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let mut style = Style::default();
                style.size.width = relative(1.).into();
                style.size.height = px(20.).into();
                if has_auto_margin {
                    style.margin.left = Length::Auto;
                }
                let leaf = window.request_layout(style.clone(), [], cx);
                let subtree = window.request_layout(style, [leaf], cx);
                let attach = |window: &mut Window, cx: &mut App| {
                    let mut parent = Style::default();
                    parent.size.width = px(120.).into();
                    parent.padding = Edges::all(px(10.).into());
                    window.request_layout(parent, [subtree], cx)
                };
                let parent = attach_first.then(|| attach(window, cx));
                window.compute_layout(subtree, viewport.into(), cx);
                assert_eq!(window.layout_bounds(leaf).size.width, px(200.));

                let parent = parent.unwrap_or_else(|| attach(window, cx));
                window.compute_layout(parent, viewport.into(), cx);
                assert_eq!(
                    window.layout_bounds(leaf),
                    Bounds::new(point(px(10.), px(10.)), size(px(100.), px(20.))),
                    "attach_first = {attach_first}, has_auto_margin = {has_auto_margin}"
                );
            }
            div()
        });
    }

    #[crate::test]
    fn hidden_element_is_laid_out_again_when_shown(cx: &mut TestAppContext) {
        let with_child_shown = |shown: bool| {
            frame(move |_| {
                let mut child = div().size(px(20.)).debug_selector(|| "child".into());
                if !shown {
                    child.style().display = Some(crate::Display::None);
                }
                div()
                    .flex()
                    .child(div().debug_selector(|| "wrapper".into()).child(child))
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![
                with_child_shown(false),
                with_child_shown(false),
                with_child_shown(true),
                with_child_shown(false),
                with_child_shown(true),
            ],
        );
    }

    #[crate::test]
    fn stretched_absolute_root_leaves_room_for_its_insets(cx: &mut TestAppContext) {
        fn inset_root() -> crate::Div {
            div()
                .top(px(40.))
                .right(px(10.))
                .bottom(crate::relative(0.05))
                .left(crate::relative(0.05))
        }

        let root_bounds = |cx: &mut TestAppContext, root: fn() -> crate::Div| {
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame: Rc::default(),
                frames: Rc::new(vec![frame(move |_| {
                    root().debug_selector(|| "root".into()).into_any_element()
                })]),
            });
            window
                .update(
                    cx,
                    |_, window, _| window.rendered_frame.debug_bounds["root"],
                )
                .unwrap()
        };

        assert_eq!(
            root_bounds(cx, || inset_root().absolute()),
            Bounds::new(crate::point(px(40.), px(40.)), size(px(750.), px(530.)))
        );
        // Insets move a relative element without changing its size.
        assert_eq!(
            root_bounds(cx, || inset_root().relative()),
            Bounds::new(crate::point(px(40.), px(40.)), size(px(800.), px(600.)))
        );
    }

    #[crate::test]
    fn root_size_includes_margins(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.draw(Point::default(), size(px(100.), px(100.)), |_, _| {
            crate::canvas(
                |_, window, cx| {
                    let root = || div().size(px(20.));
                    for (root, width, height) in [
                        (root(), 20., 20.),
                        (root().mt(px(3.)).ml(px(4.)), 24., 23.),
                        (root().mb(px(3.)).mr(px(4.)), 24., 23.),
                        (root().mt(px(-5.)), 20., 15.),
                        (root().mb(px(-30.)), 20., 0.),
                        (root().m(px(3.)).hidden(), 0., 0.),
                    ] {
                        let measured = root.into_any_element().layout_as_root(
                            AvailableSpace::min_size(),
                            window,
                            cx,
                        );
                        assert_eq!(measured, size(px(width), px(height)));
                    }
                },
                |_, _, _, _| {},
            )
        });
    }

    #[crate::test]
    fn lists_make_room_for_the_margins_of_their_rows(cx: &mut TestAppContext) {
        let row = || div().mt(px(8.)).mb(px(4.)).h(px(20.));
        let state = crate::ListState::new(3, crate::ListAlignment::Top, px(0.)).measure_all();
        let handle = crate::UniformListScrollHandle::new();
        cx.open_window(size(px(400.), px(50.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame({
                let (state, handle) = (state.clone(), handle.clone());
                move |_| {
                    let list = crate::list(state.clone(), move |_, _, _| row().into_any());
                    let uniform = crate::uniform_list("rows", 3, move |range, _, _| {
                        range.map(|_| row()).collect()
                    });
                    div()
                        .size_full()
                        .flex()
                        .child(list.size_full())
                        .child(uniform.track_scroll(&handle).size_full())
                        .into_any()
                }
            })]),
        });
        assert_eq!(state.max_offset_for_scrollbar().y, px(46.));
        assert_eq!(handle.0.borrow().base_handle.max_offset().y, px(46.));
    }

    #[crate::test]
    fn measured_leaf_is_measured_again_only_when_its_key_changes(cx: &mut TestAppContext) {
        let counter = Rc::new(Cell::new(0));
        let measured = |width: f32, height: f32| {
            let counter = counter.clone();
            frame(move |_| {
                div()
                    .flex()
                    .child(div().debug_selector(|| "wrapper".into()).child(
                        MeasuredLeaf::with_counter(size(px(width), px(height)), counter.clone()),
                    ))
                    .into_any_element()
            })
        };
        let measurements = assert_frames_match_uncached_with(
            cx,
            vec![
                measured(10., 10.),
                measured(10., 10.),
                measured(30., 20.),
                measured(30., 20.),
                measured(5., 40.),
            ],
            |_| counter.set(0),
            |_| counter.get(),
        );
        // Opening the window draws the first frame, so drawing it again measures nothing.
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured,
            [false, false, true, false, true],
            "measurements per frame: {measurements:?}"
        );
    }

    #[crate::test]
    fn known_width_of_a_measured_leaf_excludes_its_padding(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.draw(
            point(px(0.), px(0.)),
            size(px(200.), px(200.)),
            |window, cx| {
                let mut style = Style::default();
                style.padding = Edges::all(px(10.).into());
                // Like wrapped text, the content is taller when it is narrower.
                let leaf = window.request_measured_layout(style, |known, available, _, _| {
                    let width = known.width.unwrap_or(match available.width {
                        AvailableSpace::Definite(width) => width,
                        AvailableSpace::MinContent | AvailableSpace::MaxContent => px(400.),
                    });
                    size(width, px(800. / width.0))
                });
                let mut style = Style::default();
                style.display = crate::Display::Flex;
                style.flex_direction = crate::FlexDirection::Column;
                style.size.width = px(100.).into();
                let column = window.request_layout(style, [leaf], cx);
                window.compute_layout(column, AvailableSpace::min_size(), cx);

                assert_eq!(window.layout_bounds(leaf).size, size(px(100.), px(30.)));
                div()
            },
        );
    }

    #[crate::test]
    fn rem_size_changes_resolve_lengths_again(cx: &mut TestAppContext) {
        let with_rem_size = |rem_size: f32| {
            frame(move |window| {
                window.set_rem_size(px(rem_size));
                div()
                    .flex()
                    .child(
                        div()
                            .w(rems(2.5))
                            .h(rems(1.25))
                            .debug_selector(|| "sized".into()),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![with_rem_size(16.), with_rem_size(13.), with_rem_size(13.)],
        );
    }

    #[crate::test]
    fn degenerate_aspect_ratio_behaves_as_auto(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        // What `width / height` yields when either or both of them are still zero, and a negative.
        let following_sibling_tops = [0., f32::INFINITY, f32::NAN, -1.].map(|ratio| {
            cx.draw(
                Default::default(),
                crate::size(px(100.), px(100.)),
                |_, _| {
                    div()
                        .w(px(100.))
                        .child(div().aspect_ratio(ratio).child(div().h(px(20.))))
                        .child(div().h(px(10.)).debug_selector(|| "below".into()))
                },
            );
            cx.debug_bounds("below").map(|bounds| bounds.origin.y)
        });
        assert_eq!(following_sibling_tops, [Some(px(20.)); 4]);
    }

    #[crate::test]
    fn aspect_ratio_yields_to_two_set_lengths(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        cx.draw(
            Default::default(),
            crate::size(px(400.), px(400.)),
            |_, _| {
                div().child(
                    div()
                        .w(px(200.))
                        .h(px(50.))
                        .aspect_square()
                        .debug_selector(|| "leaf".into()),
                )
            },
        );
        assert_eq!(
            cx.debug_bounds("leaf").map(|bounds| bounds.size),
            Some(crate::size(px(200.), px(50.)))
        );
    }

    #[crate::test]
    fn element_ids_reused_by_different_elements(cx: &mut TestAppContext) {
        // One ID names a measured leaf, then nothing, then a container whose children
        // have no IDs, then a measured leaf again.
        let leaf = || {
            frame(|_| {
                div()
                    .flex()
                    .child(
                        div()
                            .id("reused")
                            .debug_selector(|| "reused".into())
                            .child(MeasuredLeaf::new(size(px(12.), px(9.)))),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(
            cx,
            vec![
                leaf(),
                frame(|_| {
                    div()
                        .flex()
                        .child(div().size(px(3.)).debug_selector(|| "other".into()))
                        .into_any_element()
                }),
                frame(|_| {
                    div()
                        .flex()
                        .child(
                            div()
                                .id("reused")
                                .flex_col()
                                .p(px(4.))
                                .debug_selector(|| "reused".into())
                                .child(div().size(px(20.)))
                                .child(div().size(px(8.)).debug_selector(|| "inner".into())),
                        )
                        .into_any_element()
                }),
                leaf(),
            ],
        );
    }

    #[crate::test]
    fn items_and_gaps_in_percent_that_fill_a_line_stay_on_it(cx: &mut TestAppContext) {
        const GAPS: [f32; 5] = [0.01, 0.02, 0.03, 0.04, 0.05];
        const WIDTHS: [f32; 5] = [100., 200., 333., 500., 757.];

        let line = |vertical: bool, length: f32, count: usize, gap: f32, extra: f32| {
            let item = (1. - gap * (count - 1) as f32) / count as f32 + extra;
            let (item, gap) = (crate::relative(item), crate::relative(gap));
            let items = (0..count).map(move |_| {
                let item_box = div().flex_none();
                if vertical {
                    item_box.w(px(1.)).h(item)
                } else {
                    item_box.w(item).h(px(1.))
                }
            });
            let container = div().absolute().flex().flex_wrap().children(items);
            if vertical {
                container.flex_col().h(px(length)).gap_y(gap)
            } else {
                container.w(px(length)).gap_x(gap)
            }
        };
        let lines = |window: &Window, name: &str| {
            let size = window.rendered_frame.debug_bounds[name].size;
            size.width.min(size.height).0
        };

        let observed = assert_frames_match_uncached_with(
            cx,
            vec![frame(move |_| {
                let mut container = div().size_full();
                for vertical in [false, true] {
                    for count in 2..=12 {
                        for gap in GAPS {
                            for length in WIDTHS {
                                container = container.child(
                                    line(vertical, length, count, gap, 0.).debug_selector(
                                        move || format!("{count} {gap} {length} {vertical}"),
                                    ),
                                );
                            }
                        }
                    }
                }
                // Many gaps must not hide an item that is one pixel too long.
                container
                    .child(
                        line(false, 757., 256, 0.001, 1. / (757. * 256.))
                            .debug_selector(|| "too long".into()),
                    )
                    .into_any_element()
            })],
            |_| {},
            move |window| {
                let mut broken = Vec::new();
                for vertical in [false, true] {
                    for count in 2..=12 {
                        for gap in GAPS {
                            for length in WIDTHS {
                                let name = format!("{count} {gap} {length} {vertical}");
                                if lines(window, &name) != 1. {
                                    broken.push(name);
                                }
                            }
                        }
                    }
                }
                (broken, lines(window, "too long"))
            },
        );
        for (broken, too_long) in observed.into_iter().flatten() {
            assert!(broken.is_empty(), "wrapped: {broken:?}");
            assert_eq!(too_long, 2.);
        }
    }

    #[crate::test]
    fn text_is_measured_again_only_when_it_changes(cx: &mut TestAppContext) {
        let text = |width: f32, text: &'static str, font_size: f32| {
            frame(move |_| {
                div()
                    .flex()
                    .child(
                        div()
                            .w(px(width))
                            .text_size(px(font_size))
                            .debug_selector(|| "wrapper".into())
                            .child(text),
                    )
                    .child(div().size(px(10.)).debug_selector(|| "sibling".into()))
                    .into_any_element()
            })
        };
        let short = "Some text";
        let same_length = "Same text";
        let long = "Some longer text that wraps in narrow parents";
        // Opening the window draws the first frame, so drawing it again measures nothing.
        let frames = [
            (text(200., short, 14.), false),
            (text(200., short, 14.), false),
            (text(200., same_length, 14.), true),
            (text(200., long, 14.), true),
            (text(200., long, 14.), false),
            (text(60., long, 14.), true),
            (text(60., long, 18.), true),
            (text(60., long, 18.), false),
            (text(200., long, 14.), true),
        ];
        let expected = frames
            .iter()
            .map(|(_, measured)| *measured)
            .collect::<Vec<_>>();
        let measurements = assert_frames_match_uncached_with(
            cx,
            frames.into_iter().map(|(frame, _)| frame).collect(),
            |_| {},
            |window| window.text_system().last_frame_wrapped_line_count(),
        );
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured, expected,
            "text measurements per frame: {measurements:?}"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum TextChange {
        Repeat,
        Move,
        Resize,
        Replace,
        ResizeFont,
        LineHeight,
        Align,
        Clamp,
        Ellipsis,
        Scale,
        Reset,
    }

    #[gpui::property_test]
    fn retained_text_matches_rebuilt_frames(
        cx: &mut TestAppContext,
        hold_layouts: bool,
        #[strategy = prop::collection::vec(prop::sample::select(vec![
            TextChange::Repeat, TextChange::Move, TextChange::Resize, TextChange::Replace,
            TextChange::ResizeFont, TextChange::LineHeight, TextChange::Align,
            TextChange::Clamp, TextChange::Ellipsis, TextChange::Scale, TextChange::Reset,
        ]), 3..8)]
        changes: Vec<TextChange>,
    ) {
        #[derive(Default, Clone, Copy)]
        struct Inputs {
            moved: bool,
            narrow: bool,
            replaced: bool,
            large: bool,
            tall: bool,
            align: TextAlign,
            clamp: bool,
            ellipsis: bool,
            scaled: bool,
        }

        let current = Rc::new(Cell::new(None));
        let mut inputs = Inputs::default();
        let mut frames = Vec::new();
        for change in std::iter::once(TextChange::Repeat).chain(changes) {
            match change {
                TextChange::Repeat => {}
                TextChange::Move => inputs.moved ^= true,
                TextChange::Resize => inputs.narrow ^= true,
                TextChange::Replace => inputs.replaced ^= true,
                TextChange::ResizeFont => inputs.large ^= true,
                TextChange::LineHeight => inputs.tall ^= true,
                TextChange::Align => {
                    inputs.align = match inputs.align {
                        TextAlign::Left => TextAlign::Center,
                        TextAlign::Center => TextAlign::Right,
                        TextAlign::Right => TextAlign::Left,
                    }
                }
                TextChange::Clamp => inputs.clamp ^= true,
                TextChange::Ellipsis => inputs.ellipsis ^= true,
                TextChange::Scale => inputs.scaled ^= true,
                TextChange::Reset => inputs = Inputs::default(),
            }
            let current = current.clone();
            frames.push(frame(move |window| {
                window.set_scale_factor(if inputs.scaled { 1.25 } else { 1. });
                let text = StyledText::new(if inputs.replaced {
                    "🙂 alpha beta\nnext"
                } else {
                    "abcd alpha beta\nnext"
                });
                current.set(Some(text.layout().clone()));
                let mut wrapper = div()
                    .debug_selector(|| "text".into())
                    .w(px(if inputs.narrow { 52. } else { 155. }))
                    .text_size(px(if inputs.large { 20. } else { 14. }))
                    .line_height(px(if inputs.tall { 28. } else { 19. }))
                    .text_align(inputs.align);
                if inputs.clamp {
                    wrapper = wrapper.line_clamp(2);
                }
                if inputs.ellipsis {
                    wrapper = wrapper.text_ellipsis();
                }
                div()
                    .p(px(if inputs.moved { 17. } else { 0. }))
                    .child(wrapper.child(text))
                    .into_any_element()
            }));
        }
        let snapshot = |layout: &TextLayout| {
            let text = layout.text();
            let positions = text
                .char_indices()
                .map(|(i, _)| i)
                .chain([text.len()])
                .map(|index| {
                    let position = layout.position_for_index(index).unwrap();
                    (position, layout.index_for_position(position))
                })
                .collect::<Vec<_>>();
            (
                text,
                layout.wrapped_text(),
                layout.bounds(),
                layout.line_height(),
                positions,
            )
        };
        let observations = assert_frames_match_uncached_with(
            cx,
            frames,
            |_| {},
            |_| {
                let layout = current.take().unwrap();
                (snapshot(&layout), hold_layouts.then_some(layout))
            },
        );
        for (ix, [(cached, retained), (rebuilt, _)]) in observations.into_iter().enumerate() {
            assert_eq!(cached, rebuilt, "frame {ix}");
            if let Some(retained) = retained {
                assert_eq!(snapshot(&retained), cached, "retained frame {ix}");
            }
        }
    }

    #[crate::test]
    fn automatic_margins_keep_the_start_of_a_large_item_in_view(cx: &mut TestAppContext) {
        use crate::StatefulInteractiveElement as _;

        let empty = &mut cx.add_empty_window();
        let cases: [(fn(crate::Div) -> crate::Div, f32, f32); 9] = [
            (|item| item.m_auto(), 0., 0.),
            (|item| item.mt_auto().ml_auto(), 0., 0.),
            (|item| item.m(px(10.)).mt_auto().ml_auto(), 0., 0.),
            (|item| item.m_auto().top(px(5.)).left(px(3.)), 3., 5.),
            // An axis with free space keeps its share of it.
            (|item| item.m_auto().w(px(50.)), 25., 0.),
            (|item| item.m_auto().h(px(50.)), 0., 25.),
            (|item| item.m_auto().size(px(50.)), 25., 25.),
            (|item| item.m(px(-10.)), -10., -10.),
            // CSS centers absolute elements even if they don't fit in height.
            (|item| item.m_auto().absolute().inset_0(), 0., -50.),
        ];
        for (index, (style, x, y)) in cases.into_iter().enumerate() {
            for container in [
                div().flex(),
                div().flex().flex_col(),
                div().flex().flex_wrap(),
            ] {
                empty.draw(Point::default(), size(px(300.), px(300.)), |_, _| {
                    let item = div().flex_none().size(px(200.));
                    container
                        .size(px(100.))
                        .child(style(item).debug_selector(|| "item".into()))
                });
                assert_eq!(
                    empty.debug_bounds("item").unwrap().origin,
                    crate::point(px(x), px(y)),
                    "case {index}"
                );
            }
        }

        // Without automatic margins, CSS centers items that don't fit.
        empty.draw(Point::default(), size(px(300.), px(300.)), |_, _| {
            let item = div().flex_none().size(px(200.));
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(100.))
                .child(item.debug_selector(|| "item".into()))
        });
        assert_eq!(
            empty.debug_bounds("item").unwrap().origin,
            crate::point(px(-50.), px(-50.))
        );

        let handle = crate::ScrollHandle::new();
        cx.open_window(size(px(300.), px(300.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame({
                let handle = handle.clone();
                move |_| {
                    div()
                        .id("container")
                        .flex()
                        .size(px(100.))
                        .overflow_scroll()
                        .track_scroll(&handle)
                        .child(div().flex_none().size(px(200.)).m_auto())
                        .into_any_element()
                }
            })]),
        });
        assert_eq!(handle.max_offset(), crate::point(px(100.), px(100.)));
    }

    #[crate::test]
    fn text_fits_its_measured_width_at_fractional_scale(cx: &mut TestAppContext) {
        // The test font advances each digit by 0.6 em. At 1.2x the two
        // digits need exactly 36 and 27 device pixels, respectively.
        for (font_size, device_width) in [(25., 36.), (18.75, 27.)] {
            let label = frame(move |window| {
                window.set_scale_factor(1.2);
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .debug_selector(|| "label".into())
                            .text_size(px(font_size))
                            .line_height(px(40.))
                            .child("15"),
                    )
                    .into_any_element()
            });
            assert_frames_match_uncached_with(
                cx,
                vec![label],
                |_| {},
                |window| {
                    let bounds = window.rendered_frame.debug_bounds["label"];
                    assert_eq!(bounds.size, size(px(device_width / 1.2), px(40.)));
                },
            );
        }
    }

    #[crate::test]
    fn items_that_fill_a_container_query_do_not_wrap(cx: &mut TestAppContext) {
        const SCALE: f32 = 1.75;
        // 62. / SCALE * SCALE is slightly less than 62.
        let items = frame(|window| {
            window.set_scale_factor(SCALE);
            let item = || div().w(px(31. / SCALE)).h(px(4.));
            div()
                .child(
                    container_query(move |_, _, _| {
                        div()
                            .flex()
                            .flex_wrap()
                            .child(item())
                            .child(item().debug_selector(|| "second".into()))
                    })
                    .w(px(62. / SCALE))
                    .h(px(40.)),
                )
                .into_any_element()
        });
        assert_frames_match_uncached_with(
            cx,
            vec![items],
            |_| {},
            |window| {
                let bounds = window.rendered_frame.debug_bounds["second"];
                assert_eq!(bounds.origin, point(px(31. / SCALE), px(0.)));
            },
        );
    }

    #[crate::test]
    fn fractions_that_fill_a_wrapping_container_stay_on_one_line(cx: &mut TestAppContext) {
        const LENGTHS: Range<u16> = 20..400;
        const COUNTS: [usize; 2] = [3, 6];

        let window = cx.open_window(size(px(800.), px(600.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame(|_| {
                let containers = LENGTHS.flat_map(|length| {
                    COUNTS.into_iter().flat_map(move |count| {
                        let fraction = relative(1. / count as f32);
                        let items = |name: &'static str| {
                            (0..count).map(move |index| {
                                div().size(px(10.)).debug_selector(move || {
                                    format!("{name}-{length}-{count}-{index}")
                                })
                            })
                        };
                        [
                            div()
                                .flex()
                                .flex_wrap()
                                .w(px(length.into()))
                                .children(items("row").map(|item| item.w(fraction))),
                            div()
                                .flex()
                                .flex_col()
                                .flex_wrap()
                                .h(px(length.into()))
                                .children(items("column").map(|item| item.h(fraction))),
                        ]
                    })
                });
                div().children(containers).into_any_element()
            })]),
        });

        for scale_factor in [1., 1.25, 1.5, 2.] {
            cx.platform()
                .expect_window(window.into())
                .simulate_scale_factor_change(scale_factor);
            cx.run_until_parked();
            let bounds = window
                .update(cx, |_, window, _| {
                    window.rendered_frame.debug_bounds.clone()
                })
                .unwrap();
            for length in LENGTHS {
                for count in COUNTS {
                    let origin = |name, index: usize| {
                        bounds[format!("{name}-{length}-{count}-{index}").as_str()].origin
                    };
                    assert_eq!(
                        (origin("row", 0).y, origin("column", 0).x),
                        (origin("row", count - 1).y, origin("column", count - 1).x),
                        "{count} items in {length}px at {scale_factor}"
                    );
                }
            }
        }
    }

    #[test]
    fn measurement_limit_is_the_largest_size_that_fits() {
        for scale in [1., 1.2, 1.25, 1.3, 1.5, 1.75, 2.] {
            for device in 1..=4096 {
                let device = device as f32;
                let limit = logical_measurement_limit(device, scale);
                let measured = size(limit, px(limit.0.next_up()));
                let snapped = snap_measured_size_to_device_pixels(measured, scale);
                assert_eq!(snapped.width, device, "scale {scale}");
                assert_eq!(snapped.height, device + 1., "scale {scale}");
            }
        }
    }

    #[test]
    fn float_errors_do_not_move_an_edge_past_the_tie() {
        for (tie, pixel) in [(1.5_f32, 1.), (1000.5, 1000.)] {
            assert_eq!(round_edge(tie.next_up()), pixel);
            assert_eq!(round_edge(-tie.next_up()), -pixel);
        }
        assert_eq!(round_edge(1.51), 2.);
        assert_eq!(round_edge(-1.51), -2.);
        assert_eq!(round_edge(0.).to_bits(), 0_f32.to_bits());
    }

    #[crate::test]
    fn boxes_that_meet_at_an_edge_snap_it_to_the_same_pixel(cx: &mut TestAppContext) {
        const WIDTHS: Range<u16> = 150..350;

        // Each pair of rows shares the edge in the middle.
        let window = cx.open_window(size(px(800.), px(600.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame(|_| {
                let row = |width: u16, count: usize| {
                    let columns = (0..count).map(move |index| {
                        div()
                            .flex_1()
                            .debug_selector(move || format!("{width}-{count}-{index}"))
                    });
                    div().flex().w(px(width.into())).children(columns)
                };
                div()
                    .pl(px(29.))
                    .children(WIDTHS.flat_map(|width| [row(width, 2), row(width, 6)]))
                    .into_any_element()
            })]),
        });

        for scale_factor in [1., 1.25, 1.5] {
            crate::VisualTestContext::from_window(window.into(), cx)
                .simulate_scale_factor_change(scale_factor);
            cx.run_until_parked_with_frame();
            let bounds = window
                .update(cx, |_, window, _| {
                    window.rendered_frame.debug_bounds.clone()
                })
                .unwrap();
            for width in WIDTHS {
                let edges = |(count, index): (usize, usize)| {
                    let bounds = bounds[format!("{width}-{count}-{index}").as_str()];
                    [bounds.left(), bounds.right()].map(|edge| (edge.0 * scale_factor).round())
                };
                let neighbors = (1..6)
                    .map(|index| [(6, index - 1), (6, index)])
                    .chain([[(2, 0), (6, 3)], [(6, 2), (2, 1)]]);
                for [left, right] in neighbors {
                    assert_eq!(
                        edges(left)[1],
                        edges(right)[0],
                        "{left:?} and {right:?} in {width}px at {scale_factor}"
                    );
                }
            }
        }
    }

    #[crate::test]
    fn measured_leaf_updates_when_scale_factor_changes(cx: &mut TestAppContext) {
        let at_scale = |scale_factor: f32| {
            frame(move |window| {
                window.set_scale_factor(scale_factor);
                div()
                    .flex()
                    .child(
                        div()
                            .debug_selector(|| "wrapper".into())
                            .child(MeasuredLeaf::new(size(px(100.), px(40.)))),
                    )
                    .into_any_element()
            })
        };
        assert_frames_match_uncached(cx, vec![at_scale(1.0), at_scale(2.0), at_scale(1.0)]);
    }

    #[crate::test]
    fn text_is_measured_again_when_fonts_are_added(cx: &mut TestAppContext) {
        let with_text = || {
            frame(|_| {
                div()
                    .flex()
                    .child(
                        div()
                            .w(px(200.))
                            .debug_selector(|| "wrapper".into())
                            .child("Some text"),
                    )
                    .into_any_element()
            })
        };
        let mut frame_index = 0;
        let measurements = assert_frames_match_uncached_with(
            cx,
            vec![with_text(), with_text(), with_text()],
            |window| {
                if frame_index == 1 {
                    window
                        .text_system()
                        .add_fonts(Vec::new())
                        .expect("noop text system accepts empty font list");
                }
                frame_index += 1;
            },
            |window| window.text_system().last_frame_wrapped_line_count(),
        );
        let measured = measurements
            .iter()
            .map(|[count, _]| *count > 0)
            .collect::<Vec<_>>();
        assert_eq!(
            measured,
            [false, true, false],
            "text measurements per frame: {measurements:?}"
        );
    }

    #[crate::test]
    fn evicted_nodes_do_not_accumulate_when_ids_change_every_frame(cx: &mut TestAppContext) {
        let window = cx.open_window(size(px(800.), px(600.)), |_, cx| {
            RandomizedElementTree::new_with_config(RandomizedElementTreeConfig::new(3, 64), cx)
        });
        let root = window.root(cx).expect("window should have a root");
        let mut node_counts = Vec::new();
        for _ in 0..20 {
            root.update(cx, |tree, cx| tree.churn_element_ids(cx));
            cx.run_frame();
            let node_count = cx
                .update_window(window.into(), |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.layout_node_count()
                })
                .expect("window should remain open");
            node_counts.push(node_count);
        }
        // Each frame's evicted nodes are kept for the next frame to reuse, and every node
        // a frame doesn't reuse is removed, so the tree stays the size of one frame.
        assert!(
            node_counts.windows(2).all(|pair| pair[0] == pair[1]),
            "{node_counts:?}"
        );
    }

    #[crate::test]
    fn automatic_margins_place_a_root_like_a_child(cx: &mut TestAppContext) {
        let cx = &mut cx.add_empty_window();
        let cases: [(fn(crate::Div) -> crate::Div, f32); 7] = [
            (|root| root.mx_auto(), 100.),
            (|root| root.ml_auto(), 200.),
            (|root| root.mr_auto(), 0.),
            (|root| root.ml_auto().mr(px(20.)), 180.),
            (|root| root.mx_auto().left(px(5.)), 105.),
            (|root| root.mx_auto().min_w(px(400.)), 0.),
            (|root| root.mx_auto().absolute().inset_0(), 100.),
        ];
        for (index, (style, left)) in cases.into_iter().enumerate() {
            for is_root in [false, true] {
                cx.draw(Point::default(), size(px(300.), px(100.)), |_, _| {
                    let element = style(div().w_full().max_w(px(100.)).h(px(10.)))
                        .debug_selector(|| "element".into());
                    if is_root {
                        element
                    } else {
                        div().size_full().child(element)
                    }
                });
                assert_eq!(
                    cx.debug_bounds("element").unwrap().origin,
                    crate::point(px(left), px(0.)),
                    "case {index}, root: {is_root}"
                );
            }
        }
    }

    #[crate::test]
    fn automatic_margins_center_list_rows(cx: &mut TestAppContext) {
        let state = crate::ListState::new(1, crate::ListAlignment::Top, px(0.));
        let window = cx.open_window(size(px(300.), px(100.)), move |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame(move |_| {
                let row = |name: &'static str| {
                    div()
                        .w(px(100.))
                        .h(px(10.))
                        .mx_auto()
                        .debug_selector(move || name.into())
                };
                let list = crate::list(state.clone(), move |_, _, _| row("list").into_any());
                let uniform = crate::uniform_list("rows", 1, move |_, _, _| vec![row("uniform")]);
                div()
                    .size_full()
                    .child(list.h(px(50.)))
                    .child(uniform.h(px(50.)))
                    .into_any()
            })]),
        });
        let mut cx = crate::VisualTestContext::from_window(window.into(), cx);
        for (name, top) in [("list", 0.), ("uniform", 50.)] {
            assert_eq!(
                cx.debug_bounds(name).unwrap().origin,
                crate::point(px(100.), px(top)),
                "{name}"
            );
        }
    }

    #[crate::test]
    fn list_rows_are_as_high_as_their_content(cx: &mut TestAppContext) {
        fn clipped_cells() -> crate::Div {
            let cell = || div().overflow_hidden().child(div().h(px(20.)));
            div().grid().grid_cols(2).child(cell()).child(cell())
        }
        fn wrapping_column() -> crate::Div {
            let item = || div().h(px(10.));
            div()
                .flex()
                .flex_col()
                .flex_wrap()
                .child(item())
                .child(item())
        }
        for row in [clipped_cells, wrapping_column] {
            let state = crate::ListState::new(2, crate::ListAlignment::Top, px(0.));
            let window = cx.open_window(size(px(100.), px(200.)), move |_, _| FrameView {
                frame: Rc::default(),
                frames: Rc::new(vec![frame(move |_| {
                    let list = crate::list(state.clone(), move |ix, _, _| {
                        row()
                            .debug_selector(move || format!("list-{ix}"))
                            .into_any()
                    });
                    let uniform = crate::uniform_list("uniform", 2, move |range, _, _| {
                        range
                            .map(|ix| row().debug_selector(move || format!("uniform-{ix}")))
                            .collect()
                    });
                    div()
                        .size_full()
                        .child(list.h(px(100.)))
                        .child(uniform.h(px(100.)))
                        .into_any()
                })]),
            });
            let mut cx = crate::VisualTestContext::from_window(window.into(), cx);
            for (second_row, top) in [("list-1", 20.), ("uniform-1", 120.)] {
                let bounds = cx.debug_bounds(second_row).unwrap();
                assert_eq!(
                    (bounds.top(), bounds.size.height),
                    (px(top), px(20.)),
                    "{second_row}"
                );
            }
        }
    }

    #[crate::test]
    fn flex_container_fits_the_maximum_size_of_a_list(cx: &mut TestAppContext) {
        use crate::{ListSizingBehavior, UniformList, uniform_list};

        fn limited_list() -> UniformList {
            uniform_list("rows", 50, |range, _, _| {
                range
                    .map(|_| div().w(px(40.)).h(px(10.)))
                    .collect::<Vec<_>>()
            })
            .with_sizing_behavior(ListSizingBehavior::Infer)
            .max_w(px(30.))
            .max_h(px(100.))
        }

        fn popovers(parent: &'static str) -> [crate::Div; 2] {
            [("row", div().flex()), ("column", div().flex().flex_col())].map(|(name, popover)| {
                popover
                    .debug_selector(move || format!("{name} in {parent}"))
                    .child(div().size(px(20.)))
                    .child(limited_list())
            })
        }

        let window = cx.open_window(size(px(800.), px(600.)), |_, _| FrameView {
            frame: Rc::default(),
            frames: Rc::new(vec![frame(|_| {
                let parent = || div().size(px(300.)).flex().items_start();
                let minimum = |name: &'static str| {
                    limited_list()
                        .min_h(px(120.))
                        .debug_selector(move || name.into())
                };
                div()
                    .child(parent().children(popovers("row")))
                    .child(parent().flex_col().children(popovers("column")))
                    .child(parent().child(minimum("minimum in flex")))
                    .child(div().child(minimum("minimum in block")))
                    .into_any_element()
            })]),
        });
        window
            .update(cx, |_, window, _| {
                let bounds = &window.rendered_frame.debug_bounds;
                for parent in ["row", "column"] {
                    assert_eq!(
                        bounds[format!("row in {parent}").as_str()].size,
                        size(px(50.), px(100.))
                    );
                    assert_eq!(
                        bounds[format!("column in {parent}").as_str()].size,
                        size(px(30.), px(120.))
                    );
                }
                // A minimum wins over a smaller maximum.
                for name in ["minimum in flex", "minimum in block"] {
                    assert_eq!(bounds[name].size, size(px(30.), px(120.)));
                }
            })
            .unwrap();
    }

    #[crate::test]
    fn baseline_aligned_items_align_the_first_line_of_their_text(cx: &mut TestAppContext) {
        struct Item {
            font_size: f32,
            line_height: f32,
            padding_top: f32,
        }
        let items = Rc::new([
            Item {
                font_size: 10.,
                line_height: 10.,
                padding_top: 0.,
            },
            Item {
                font_size: 32.,
                line_height: 32.,
                padding_top: 0.,
            },
            Item {
                font_size: 16.,
                line_height: 24.,
                padding_top: 7.,
            },
        ]);
        let selector = |index: usize| format!("item-{index}");
        let row = {
            let items = items.clone();
            frame(move |_| {
                div()
                    .flex()
                    .items_baseline()
                    .children(items.iter().enumerate().map(|(index, item)| {
                        let Item {
                            font_size,
                            line_height,
                            padding_top,
                        } = *item;
                        div()
                            .pt(px(padding_top))
                            .text_size(px(font_size))
                            .line_height(px(line_height))
                            .debug_selector(|| selector(index))
                            .child("Baseline")
                    }))
                    .into_any_element()
            })
        };
        let baselines = assert_frames_match_uncached_with(
            cx,
            vec![row],
            |_| {},
            |window| {
                let font_id = window
                    .text_system()
                    .resolve_font(&window.text_style().font());
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        let Item {
                            font_size,
                            line_height,
                            padding_top,
                        } = *item;
                        let bounds = window.rendered_frame.debug_bounds[&selector(index)];
                        let offset = window.text_system().baseline_offset(
                            font_id,
                            px(font_size),
                            px(line_height),
                        );
                        bounds.top() + px(padding_top) + offset
                    })
                    .collect::<Vec<_>>()
            },
        );
        // Each item's baseline is snapped to a device pixel, so painted baselines may
        // differ by less than one.
        for baselines in &baselines[0] {
            for baseline in baselines {
                assert!(
                    (*baseline - baselines[0]).abs() < px(1.),
                    "baselines: {baselines:?}"
                );
            }
        }
    }

    #[test]
    fn zero_lengths_convert_like_all_others() {
        use taffy::style::LengthPercentage;

        let lengths: [AbsoluteLength; 7] = [
            px(0.).into(),
            px(-0.).into(),
            rems(0.).into(),
            px(0.2).into(),
            px(-1.7).into(),
            px(3.).into(),
            rems(1.1).into(),
        ];
        for length in lengths {
            for scale_factor in [1., 1.5, 2.] {
                let pixels = length.to_pixels(px(16.)).0;
                let converted: f32 = length.to_taffy(px(16.), scale_factor);
                assert_eq!(converted, round_to_device_pixel(pixels, scale_factor));
                let border = border_widths_to_taffy(&Edges::all(length), px(16.), scale_factor);
                let expected = round_stroke_to_device_pixel(pixels, scale_factor);
                assert_eq!(border.top, LengthPercentage::length(expected), "{length:?}");
            }
        }
    }

    #[test]
    fn border_widths_to_taffy_use_stroke_snapping() {
        let border_widths = Edges {
            top: Pixels(0.0).into(),
            right: Pixels(0.4).into(),
            bottom: Pixels(0.5).into(),
            left: Pixels(1.6).into(),
        };
        let taffy_border = border_widths_to_taffy(&border_widths, Pixels(16.0), 1.0);

        assert_eq!(
            taffy_border.top,
            taffy::style::LengthPercentage::length(0.0)
        );
        assert_eq!(
            taffy_border.right,
            taffy::style::LengthPercentage::length(1.0)
        );
        assert_eq!(
            taffy_border.bottom,
            taffy::style::LengthPercentage::length(1.0)
        );
        assert_eq!(
            taffy_border.left,
            taffy::style::LengthPercentage::length(2.0)
        );
    }

    #[crate::test]
    fn taffy_layout_engine_shrinks_after_sustained_low_usage(cx: &mut TestAppContext) {
        let count = Rc::new(Cell::new(2_000usize));
        let count_for_view = count.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct DynamicList(Rc<Cell<usize>>);
            impl Render for DynamicList {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let count = self.0.get();
                    div()
                        .flex()
                        .flex_col()
                        .children((0..count).map(|index| {
                            div()
                                .id(index)
                                .w(px(10.5))
                                .h(px(4.0))
                                .debug_selector(move || format!("item-{index}"))
                        }))
                        .child(MeasuredLeaf::new(size(px(20.), px(10.))))
                }
            }
            DynamicList(count_for_view)
        });
        let draw_and_stats = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                let first_bounds = window.rendered_frame.debug_bounds.get("item-0").copied();
                (
                    window.layout_node_count(),
                    window.layout_node_capacity(),
                    window.layout_aux_allocated_bytes(),
                    first_bounds,
                )
            })
            .expect("window should remain open")
        };

        // Spike frame grows both Taffy node storage and auxiliary maps/vecs.
        let (spike_nodes, peak_node_capacity, peak_aux_bytes, _) = draw_and_stats(cx);
        assert!(spike_nodes >= 2_000);
        assert!(peak_node_capacity >= 2_000);
        assert!(peak_aux_bytes > MAX_IDLE_LAYOUT_BUFFER_BYTES * 4);

        // Drop to 4 items. First frame moves removed nodes to free_nodes; second frame
        // removes them from Taffy (frame 1 of low usage).
        count.set(4);
        let (_, _, _, expected_first_bounds) = draw_and_stats(cx);
        assert!(expected_first_bounds.is_some());
        for _ in 0..30 {
            draw_and_stats(cx);
        }
        let (_, mid_capacity, _, _) = draw_and_stats(cx);
        assert_eq!(mid_capacity, peak_node_capacity);

        // A recovery frame above peak_node_capacity / 4 resets the low-usage streak.
        count.set(peak_node_capacity / 2);
        draw_and_stats(cx);
        let (_, after_recovery_capacity, _, _) = draw_and_stats(cx);
        assert_eq!(after_recovery_capacity, peak_node_capacity);

        // Drop back to 4 items: 1 frame to queue free_nodes, then SHRINK_FRAMES - 1
        // low-usage frames must keep capacity intact.
        count.set(4);
        draw_and_stats(cx);
        for _ in 0..(LAYOUT_BUFFER_SHRINK_FRAMES - 1) {
            draw_and_stats(cx);
        }
        let (_, before_shrink_capacity, _, _) = {
            cx.update_window(window.into(), |_, window, _| {
                (
                    window.layout_node_count(),
                    window.layout_node_capacity(),
                    window.layout_aux_allocated_bytes(),
                    (),
                )
            })
            .expect("window should remain open")
        };
        assert_eq!(before_shrink_capacity, peak_node_capacity);

        // One more low-usage frame crosses the threshold and compacts node storage
        // and auxiliary buffers.
        let (_, shrunk_capacity, shrunk_aux_bytes, _) = draw_and_stats(cx);
        assert!(
            shrunk_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected node capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {shrunk_capacity}"
        );
        assert!(
            shrunk_aux_bytes < peak_aux_bytes / 4,
            "expected aux bytes < {}, got {shrunk_aux_bytes}",
            peak_aux_bytes / 4
        );

        // Subsequent frames preserve exact pixel-snapped layout bounds.
        let (post_nodes, post_capacity, _, post_first_bounds) = draw_and_stats(cx);
        assert!(post_nodes > 0 && post_nodes < 20);
        assert!(post_capacity <= MIN_TAFFY_NODE_CAPACITY);
        assert_eq!(post_first_bounds, expected_first_bounds);
    }

    #[crate::test]
    fn taffy_compaction_preserves_cached_views_and_clear_layout_cache_releases_capacity(
        cx: &mut TestAppContext,
    ) {
        let show_heavy = Rc::new(Cell::new(true));
        let tick = Rc::new(Cell::new(0usize));
        let panel_renders = Rc::new(Cell::new(0usize));
        let panel_handle = Rc::new(std::cell::RefCell::new(None));

        struct CachedPanel(Rc<Cell<usize>>);
        impl Render for CachedPanel {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                self.0.set(self.0.get() + 1);
                div()
                    .flex()
                    .w(px(120.))
                    .h(px(40.))
                    .debug_selector(|| "cached-panel".to_string())
                    .children((0..6).map(|i| div().id(i).size(px(10.))))
            }
        }

        struct RootView {
            show_heavy: Rc<Cell<bool>>,
            tick: Rc<Cell<usize>>,
            panel: crate::Entity<CachedPanel>,
        }
        impl Render for RootView {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let mut root = div()
                    .size_full()
                    .bg(if self.tick.get().is_multiple_of(2) {
                        crate::white()
                    } else {
                        crate::black()
                    })
                    .child(
                        self.panel
                            .clone()
                            .cached(crate::StyleRefinement::default().size(px(120.))),
                    );
                if self.show_heavy.get() {
                    root = root.children((0..1_500).map(|i| div().id(i + 100).size(px(5.))));
                }
                root
            }
        }

        let show_heavy_view = show_heavy.clone();
        let tick_view = tick.clone();
        let panel_renders_view = panel_renders.clone();
        let panel_handle_view = panel_handle.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, cx| {
            let panel = cx.new(|_| CachedPanel(panel_renders_view));
            *panel_handle_view.borrow_mut() = Some(panel.clone());
            RootView {
                show_heavy: show_heavy_view,
                tick: tick_view,
                panel,
            }
        });
        let root = window.root(cx).expect("window should have a root");
        let panel = panel_handle.borrow().clone().unwrap();

        cx.run_until_parked();
        let (peak_capacity, expected_panel_bounds) = cx
            .update_window(window.into(), |_, window, _| {
                (
                    window.layout_node_capacity(),
                    window.rendered_frame.debug_bounds["cached-panel"],
                )
            })
            .expect("window should remain open");
        assert!(peak_capacity >= 1_500);
        assert_eq!(panel_renders.get(), 1);

        // Hide the heavy subtree and advance frames using cached-view replay
        // (`clear_dropping`) without dirtying `panel`.
        show_heavy.set(false);
        for next in 1..=(LAYOUT_BUFFER_SHRINK_FRAMES as usize + 3) {
            tick.set(next);
            root.update(cx, |_, cx| cx.notify());
            cx.run_until_parked_with_frame();
        }
        assert_eq!(panel_renders.get(), 1);
        let shrunk_capacity = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            shrunk_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected compacted capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {shrunk_capacity}"
        );

        // Dirtying the cached view after compaction rebuilds its layout cleanly.
        panel.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        assert_eq!(panel_renders.get(), 2);
        let panel_bounds_after = cx
            .update_window(window.into(), |_, window, _| {
                window.rendered_frame.debug_bounds["cached-panel"]
            })
            .expect("window should remain open");
        assert_eq!(panel_bounds_after, expected_panel_bounds);

        // Explicit `clear_layout_cache()` releases capacity immediately too.
        show_heavy.set(true);
        tick.set(tick.get() + 1);
        root.update(cx, |_, cx| cx.notify());
        cx.run_until_parked_with_frame();
        cx.update_window(window.into(), |_, window, _| {
            assert!(window.layout_node_capacity() >= 1_500);
            window.clear_layout_cache();
            assert_eq!(window.layout_node_capacity(), 0);
            assert_eq!(window.layout_aux_allocated_bytes(), 0);
        })
        .expect("window should remain open");
    }

    #[crate::test]
    fn taffy_shrinks_with_headroom_for_peak_low_usage(cx: &mut TestAppContext) {
        let count = Rc::new(Cell::new(2_000usize));
        let count_for_view = count.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct DynamicList(Rc<Cell<usize>>);
            impl Render for DynamicList {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let count = self.0.get();
                    div()
                        .flex()
                        .children((0..count).map(|index| div().id(index).size(px(4.))))
                }
            }
            DynamicList(count_for_view)
        });
        let draw_capacity = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                window.layout_node_capacity()
            })
            .expect("window should remain open")
        };

        let peak = draw_capacity(cx);
        assert!(peak >= 2_000);

        // Evict spike nodes (1 frame queues free_nodes, next frame removes them).
        count.set(4);
        draw_capacity(cx);

        // Within the 64-frame low-usage window, include a 200-node frame (still <= peak / 4).
        for frame in 0..LAYOUT_BUFFER_SHRINK_FRAMES {
            count.set(if frame == 10 { 200 } else { 4 });
            draw_capacity(cx);
        }
        let stepped = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            (400..=512).contains(&stepped),
            "expected ~2x headroom for 200 peak low nodes, got {stepped}"
        );

        // Another 64 frames at 4 nodes shrink all the way down to MIN_TAFFY_NODE_CAPACITY.
        count.set(4);
        for _ in 0..LAYOUT_BUFFER_SHRINK_FRAMES {
            draw_capacity(cx);
        }
        let final_capacity = cx
            .update_window(window.into(), |_, window, _| window.layout_node_capacity())
            .expect("window should remain open");
        assert!(
            final_capacity <= MIN_TAFFY_NODE_CAPACITY,
            "expected final capacity <= {MIN_TAFFY_NODE_CAPACITY}, got {final_capacity}"
        );
    }

    #[crate::test]
    fn cached_node_size_stays_compact() {
        assert!(size_of::<CachedNode>() <= 16);
    }

    #[test]
    fn default_taffy_style_matches_default_gpui_style() {
        let gpui_default = Style::default();
        for (rem_size, scale_factor) in [(px(16.), 1.), (px(12.), 1.5), (px(18.), 2.)] {
            let converted = to_taffy_style(
                LayoutRequest::from(&gpui_default),
                false,
                rem_size,
                scale_factor,
            );
            assert_eq!(default_taffy_style(), converted);
        }
    }

    /// A default-styled leaf using `request_default_hashed_measure` with an explicit key,
    /// variant (to test `MeasureReuse::ReplaceInPlace`), and measurement counter.
    struct HashedMeasuredLeaf {
        key: usize,
        variant: u32,
        size: Size<Pixels>,
        measurements: Rc<Cell<usize>>,
    }

    impl HashedMeasuredLeaf {
        fn new(key: usize, width: f32, height: f32, measurements: Rc<Cell<usize>>) -> Self {
            Self {
                key,
                variant: 0,
                size: size(px(width), px(height)),
                measurements,
            }
        }

        fn with_variant(mut self, variant: u32) -> Self {
            self.variant = variant;
            self
        }
    }

    impl Element for HashedMeasuredLeaf {
        type RequestLayoutState = ();
        type PrepaintState = ();

        fn id(&self) -> Option<ElementId> {
            None
        }

        fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            window: &mut Window,
            _: &mut App,
        ) -> (LayoutId, ()) {
            #[derive(Clone, Copy)]
            struct Key {
                id: usize,
                variant: u32,
                size: Size<Pixels>,
            }
            let key = Key {
                id: self.key,
                variant: self.variant,
                size: self.size,
            };
            let measurements = self.measurements.clone();
            let layout_id = window.request_default_hashed_measure(
                key,
                |next, prev| {
                    if next.id != prev.id {
                        MeasureReuse::Mismatch
                    } else if next.variant != prev.variant || next.size != prev.size {
                        MeasureReuse::ReplaceInPlace
                    } else {
                        MeasureReuse::Reuse
                    }
                },
                |key| {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = gpui_util::collections::FxHasher::default();
                    key.id.hash(&mut hasher);
                    key.variant.hash(&mut hasher);
                    hasher.finish()
                },
                move |key, _, _, _, _, _| {
                    measurements.set(measurements.get() + 1);
                    LeafMeasurement {
                        size: key.size,
                        first_baseline: None,
                    }
                },
            );
            (layout_id, ())
        }

        fn prepaint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }

        fn paint(
            &mut self,
            _: Option<&GlobalElementId>,
            _: Option<&InspectorElementId>,
            _: Bounds<Pixels>,
            _: &mut (),
            _: &mut (),
            _: &mut Window,
            _: &mut App,
        ) {
        }
    }

    #[crate::test]
    fn layout_scope_resyncs_unnamed_insertion_and_deletion_without_remeasuring_siblings(
        cx: &mut TestAppContext,
    ) {
        let row_count = 12usize;
        let hashed_counts: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..row_count).map(|_| Rc::new(Cell::new(0))).collect());
        let unhashed_counts: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..row_count).map(|_| Rc::new(Cell::new(0))).collect());

        let make_frames =
            |hashed: Rc<Vec<Rc<Cell<usize>>>>, unhashed: Rc<Vec<Rc<Cell<usize>>>>| -> Vec<Frame> {
                let build_row =
                    |ix: usize, hashed: &Vec<Rc<Cell<usize>>>, unhashed: &Vec<Rc<Cell<usize>>>| {
                        div()
                            .flex()
                            .gap(px(4.))
                            .debug_selector(move || format!("row-{ix}"))
                            .child(div().w(px(8. + ix as f32)).h(px(14.)))
                            .child(HashedMeasuredLeaf::new(
                                ix,
                                40. + ix as f32 * 3.,
                                16.,
                                hashed[ix].clone(),
                            ))
                            .child(MeasuredLeaf::with_counter(
                                size(px(20. + ix as f32), px(12.)),
                                unhashed[ix].clone(),
                            ))
                    };
                vec![
                    // Frame 0: initial 12 rows.
                    {
                        let (h, u) = (hashed.clone(), unhashed.clone());
                        frame(move |_| {
                            div()
                                .flex()
                                .flex_col()
                                .children((0..row_count).map(|ix| build_row(ix, &h, &u)))
                                .into_any_element()
                        })
                    },
                    // Frame 1: insert a conditional prefix (cursor-blink pattern).
                    {
                        let (h, u) = (hashed.clone(), unhashed.clone());
                        frame(move |_| {
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .debug_selector(|| "prefix".into())
                                        .child(div().w(px(2.)).h(px(14.))),
                                )
                                .children((0..row_count).map(|ix| build_row(ix, &h, &u)))
                                .into_any_element()
                        })
                    },
                    // Frame 2: remove the prefix again.
                    {
                        let (h, u) = (hashed.clone(), unhashed.clone());
                        frame(move |_| {
                            div()
                                .flex()
                                .flex_col()
                                .children((0..row_count).map(|ix| build_row(ix, &h, &u)))
                                .into_any_element()
                        })
                    },
                    // Frame 3: insert a middle element between row 5 and row 6.
                    {
                        let (h, u) = (hashed.clone(), unhashed.clone());
                        frame(move |_| {
                            div()
                                .flex()
                                .flex_col()
                                .children((0..6).map(|ix| build_row(ix, &h, &u)))
                                .child(div().w(px(30.)).h(px(10.)).debug_selector(|| "mid".into()))
                                .children((6..row_count).map(|ix| build_row(ix, &h, &u)))
                                .into_any_element()
                        })
                    },
                    // Frame 4: delete row 3 and remove the middle element.
                    {
                        let (h, u) = (hashed, unhashed);
                        frame(move |_| {
                            div()
                                .flex()
                                .flex_col()
                                .children(
                                    (0..row_count)
                                        .filter(|&ix| ix != 3)
                                        .map(|ix| build_row(ix, &h, &u)),
                                )
                                .into_any_element()
                        })
                    },
                ]
            };

        // 1. Verify exact bounds parity against uncached on every frame.
        let uncached_check_h: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..row_count).map(|_| Rc::new(Cell::new(0))).collect());
        let uncached_check_u: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..row_count).map(|_| Rc::new(Cell::new(0))).collect());
        assert_frames_match_uncached(cx, make_frames(uncached_check_h, uncached_check_u));

        // 2. Verify zero re-measurements of surviving rows in a cached window.
        let frames = Rc::new(make_frames(hashed_counts.clone(), unhashed_counts.clone()));
        let frame_ix = Rc::new(Cell::new(0usize));
        let window = cx.open_window(size(px(800.), px(600.)), {
            let frame_ix = frame_ix.clone();
            let frames = frames.clone();
            move |_, _| FrameView {
                frame: frame_ix,
                frames,
            }
        });

        let draw = |cx: &mut TestAppContext, ix: usize| {
            frame_ix.set(ix);
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };

        draw(cx, 0);
        let initial_hashed: Vec<usize> = hashed_counts.iter().map(|c| c.get()).collect();
        let initial_unhashed: Vec<usize> = unhashed_counts.iter().map(|c| c.get()).collect();
        assert!(initial_hashed.iter().all(|&c| c > 0));
        assert!(initial_unhashed.iter().all(|&c| c > 0));

        for next_frame in 1..frames.len() {
            draw(cx, next_frame);
            for ix in 0..row_count {
                assert_eq!(
                    hashed_counts[ix].get(),
                    initial_hashed[ix],
                    "hashed row {ix} was re-measured on frame {next_frame}"
                );
                assert_eq!(
                    unhashed_counts[ix].get(),
                    initial_unhashed[ix],
                    "unhashed row {ix} was re-measured on frame {next_frame}"
                );
            }
        }
    }

    #[crate::test]
    fn layout_scope_resyncs_scroll_up_down_large_jump_and_reorder(cx: &mut TestAppContext) {
        let total_rows = 60usize;
        let counts: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..total_rows).map(|_| Rc::new(Cell::new(0))).collect());

        let sequences: Vec<Vec<usize>> = vec![
            (10..35).collect(), // Frame 0: initial 25-row window (> MIN_PREV_FOR_MEASURE_INDEX)
            (13..38).collect(), // Frame 1: small downward scroll (+3, fast forward scan)
            (25..50).collect(), // Frame 2: large downward jump (+12, lazy measure_index)
            (22..47).collect(), // Frame 3: small upward scroll (-3, prefix misses + lockstep)
            (16..41).collect(), // Frame 4: larger upward scroll (-6)
            (16..41).rev().collect(), // Frame 5: full reverse (measure_index backward matches)
        ];

        // 1. Verify exact bounds parity against uncached with real StyledText rows.
        let text_frames: Vec<Frame> = sequences
            .iter()
            .cloned()
            .map(|rows| {
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children(rows.iter().map(|&ix| {
                            div()
                                .flex()
                                .debug_selector(move || format!("text-row-{ix}"))
                                .child(StyledText::new(format!(
                                    "fn line_{ix:03}(arg: usize) -> usize {{ arg + {ix} }}"
                                )))
                        }))
                        .into_any_element()
                })
            })
            .collect();
        assert_frames_match_uncached(cx, text_frames);

        // 2. Verify reuse counts across every scroll and reorder transition.
        let measure_frames: Rc<Vec<Frame>> = Rc::new(
            sequences
                .iter()
                .cloned()
                .map(|rows| {
                    let counts = counts.clone();
                    frame(move |_| {
                        div()
                            .flex()
                            .flex_col()
                            .children(rows.iter().map(|&ix| {
                                div()
                                    .flex()
                                    .debug_selector(move || format!("row-{ix}"))
                                    .child(HashedMeasuredLeaf::new(
                                        ix,
                                        60. + (ix % 17) as f32 * 4.,
                                        18.,
                                        counts[ix].clone(),
                                    ))
                            }))
                            .into_any_element()
                    })
                })
                .collect(),
        );
        let frame_ix = Rc::new(Cell::new(0usize));
        let window = cx.open_window(size(px(800.), px(600.)), {
            let frame_ix = frame_ix.clone();
            let frames = measure_frames.clone();
            move |_, _| FrameView {
                frame: frame_ix,
                frames,
            }
        });
        let snapshot = || -> Vec<usize> { counts.iter().map(|c| c.get()).collect() };
        let draw = |cx: &mut TestAppContext, ix: usize| {
            frame_ix.set(ix);
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };

        // Frame 0: initial 10..35.
        draw(cx, 0);
        let after_0 = snapshot();
        for ix in 10..35 {
            assert!(after_0[ix] > 0, "row {ix} should be measured on frame 0");
        }

        // Frame 1: small downward scroll (13..38) -> ALL overlapping rows 13..35 stay cached!
        draw(cx, 1);
        let after_1 = snapshot();
        for ix in 13..35 {
            assert_eq!(
                after_1[ix], after_0[ix],
                "overlapping row {ix} was re-measured on small downward scroll"
            );
        }

        // Frame 2: large downward jump (25..50) -> index builds after 2 misses, so rows 27..38 stay cached!
        draw(cx, 2);
        let after_2 = snapshot();
        for ix in 27..38 {
            assert_eq!(
                after_2[ix], after_1[ix],
                "overlapping row {ix} was re-measured on large downward jump"
            );
        }

        // Frame 3: small upward scroll (22..47) -> ALL overlapping rows 25..47 stay cached!
        draw(cx, 3);
        let after_3 = snapshot();
        for ix in 25..47 {
            assert_eq!(
                after_3[ix], after_2[ix],
                "overlapping row {ix} was re-measured on small upward scroll"
            );
        }

        // Frame 4: larger upward scroll (16..41) -> stealing doomed tail nodes preserves ALL
        // overlapping front rows (22..41)!
        draw(cx, 4);
        let after_4 = snapshot();
        for ix in 22..41 {
            assert_eq!(
                after_4[ix], after_3[ix],
                "overlapping row {ix} was re-measured on larger upward scroll"
            );
        }

        // Frame 5: full reverse (40 down to 16) -> measure_index backward lookup reuses rows!
        draw(cx, 5);
        let after_5 = snapshot();
        let reused_on_reverse = (16..41).filter(|&ix| after_5[ix] == after_4[ix]).count();
        assert!(
            reused_on_reverse >= 20,
            "expected >= 20/25 rows reused on full reverse, got {reused_on_reverse}"
        );
    }

    #[crate::test]
    fn layout_scope_handles_duplicate_lines_same_text_updates_and_bulk_replacement(
        cx: &mut TestAppContext,
    ) {
        // 1. Duplicate identical lines across scrolling + same-text highlight/font-size update.
        let lines: Rc<Vec<&'static str>> = Rc::new(vec![
            "fn a() {",
            "    let x = 1;",
            "}",
            "fn b() {",
            "    let y = 2;",
            "}",
            "fn c() {",
            "    let z = 3;",
            "}",
            "fn d() {",
            "    let w = 4;",
            "}",
            "fn e() {",
            "    let u = 5;",
            "}",
            "fn f() {",
            "    let v = 6;",
            "}",
            "fn g() {",
            "    let q = 7;",
            "}",
            "fn h() {",
            "    let r = 8;",
            "}",
        ]);
        let dup_frames: Vec<Frame> = vec![
            // Frame 0: lines 0..18
            {
                let lines = lines.clone();
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children((0..18).map(|i| {
                            div()
                                .flex()
                                .debug_selector(move || format!("dup-{i}"))
                                .child(StyledText::new(lines[i]))
                        }))
                        .into_any_element()
                })
            },
            // Frame 1: scroll down by 3 (lines 3..21) with multiple duplicate "}" lines.
            {
                let lines = lines.clone();
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children((3..21).map(|i| {
                            div()
                                .flex()
                                .debug_selector(move || format!("dup-{i}"))
                                .child(StyledText::new(lines[i]))
                        }))
                        .into_any_element()
                })
            },
            // Frame 2: scroll back up by 3 (lines 0..18) and change font size on line 0
            // (exercises ReplaceInPlace on same text with changed measurement inputs).
            {
                let lines = lines.clone();
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children((0..18).map(|i| {
                            let mut row = div().flex().debug_selector(move || format!("dup-{i}"));
                            if i == 0 {
                                row = row.text_size(px(24.));
                            }
                            row.child(StyledText::new(lines[i]))
                        }))
                        .into_any_element()
                })
            },
            // Frame 3: same lines 0..18, change font size on line 0 again (fast path ReplaceInPlace).
            {
                let lines = lines.clone();
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children((0..18).map(|i| {
                            let mut row = div().flex().debug_selector(move || format!("dup-{i}"));
                            if i == 0 {
                                row = row.text_size(px(12.));
                            }
                            row.child(StyledText::new(lines[i]))
                        }))
                        .into_any_element()
                })
            },
        ];
        assert_frames_match_uncached(cx, dup_frames);

        // Verify ReplaceInPlace updates only the modified sibling without re-measuring others.
        let counts: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..10).map(|_| Rc::new(Cell::new(0))).collect());
        let variant = Rc::new(Cell::new(0u32));
        let window = cx.open_window(size(px(800.), px(600.)), {
            let counts = counts.clone();
            let variant = variant.clone();
            move |_, _| {
                struct VariantList {
                    counts: Rc<Vec<Rc<Cell<usize>>>>,
                    variant: Rc<Cell<u32>>,
                }
                impl Render for VariantList {
                    fn render(
                        &mut self,
                        _: &mut Window,
                        _: &mut Context<Self>,
                    ) -> impl IntoElement {
                        let v = self.variant.get();
                        div().flex().flex_col().children((0..10).map(|ix| {
                            let width = if ix == 0 { 50. + v as f32 * 20. } else { 40. };
                            HashedMeasuredLeaf::new(ix, width, 16., self.counts[ix].clone())
                                .with_variant(if ix == 0 { v } else { 0 })
                        }))
                    }
                }
                VariantList { counts, variant }
            }
        });
        let draw_variant = |cx: &mut TestAppContext, v: u32| {
            variant.set(v);
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };
        draw_variant(cx, 0);
        let before: Vec<usize> = counts.iter().map(|c| c.get()).collect();
        draw_variant(cx, 1);
        assert!(
            counts[0].get() > before[0],
            "modified row 0 should re-measure"
        );
        for ix in 1..10 {
            assert_eq!(
                counts[ix].get(),
                before[ix],
                "unchanged sibling {ix} should not re-measure after ReplaceInPlace"
            );
        }

        // 2. Bulk replacement (every row changes every frame): bounds stay exact and
        // node count stays bounded.
        let bulk_frames: Vec<Frame> = (0..5usize)
            .map(|round| {
                frame(move |_| {
                    div()
                        .flex()
                        .flex_col()
                        .children((0..30).map(|ix| {
                            div()
                                .flex()
                                .debug_selector(move || format!("bulk-{ix}"))
                                .child(StyledText::new(format!("round-{round}-item-{ix}-text")))
                        }))
                        .into_any_element()
                })
            })
            .collect();
        let node_counts = assert_frames_match_uncached_with(
            cx,
            bulk_frames,
            |_| {},
            |window| window.layout_node_count(),
        );
        // Cached node count stays bounded (at most ~2x single-frame live nodes during 1-frame free list).
        let uncached_nodes = node_counts[0][1];
        for (frame_ix, [cached_nodes, _]) in node_counts.iter().enumerate() {
            assert!(
                *cached_nodes <= uncached_nodes * 2,
                "frame {frame_ix} leaked layout nodes: cached={cached_nodes}, uncached={uncached_nodes}"
            );
        }
    }

    #[crate::test]
    fn layout_scope_mixed_hashed_and_unhashed_measures_resync_together(cx: &mut TestAppContext) {
        let hashed_counts: Rc<Vec<Rc<Cell<usize>>>> =
            Rc::new((0..24).map(|_| Rc::new(Cell::new(0))).collect());
        let trailing_unhashed = Rc::new(Cell::new(0usize));
        let shifted = Rc::new(Cell::new(false));

        let window = cx.open_window(size(px(800.), px(600.)), {
            let trailing_unhashed = trailing_unhashed.clone();
            let shifted = shifted.clone();
            move |_, _| {
                struct MixedScope {
                    hashed_counts: Rc<Vec<Rc<Cell<usize>>>>,
                    trailing_unhashed: Rc<Cell<usize>>,
                    shifted: Rc<Cell<bool>>,
                }
                impl Render for MixedScope {
                    fn render(
                        &mut self,
                        _: &mut Window,
                        _: &mut Context<Self>,
                    ) -> impl IntoElement {
                        let (start, end) = if self.shifted.get() { (0, 22) } else { (4, 24) };
                        div()
                            .flex()
                            .flex_col()
                            .children((start..end).map(|ix| {
                                HashedMeasuredLeaf::new(
                                    ix,
                                    50.,
                                    12.,
                                    self.hashed_counts[ix].clone(),
                                )
                            }))
                            .child(MeasuredLeaf::with_counter(
                                size(px(77.), px(15.)),
                                self.trailing_unhashed.clone(),
                            ))
                    }
                }
                MixedScope {
                    hashed_counts,
                    trailing_unhashed,
                    shifted,
                }
            }
        });

        let draw = |cx: &mut TestAppContext, is_shifted: bool| {
            shifted.set(is_shifted);
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };

        // Frame 0: rows 4..24 + trailing unhashed leaf.
        draw(cx, false);
        let unhashed_before = trailing_unhashed.get();
        assert!(unhashed_before > 0);

        // Frame 1: prepend 4 new hashed rows (0..4) before rows 4..24 so `measure_index_built`
        // triggers on miss 2, then verify the trailing unhashed leaf STILL reuses its cached node!
        draw(cx, true);
        assert_eq!(
            trailing_unhashed.get(),
            unhashed_before,
            "trailing unhashed measure should still resync after sibling hashed measures built measure_index"
        );
    }

    #[crate::test]
    fn stretched_default_styled_text_root_restores_default_style_when_nested(
        cx: &mut TestAppContext,
    ) {
        let frames: Vec<Frame> = vec![
            // Frame 0: bare StyledText root gets `stretch_auto_size_to_fill` to 800x600.
            frame(|_| StyledText::new("Short label").into_any_element()),
            // Frame 1: same text now nested inside a flex row (not stretched to 800x600).
            frame(|_| {
                div()
                    .flex()
                    .items_start()
                    .child(
                        div()
                            .debug_selector(|| "wrapped-text".into())
                            .child(StyledText::new("Short label")),
                    )
                    .into_any_element()
            }),
        ];

        // Frame 0 has no debug selector, so test directly on cached vs uncached windows.
        let frames = Rc::new(frames);
        let frame_ix = Rc::new(Cell::new(0usize));
        let windows = [false, true].map(|rebuild| {
            let frames = frames.clone();
            let frame_ix = frame_ix.clone();
            let window = cx.open_window(size(px(800.), px(600.)), move |_, _| FrameView {
                frame: frame_ix,
                frames,
            });
            (AnyWindowHandle::from(window), rebuild)
        });
        for ix in 0..2 {
            frame_ix.set(ix);
            let [cached, uncached] = windows.map(|(window, rebuild)| {
                cx.update_window(window, |_, window, cx| {
                    if rebuild {
                        window.clear_layout_cache();
                    }
                    window.refresh();
                    window.draw(cx).clear(cx);
                    window
                        .rendered_frame
                        .debug_bounds
                        .get("wrapped-text")
                        .copied()
                })
                .expect("window should remain open")
            });
            if ix == 1 {
                let cached = cached.expect("wrapped-text bounds should exist");
                let uncached = uncached.expect("wrapped-text bounds should exist");
                assert_eq!(cached, uncached);
                assert!(
                    cached.size.width < px(200.) && cached.size.height < px(100.),
                    "text kept stale stretched root size: {cached:?}"
                );
            }
        }
    }

    #[crate::test]
    fn diverged_scope_scratch_buffers_shrink_after_sustained_idle_and_clear_cache(
        cx: &mut TestAppContext,
    ) {
        let mode = Rc::new(Cell::new(0u8));
        let tick = Rc::new(Cell::new(0usize));
        let window = cx.open_window(size(px(800.), px(600.)), {
            let mode = mode.clone();
            let tick = tick.clone();
            move |_, _| {
                struct DivergeStress {
                    mode: Rc<Cell<u8>>,
                    tick: Rc<Cell<usize>>,
                }
                impl Render for DivergeStress {
                    fn render(
                        &mut self,
                        _: &mut Window,
                        _: &mut Context<Self>,
                    ) -> impl IntoElement {
                        let m = self.mode.get();
                        let t = self.tick.get();
                        match m {
                            // Mode 0: seed two keyed scopes (small + large 2,500-item scope).
                            0 => div()
                                .flex()
                                .flex_col()
                                .child(
                                    div().id("small-scope").children(
                                        (0..4).map(|i| StyledText::new(format!("s-{i}"))),
                                    ),
                                )
                                .child(div().id("large-scope").children(
                                    (0..2_500).map(|i| StyledText::new(format!("large-line-{i}"))),
                                )),
                            // Mode 1: diverge BOTH scopes simultaneously so slot 1 holds the
                            // 2,500-item `prev` and `measure_index` buffers (> 64 KB).
                            1 => {
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .id("small-scope")
                                            .child(StyledText::new("inserted-small"))
                                            .children(
                                                (0..4).map(|i| StyledText::new(format!("s-{i}"))),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("large-scope")
                                            .children((0..3).map(|i| {
                                                StyledText::new(format!("new-prefix-{i}"))
                                            }))
                                            .children((0..2_500).map(|i| {
                                                StyledText::new(format!("large-line-{i}"))
                                            })),
                                    )
                            }
                            // Mode 2: only the small scope diverges each frame while slot 1 stays idle.
                            2 => {
                                let mut small = div().id("small-scope");
                                if t.is_multiple_of(2) {
                                    small = small.child(StyledText::new(format!("flip-{t}")));
                                }
                                small = small
                                    .children((0..4).map(|i| StyledText::new(format!("s-{i}"))));
                                div().flex().flex_col().child(small)
                            }
                            // Mode 3: steady state (no scope diverges).
                            _ => div().flex().flex_col().child(
                                div()
                                    .id("small-scope")
                                    .children((0..4).map(|i| StyledText::new(format!("s-{i}")))),
                            ),
                        }
                    }
                }
                DivergeStress { mode, tick }
            }
        });

        let draw = |cx: &mut TestAppContext, m: u8, t: usize| {
            mode.set(m);
            tick.set(t);
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                window.layout_aux_allocated_bytes()
            })
            .expect("window should remain open")
        };

        draw(cx, 0, 0);
        let peak_aux = draw(cx, 1, 1);
        assert!(
            peak_aux > MAX_IDLE_LAYOUT_BUFFER_BYTES * 4,
            "expected large diverged scratch peak, got {peak_aux}"
        );

        // Keep slot 0 active while slot 1 is idle across the hysteresis window: slot 1's
        // inner buffers must still shrink via `shrink_idle`.
        let mut after_partial_idle = peak_aux;
        for step in 0..(LAYOUT_BUFFER_SHRINK_FRAMES as usize + 2) {
            after_partial_idle = draw(cx, 2, step);
        }
        assert!(
            after_partial_idle < peak_aux / 2,
            "idle diverged slot failed to shrink: peak={peak_aux}, after={after_partial_idle}"
        );

        // Steady state across the hysteresis window shrinks `diverged_scopes` down too.
        for step in 0..(LAYOUT_BUFFER_SHRINK_FRAMES as usize + 2) {
            draw(cx, 3, step);
        }

        // Explicit `clear_layout_cache()` drops all auxiliary storage immediately.
        cx.update_window(window.into(), |_, window, _| {
            window.clear_layout_cache();
            assert_eq!(window.layout_aux_allocated_bytes(), 0);
        })
        .expect("window should remain open");
    }

    #[crate::test]
    fn reused_node_with_explicit_size_remeasures_when_is_replaced_changes(cx: &mut TestAppContext) {
        let is_replaced = Rc::new(Cell::new(false));
        let measures = Rc::new(Cell::new(0usize));
        let observed_available = Rc::new(RefCell::new(Vec::<Size<AvailableSpace>>::new()));

        struct ReplacedMeasureLeaf {
            is_replaced: Rc<Cell<bool>>,
            measures: Rc<Cell<usize>>,
            observed_available: Rc<RefCell<Vec<Size<AvailableSpace>>>>,
        }

        impl Element for ReplacedMeasureLeaf {
            type RequestLayoutState = ();
            type PrepaintState = ();

            fn id(&self) -> Option<ElementId> {
                None
            }

            fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
                None
            }

            fn request_layout(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                window: &mut Window,
                _: &mut App,
            ) -> (LayoutId, ()) {
                let mut style = Style::default();
                style.size = size(px(100.).into(), px(50.).into());
                style.padding = Edges::all(px(10.).into());
                let measures = self.measures.clone();
                let observed_available = self.observed_available.clone();
                let layout_id = window.request_keyed_measure(
                    LayoutRequest {
                        style: &style,
                        is_replaced: self.is_replaced.get(),
                        sides_follow_ratio: false,
                    },
                    (),
                    |_, _| true,
                    move |_, _, available_space, _, _, _| {
                        measures.set(measures.get() + 1);
                        observed_available.borrow_mut().push(available_space);
                        LeafMeasurement {
                            size: size(px(10.), px(10.)),
                            first_baseline: None,
                        }
                    },
                );
                (layout_id, ())
            }

            fn prepaint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut Window,
                _: &mut App,
            ) {
            }

            fn paint(
                &mut self,
                _: Option<&GlobalElementId>,
                _: Option<&InspectorElementId>,
                _: Bounds<Pixels>,
                _: &mut (),
                _: &mut (),
                _: &mut Window,
                _: &mut App,
            ) {
            }
        }

        let is_replaced_for_view = is_replaced.clone();
        let measures_for_view = measures.clone();
        let observed_for_view = observed_available.clone();
        let window = cx.open_window(size(px(800.), px(600.)), move |_, _| {
            struct Host {
                is_replaced: Rc<Cell<bool>>,
                measures: Rc<Cell<usize>>,
                observed_available: Rc<RefCell<Vec<Size<AvailableSpace>>>>,
            }
            impl Render for Host {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    div()
                        .flex()
                        .flex_col()
                        .w(px(200.))
                        .h(px(200.))
                        .child(ReplacedMeasureLeaf {
                            is_replaced: self.is_replaced.clone(),
                            measures: self.measures.clone(),
                            observed_available: self.observed_available.clone(),
                        })
                }
            }
            Host {
                is_replaced: is_replaced_for_view,
                measures: measures_for_view,
                observed_available: observed_for_view,
            }
        });

        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
            })
            .expect("window should remain open");
        };

        draw(cx);
        let first_measures = measures.get();
        let first_available = observed_available.borrow().last().copied();
        assert!(first_measures >= 1);

        is_replaced.set(true);
        draw(cx);
        let second_measures = measures.get();
        let second_available = observed_available.borrow().last().copied();
        assert!(
            second_measures > first_measures,
            "expected remeasure when is_replaced toggled: {first_measures} -> {second_measures}"
        );
        assert_ne!(
            first_available, second_available,
            "expected replaced_element_space to change available space"
        );

        draw(cx);
        assert_eq!(measures.get(), second_measures);
    }

    #[crate::test]
    fn grid_template_matches_and_updates_cached_layout(cx: &mut TestAppContext) {
        let grid_cols = Rc::new(Cell::new(Some(GridTemplate {
            repeat: 2,
            min_size: crate::GridTemplateMinSize::Zero,
        })));
        let measures = Rc::new(Cell::new(0usize));

        let grid_cols_for_view = grid_cols.clone();
        let measures_for_view = measures.clone();
        let window = cx.open_window(size(px(200.), px(100.)), move |_, _| {
            struct GridHost {
                grid_cols: Rc<Cell<Option<GridTemplate>>>,
                measures: Rc<Cell<usize>>,
            }
            impl Render for GridHost {
                fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                    let mut root = div().w(px(200.)).h(px(100.));
                    root.style().display = Some(crate::Display::Grid);
                    root.style().grid_cols = self.grid_cols.get();
                    root.child(div().debug_selector(|| "cell".into()).child(
                        MeasuredLeaf::with_counter(size(px(10.), px(10.)), self.measures.clone()),
                    ))
                }
            }
            GridHost {
                grid_cols: grid_cols_for_view,
                measures: measures_for_view,
            }
        });

        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                window.rendered_frame.debug_bounds["cell"].size.width
            })
            .expect("window should remain open")
        };

        assert_eq!(draw(cx), px(100.));
        let measures_after_first = measures.get();

        // Steady-state frame with identical grid template should hit Taffy's cache.
        assert_eq!(draw(cx), px(100.));
        assert_eq!(measures.get(), measures_after_first);

        grid_cols.set(Some(GridTemplate {
            repeat: 4,
            min_size: crate::GridTemplateMinSize::Zero,
        }));
        assert_eq!(draw(cx), px(50.));

        grid_cols.set(None);
        assert_eq!(draw(cx), px(200.));
    }

    fn random_style(rng: &mut StdRng) -> Style {
        fn pixels(rng: &mut StdRng) -> AbsoluteLength {
            match rng.random_range(0..4) {
                0 => px(0.).into(),
                1 => px(1.3).into(),
                2 => rems(0.5).into(),
                _ => px(rng.random_range(-4..60) as f32 / 3.).into(),
            }
        }
        fn definite(rng: &mut StdRng) -> DefiniteLength {
            if rng.random_bool(0.3) {
                DefiniteLength::Fraction(rng.random_range(0..5) as f32 / 7.)
            } else {
                pixels(rng).into()
            }
        }
        fn length(rng: &mut StdRng) -> Length {
            if rng.random_bool(0.5) {
                Length::Auto
            } else {
                definite(rng).into()
            }
        }
        fn edges<T: Clone + std::fmt::Debug + Default + PartialEq>(
            rng: &mut StdRng,
            side: fn(&mut StdRng) -> T,
        ) -> Edges<T> {
            Edges {
                top: side(rng),
                right: side(rng),
                bottom: side(rng),
                left: side(rng),
            }
        }
        fn sides<T: Clone + std::fmt::Debug + Default + PartialEq>(
            rng: &mut StdRng,
            side: fn(&mut StdRng) -> T,
        ) -> Size<T> {
            size(side(rng), side(rng))
        }
        fn pick<T: Copy>(rng: &mut StdRng, values: &[T]) -> T {
            values[rng.random_range(0..values.len())]
        }
        fn placement(rng: &mut StdRng) -> crate::GridPlacement {
            match rng.random_range(0..3) {
                0 => crate::GridPlacement::Auto,
                1 => crate::GridPlacement::Line(rng.random_range(1..3)),
                _ => crate::GridPlacement::Span(rng.random_range(1..3)),
            }
        }
        fn template(rng: &mut StdRng) -> Option<GridTemplate> {
            rng.random_bool(0.5).then(|| GridTemplate {
                repeat: rng.random_range(1..4),
                min_size: pick(
                    rng,
                    &[
                        crate::GridTemplateMinSize::Zero,
                        crate::GridTemplateMinSize::MinContent,
                        crate::GridTemplateMinSize::MaxContent,
                    ],
                ),
            })
        }
        use crate::{
            AlignContent, AlignItems, Display, FlexDirection, FlexWrap, Overflow, Position,
        };
        let items = [
            None,
            Some(AlignItems::Start),
            Some(AlignItems::Center),
            Some(AlignItems::Stretch),
        ];
        let content = [
            None,
            Some(AlignContent::Center),
            Some(AlignContent::SpaceBetween),
        ];
        let overflow = [Overflow::Visible, Overflow::Hidden, Overflow::Scroll];
        Style {
            display: pick(
                rng,
                &[
                    Display::Flex,
                    Display::Flex,
                    Display::Block,
                    Display::Grid,
                    Display::None,
                ],
            ),
            overflow: point(pick(rng, &overflow), pick(rng, &overflow)),
            scrollbar_width: pixels(rng),
            position: pick(
                rng,
                &[Position::Relative, Position::Relative, Position::Absolute],
            ),
            inset: edges(rng, length),
            size: sides(rng, length),
            min_size: sides(rng, length),
            max_size: sides(rng, length),
            aspect_ratio: pick(rng, &[None, None, Some(1.5), Some(0.7)]),
            margin: edges(rng, length),
            padding: edges(rng, definite),
            border_widths: edges(rng, pixels),
            align_items: pick(rng, &items),
            align_self: pick(rng, &items),
            align_content: pick(rng, &content),
            justify_content: pick(rng, &content),
            gap: sides(rng, definite),
            flex_direction: pick(
                rng,
                &[
                    FlexDirection::Row,
                    FlexDirection::Column,
                    FlexDirection::RowReverse,
                ],
            ),
            flex_wrap: pick(rng, &[FlexWrap::NoWrap, FlexWrap::Wrap]),
            flex_basis: length(rng),
            flex_grow: pick(rng, &[0., 1., 2.5]),
            flex_shrink: pick(rng, &[0., 1.]),
            grid_location: rng.random_bool(0.5).then(|| crate::GridLocation {
                row: placement(rng)..placement(rng),
                column: placement(rng)..placement(rng),
            }),
            grid_rows: template(rng),
            grid_cols: template(rng),
            ..Style::default()
        }
    }

    #[test]
    fn a_cached_style_matches_only_the_style_it_was_built_from() {
        let mut rng = StdRng::seed_from_u64(0);
        let mut changed_alone = std::collections::BTreeSet::new();
        let mut equal = 0;
        for _ in 0..4_000 {
            let base = random_style(&mut rng);
            let other = random_style(&mut rng);
            let flags = std::array::from_fn::<_, 3, _>(|_| rng.random_bool(0.3));
            let scale_factor = [1., 1.5, 2.][rng.random_range(0..3)];
            fn request(style: &Style, flags: [bool; 3]) -> LayoutRequest<'_> {
                LayoutRequest {
                    style,
                    is_replaced: flags[0],
                    sides_follow_ratio: flags[1],
                }
            }
            let build = |style: &Style| {
                to_taffy_style(request(style, flags), flags[2], px(16.), scale_factor)
            };
            let cached = build(&base);
            let mut check = |style: &Style| {
                let built = build(style);
                let is_same = built == cached;
                assert_eq!(
                    taffy_style_matches(
                        &cached,
                        request(style, flags),
                        flags[2],
                        px(16.),
                        scale_factor
                    ),
                    is_same,
                    "{cached:?}\n{built:?}"
                );
                equal += usize::from(is_same);
                let mut changed = TAFFY_STYLE_FIELDS
                    .iter()
                    .filter(|(_, is_equal)| !is_equal(&cached, &built))
                    .map(|(name, _)| *name);
                if let (Some(name), None) = (changed.next(), changed.next()) {
                    changed_alone.insert(name);
                }
            };
            check(&other);
            macro_rules! change_each {
                ($($field:ident)*) => {
                    $(check(&Style { $field: other.$field.clone(), ..base.clone() });)*
                };
            }
            change_each! {
                display overflow scrollbar_width position inset size min_size max_size
                aspect_ratio margin padding border_widths align_items align_self align_content
                justify_content gap flex_direction flex_wrap flex_basis flex_grow flex_shrink
                grid_rows grid_cols
            }
            for (row, column) in [(true, false), (false, true)] {
                let mut style = base.clone();
                if let (Some(to), Some(from)) = (&mut style.grid_location, &other.grid_location) {
                    if row {
                        to.row = from.row.clone();
                    }
                    if column {
                        to.column = from.column.clone();
                    }
                }
                check(&style);
            }
        }
        assert!(equal > 1_000, "{equal}");
        for (name, _) in TAFFY_STYLE_FIELDS {
            assert!(changed_alone.contains(name), "{name} never changed alone");
        }
    }
}
