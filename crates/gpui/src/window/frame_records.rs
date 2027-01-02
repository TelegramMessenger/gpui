//! Per-subtree frame storage for persistent frames and cached view reuse.
//!
//! Each cached view, each deferred draw, and the window root owns a [`FrameRecord`]
//! stored in a [`CompactSlotMap`]. Hot per-view lanes (`hitboxes`, `mouse_listeners`,
//! `paint_operations`, `dispatch_nodes`, `element_states`, `layout_scopes`) live directly
//! on [`FrameRecord`]; rare lanes (`line_layouts`, `tooltip_requests`, `deferred_draws`,
//! `input_handlers`, `cursor_styles`, `tab_stops`, `painted_images`,
//! `window_control_hitboxes`, `native_view_hitboxes`, `timed_redraws`, `debug_bounds`) live in
//! [`FxHashMap`]s so empty views pay zero bytes and absent lanes skip in O(1).

#[cfg(any(test, feature = "inspector", debug_assertions))]
use super::Hitbox;
use super::{
    AnyMouseListener, CompactSlotMap, CursorStyleRequest, HitboxId, ImageTileKey,
    PlatformInputHandler, RecordedHitbox, TooltipRequest,
    painted_lines::PaintedLines,
    tab_stop::{TabStopMap, TabStopOperation},
};
use crate::{
    App, AtlasTextureId, EntityId, MonochromeSprite, NativeViewId, ScaledPixels, Scene,
    SharedString, TileId, Window, WindowControlArea,
    buffer_retention::{
        BufferRetention, SHRINK_DIVISOR, SHRINK_FRAMES, min_capacity_for, shrink_vec,
    },
    element::PathHash,
    elements::GroupHitbox,
    key_dispatch::DispatchNodeId,
    scene::{GlyphSprite, OpenLayer, PaintOperations, Primitive, SpriteAnimation, SpriteRecorder},
    text_system::LineLayoutIndex,
};
#[cfg(any(test, all(debug_assertions, feature = "test-support")))]
use crate::{Bounds, Pixels};
use gpui_scheduler::Instant;
use gpui_util::collections::{FxBuildHasher, FxHashMap, FxHashSet};

type SparseMap<V> = FxHashMap<FrameRecordId, V>;
use smallvec::SmallVec;
use std::{
    any::TypeId,
    cell::Cell,
    mem,
    ops::{ControlFlow, Range},
    rc::Rc,
};

pub(super) struct DragOverHoverBinding {
    pub(super) owner: EntityId,
    pub(super) hitbox_id: HitboxId,
    pub(super) dragged_type: TypeId,
    pub(super) was_hovered: bool,
}

pub(super) struct HoverStyleBinding {
    pub(super) owner: EntityId,
    pub(super) hitbox: GroupHitbox,
    pub(super) was_hovered: bool,
}

/// Compares an `on_hover` listener with the hit test of a frame that doesn't paint it.
pub(super) type HoverListener = Rc<dyn Fn(&mut Window, &mut App)>;

#[derive(Default)]
pub(super) struct DragOverHoverBindings {
    paint_generation: u64,
    pub(super) hitboxes: SmallVec<[DragOverHoverBinding; 1]>,
    pub(super) hover_styles: SmallVec<[HoverStyleBinding; 1]>,
    pub(super) hover_listeners: SmallVec<[HoverListener; 1]>,
}

/// Generational identifier for a [`FrameRecord`] within a [`FrameRecords`] store.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) struct FrameRecordId {
    pub(super) index: u32,
    pub(super) generation: u32,
}

/// Generational identifier for a [`super::DeferredDraw`] stored on a [`super::Frame`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) struct DeferredDrawId {
    pub(super) index: u32,
    pub(super) generation: u32,
}

/// Generational identifier for an element state slot stored on [`super::Frame`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub(crate) struct ElementStateId {
    pub(super) index: u32,
    pub(super) generation: u32,
}

/// A value stored in a frame slot that can be temporarily moved out while a callback
/// or platform handler runs with mutable access to [`super::Window`].
pub(crate) enum CheckoutSlot<T> {
    Present(T),
    CheckedOut,
}

impl<T> CheckoutSlot<T> {
    #[inline]
    pub(crate) fn is_present(&self) -> bool {
        matches!(self, Self::Present(_))
    }

    #[inline]
    pub(crate) fn checkout(&mut self) -> Option<T> {
        match mem::replace(self, Self::CheckedOut) {
            Self::Present(value) => Some(value),
            Self::CheckedOut => None,
        }
    }

    #[inline]
    pub(crate) fn restore(&mut self, value: T) {
        if matches!(self, Self::CheckedOut) {
            *self = Self::Present(value);
        }
    }

    #[inline]
    pub(crate) fn set(&mut self, value: T) {
        *self = Self::Present(value);
    }
}

/// A child record nested during prepaint or paint, storing its insertion offset into
/// the parent's dense `hitboxes` or `mouse_listeners` lane.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Child {
    pub(crate) record: FrameRecordId,
    pub(crate) offset: u32,
}

const MAX_IDLE_POOLED_RECORD_BYTES: usize = 4 * 1024;

fn shrink_sparse_map<V>(map: &mut SparseMap<V>, retention: &mut BufferRetention) {
    let min_capacity = min_capacity_for::<(FrameRecordId, V)>();
    let capacity = map.capacity();
    let used = map.len();
    if let Some(target) = retention.shrink_target(used, capacity, min_capacity) {
        let mut rebuilt = SparseMap::with_capacity_and_hasher(target, FxBuildHasher);
        if rebuilt.capacity() >= capacity {
            return;
        }
        if !map.is_empty() {
            for (key, value) in map.drain() {
                rebuilt.insert(key, value);
            }
        }
        *map = rebuilt;
    }
}

#[derive(Default)]
struct SparseMapRetention {
    line_layouts: BufferRetention,
    tooltip_requests: BufferRetention,
    deferred_draws: BufferRetention,
    input_handlers: BufferRetention,
    cursor_styles: BufferRetention,
    tab_stops: BufferRetention,
    painted_images: BufferRetention,
    window_control_hitboxes: BufferRetention,
    native_view_hitboxes: BufferRetention,
    timed_redraws: BufferRetention,
    outer_groups: BufferRetention,
    drag_over_hover: BufferRetention,
    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    debug_bounds: BufferRetention,
}

/// Resources owned by freed or hidden records that [`super::Window`] must release.
#[derive(Default)]
pub(crate) struct FreedRecords {
    pub(crate) dispatch_nodes: Vec<DispatchNodeId>,
    pub(crate) cleared_paint_dispatch_nodes: Vec<DispatchNodeId>,
    pub(crate) element_states: Vec<ElementStateId>,
    pub(crate) rolled_back_element_states: Vec<(ElementStateId, FrameRecordId)>,
    pub(crate) deferred_draws: Vec<DeferredDrawId>,
    pub(crate) layout_scopes: Vec<PathHash>,
    frame_peak_dispatch_nodes: usize,
    frame_peak_cleared_paint_dispatch_nodes: usize,
    frame_peak_element_states: usize,
    frame_peak_rolled_back_element_states: usize,
    frame_peak_deferred_draws: usize,
    frame_peak_layout_scopes: usize,
    dispatch_nodes_retention: BufferRetention,
    cleared_paint_dispatch_nodes_retention: BufferRetention,
    element_states_retention: BufferRetention,
    rolled_back_element_states_retention: BufferRetention,
    deferred_draws_retention: BufferRetention,
    layout_scopes_retention: BufferRetention,
}

impl FreedRecords {
    /// Captures per-frame high-water usage before callers drain the vectors.
    pub(crate) fn note_usage(&mut self) {
        self.frame_peak_dispatch_nodes = self
            .frame_peak_dispatch_nodes
            .max(self.dispatch_nodes.len());
        self.frame_peak_cleared_paint_dispatch_nodes = self
            .frame_peak_cleared_paint_dispatch_nodes
            .max(self.cleared_paint_dispatch_nodes.len());
        self.frame_peak_element_states = self
            .frame_peak_element_states
            .max(self.element_states.len());
        self.frame_peak_rolled_back_element_states = self
            .frame_peak_rolled_back_element_states
            .max(self.rolled_back_element_states.len());
        self.frame_peak_deferred_draws = self
            .frame_peak_deferred_draws
            .max(self.deferred_draws.len());
        self.frame_peak_layout_scopes = self.frame_peak_layout_scopes.max(self.layout_scopes.len());
    }

    pub(crate) fn clear(&mut self) {
        self.note_usage();
        let dispatch_used = mem::take(&mut self.frame_peak_dispatch_nodes);
        let cleared_paint_used = mem::take(&mut self.frame_peak_cleared_paint_dispatch_nodes);
        let element_states_used = mem::take(&mut self.frame_peak_element_states);
        let rolled_back_used = mem::take(&mut self.frame_peak_rolled_back_element_states);
        let deferred_draws_used = mem::take(&mut self.frame_peak_deferred_draws);
        let layout_scopes_used = mem::take(&mut self.frame_peak_layout_scopes);

        self.dispatch_nodes.clear();
        self.cleared_paint_dispatch_nodes.clear();
        self.element_states.clear();
        self.rolled_back_element_states.clear();
        self.deferred_draws.clear();
        self.layout_scopes.clear();

        shrink_vec(
            &mut self.dispatch_nodes,
            &mut self.dispatch_nodes_retention,
            dispatch_used,
        );
        shrink_vec(
            &mut self.cleared_paint_dispatch_nodes,
            &mut self.cleared_paint_dispatch_nodes_retention,
            cleared_paint_used,
        );
        shrink_vec(
            &mut self.element_states,
            &mut self.element_states_retention,
            element_states_used,
        );
        shrink_vec(
            &mut self.rolled_back_element_states,
            &mut self.rolled_back_element_states_retention,
            rolled_back_used,
        );
        shrink_vec(
            &mut self.deferred_draws,
            &mut self.deferred_draws_retention,
            deferred_draws_used,
        );
        shrink_vec(
            &mut self.layout_scopes,
            &mut self.layout_scopes_retention,
            layout_scopes_used,
        );
    }
}

/// Link to an ancestor `.group(...)` hitbox (or an absent group name) read by a cached
/// record, validated in prepaint and rebound on reuse so reused listeners observe live hitboxes.
pub(crate) struct OuterGroupBinding {
    name: SharedString,
    /// `None` when no matching group existed at paint time (invalidates if an ancestor adds it).
    hitbox: Option<Rc<Cell<HitboxId>>>,
    /// Ancestor record steps above this record (`u32::MAX` for absent groups).
    ancestor_levels: u32,
    was_containing_mouse: bool,
    was_hovered: bool,
}

/// Lines requested from the text system, as a range within one frame's requests.
struct RecordedLineLayouts {
    generation: u64,
    range: Range<LineLayoutIndex>,
}

#[derive(Clone, Copy)]
pub(crate) enum PaintChild {
    Still(FrameRecordId),
    Scrolled(FrameRecordId, ScaledPixels, ScaledPixels, ScaledPixels),
}

/// A redraw that an element asked for with [`super::Window::request_animation_frame_at`].
struct TimedRedraw {
    at: Instant,
    /// The view to draw again, or `None` for the whole window.
    view: Option<EntityId>,
}

/// Hot per-subtree frame output owned by a cached view, deferred draw, or window root.
#[derive(Default)]
pub(crate) struct FrameRecord {
    pub(crate) hitboxes: Vec<RecordedHitbox>,
    pub(crate) mouse_listeners: Vec<AnyMouseListener>,
    /// Primitives, layers, and markers for child records in exact paint order.
    pub(crate) paint_operations: PaintOperations<PaintChild>,
    pub(crate) dispatch_nodes: Vec<DispatchNodeId>,
    pub(crate) element_states: Vec<ElementStateId>,
    pub(crate) layout_scopes: Vec<PathHash>,
    pub(crate) prepaint_children: Vec<Child>,
    pub(crate) paint_children: Vec<Child>,
    /// The lines of text of a view that is painted again. A refresh of the window has none.
    pub(super) painted_lines: Option<Box<PaintedLines>>,
    /// The record this one was last prepainted or reused in. For a deferred draw, the record that
    /// deferred it, since that is what brings it back on reuse.
    parent: FrameRecordId,
    last_used_frame: u64,
    painted: bool,
    /// True if this record or a descendant holds an [`OuterGroupBinding`].
    has_outer_groups: bool,
    /// Consecutive recycles where each lane of this pooled child record was oversized at low usage.
    low_usage_frames: [u8; 11],
}

#[derive(Clone, Copy)]
struct RecordUsage {
    hitboxes: usize,
    mouse_listeners: usize,
    paint_operations: usize,
    primitives: usize,
    monochrome_sprites: usize,
    subpixel_sprites: usize,
    dispatch_nodes: usize,
    element_states: usize,
    layout_scopes: usize,
    prepaint_children: usize,
    paint_children: usize,
}

impl FrameRecord {
    fn usage(&self) -> RecordUsage {
        RecordUsage {
            hitboxes: self.hitboxes.len(),
            mouse_listeners: self.mouse_listeners.len(),
            paint_operations: self.paint_operations.operations.len(),
            primitives: self.paint_operations.primitives.len(),
            monochrome_sprites: self.paint_operations.monochrome_sprites.len(),
            subpixel_sprites: self.paint_operations.subpixel_sprites.len(),
            dispatch_nodes: self.dispatch_nodes.len(),
            element_states: self.element_states.len(),
            layout_scopes: self.layout_scopes.len(),
            prepaint_children: self.prepaint_children.len(),
            paint_children: self.paint_children.len(),
        }
    }

    fn shrink_pooled_child(&mut self, usage: RecordUsage) {
        fn shrink_lane<T>(vec: &mut Vec<T>, used: usize, low_usage_frames: &mut u8) {
            let cap = vec.capacity();
            let min_cap = MAX_IDLE_POOLED_RECORD_BYTES / size_of::<T>().max(1);
            if cap > min_cap && used <= cap / SHRINK_DIVISOR {
                *low_usage_frames = low_usage_frames.saturating_add(1);
                if u32::from(*low_usage_frames) >= SHRINK_FRAMES {
                    let target = used.saturating_mul(2);
                    if target <= cap / 2 {
                        vec.shrink_to(target);
                    }
                    *low_usage_frames = 0;
                }
            } else {
                *low_usage_frames = 0;
            }
        }

        let counters = &mut self.low_usage_frames;
        shrink_lane(&mut self.hitboxes, usage.hitboxes, &mut counters[0]);
        shrink_lane(
            &mut self.mouse_listeners,
            usage.mouse_listeners,
            &mut counters[1],
        );
        shrink_lane(
            &mut self.paint_operations.operations,
            usage.paint_operations,
            &mut counters[2],
        );
        shrink_lane(
            &mut self.paint_operations.primitives,
            usage.primitives,
            &mut counters[3],
        );
        shrink_lane(
            &mut self.paint_operations.monochrome_sprites,
            usage.monochrome_sprites,
            &mut counters[4],
        );
        shrink_lane(
            &mut self.paint_operations.subpixel_sprites,
            usage.subpixel_sprites,
            &mut counters[5],
        );
        shrink_lane(
            &mut self.dispatch_nodes,
            usage.dispatch_nodes,
            &mut counters[6],
        );
        shrink_lane(
            &mut self.element_states,
            usage.element_states,
            &mut counters[7],
        );
        shrink_lane(
            &mut self.layout_scopes,
            usage.layout_scopes,
            &mut counters[8],
        );
        shrink_lane(
            &mut self.prepaint_children,
            usage.prepaint_children,
            &mut counters[9],
        );
        shrink_lane(
            &mut self.paint_children,
            usage.paint_children,
            &mut counters[10],
        );
    }
}

#[derive(Default)]
struct RootRecordRetention {
    hitboxes: BufferRetention,
    mouse_listeners: BufferRetention,
    paint_operations: BufferRetention,
    primitives: BufferRetention,
    monochrome_sprites: BufferRetention,
    subpixel_sprites: BufferRetention,
    dispatch_nodes: BufferRetention,
    element_states: BufferRetention,
    layout_scopes: BufferRetention,
    prepaint_children: BufferRetention,
    paint_children: BufferRetention,
    pending_hitboxes: Option<usize>,
    pending_mouse_listeners: Option<usize>,
    pending_paint_operations: Option<usize>,
    pending_primitives: Option<usize>,
    pending_monochrome_sprites: Option<usize>,
    pending_subpixel_sprites: Option<usize>,
    pending_dispatch_nodes: Option<usize>,
    pending_element_states: Option<usize>,
    pending_layout_scopes: Option<usize>,
    pending_prepaint_children: Option<usize>,
    pending_paint_children: Option<usize>,
}

impl RootRecordRetention {
    fn shrink_lane<T>(
        vec: &mut Vec<T>,
        other_capacity: usize,
        retention: &mut BufferRetention,
        pending: &mut Option<usize>,
        used: usize,
    ) {
        debug_assert!(vec.is_empty());
        let min_capacity = min_capacity_for::<T>();
        if let Some(target) = pending.take()
            && used <= target
            && vec.capacity() > min_capacity
            && target < vec.capacity()
        {
            vec.shrink_to(target);
        }
        let combined_capacity = vec.capacity().max(other_capacity);
        if let Some(target) = retention.shrink_target(used, combined_capacity, min_capacity) {
            if vec.capacity() > min_capacity && target < vec.capacity() {
                vec.shrink_to(target);
            }
            if other_capacity > min_capacity && target < other_capacity {
                *pending = Some(target);
            }
        }
    }

    fn shrink(
        &mut self,
        record: &mut FrameRecord,
        other: Option<&FrameRecord>,
        usage: RecordUsage,
    ) {
        Self::shrink_lane(
            &mut record.hitboxes,
            other.map_or(0, |r| r.hitboxes.capacity()),
            &mut self.hitboxes,
            &mut self.pending_hitboxes,
            usage.hitboxes,
        );
        Self::shrink_lane(
            &mut record.mouse_listeners,
            other.map_or(0, |r| r.mouse_listeners.capacity()),
            &mut self.mouse_listeners,
            &mut self.pending_mouse_listeners,
            usage.mouse_listeners,
        );
        Self::shrink_lane(
            &mut record.paint_operations.operations,
            other.map_or(0, |r| r.paint_operations.operations.capacity()),
            &mut self.paint_operations,
            &mut self.pending_paint_operations,
            usage.paint_operations,
        );
        Self::shrink_lane(
            &mut record.paint_operations.primitives,
            other.map_or(0, |r| r.paint_operations.primitives.capacity()),
            &mut self.primitives,
            &mut self.pending_primitives,
            usage.primitives,
        );
        Self::shrink_lane(
            &mut record.paint_operations.monochrome_sprites,
            other.map_or(0, |r| r.paint_operations.monochrome_sprites.capacity()),
            &mut self.monochrome_sprites,
            &mut self.pending_monochrome_sprites,
            usage.monochrome_sprites,
        );
        Self::shrink_lane(
            &mut record.paint_operations.subpixel_sprites,
            other.map_or(0, |r| r.paint_operations.subpixel_sprites.capacity()),
            &mut self.subpixel_sprites,
            &mut self.pending_subpixel_sprites,
            usage.subpixel_sprites,
        );
        Self::shrink_lane(
            &mut record.dispatch_nodes,
            other.map_or(0, |r| r.dispatch_nodes.capacity()),
            &mut self.dispatch_nodes,
            &mut self.pending_dispatch_nodes,
            usage.dispatch_nodes,
        );
        Self::shrink_lane(
            &mut record.element_states,
            other.map_or(0, |r| r.element_states.capacity()),
            &mut self.element_states,
            &mut self.pending_element_states,
            usage.element_states,
        );
        Self::shrink_lane(
            &mut record.layout_scopes,
            other.map_or(0, |r| r.layout_scopes.capacity()),
            &mut self.layout_scopes,
            &mut self.pending_layout_scopes,
            usage.layout_scopes,
        );
        Self::shrink_lane(
            &mut record.prepaint_children,
            other.map_or(0, |r| r.prepaint_children.capacity()),
            &mut self.prepaint_children,
            &mut self.pending_prepaint_children,
            usage.prepaint_children,
        );
        Self::shrink_lane(
            &mut record.paint_children,
            other.map_or(0, |r| r.paint_children.capacity()),
            &mut self.paint_children,
            &mut self.pending_paint_children,
            usage.paint_children,
        );
    }
}

/// What a record held before a transaction reused it, restored on rollback.
struct ReusedRecord {
    id: FrameRecordId,
    parent: FrameRecordId,
    last_used_frame: u64,
    painted: bool,
}

/// Snapshot of the current record's prepaint progress for [`super::Window::transact`] rollback.
pub(crate) struct FrameRecordsCheckpoint {
    record: FrameRecordId,
    hitboxes: usize,
    dispatch_nodes: usize,
    element_states: usize,
    prepaint_children: usize,
    tooltip_requests: usize,
    deferred_draws: usize,
    native_view_hitboxes: usize,
    timed_redraws: usize,
    allocated_in_tx: usize,
    reused_in_tx: usize,
    touched_states_in_tx: usize,
}

/// Cap on pooled non-root [`FrameRecord`]s retained for buffer capacity reuse across frames.
const MAX_RECORD_POOL: usize = 2048;
const RECORD_POOL_SWEEP_INTERVAL: u64 = 64;

/// All [`FrameRecord`]s alive for a window's persistent [`super::Frame`].
pub(crate) struct FrameRecords {
    records: CompactSlotMap<FrameRecordId, FrameRecord>,
    root_pool: Option<FrameRecord>,
    record_pool: Vec<FrameRecord>,
    root: FrameRecordId,
    current: FrameRecordId,
    open: SmallVec<[FrameRecordId; 16]>,
    open_layers: SmallVec<[(FrameRecordId, OpenLayer); 4]>,
    pub(crate) frame_generation: u64,
    tx_depth: u32,
    allocated_in_tx: Vec<FrameRecordId>,
    reused_in_tx: Vec<ReusedRecord>,
    touched_states_in_tx: Vec<(ElementStateId, FrameRecordId)>,
    sweep_stack: Vec<(FrameRecordId, bool)>,
    frame_peak_allocated_in_tx: usize,
    frame_peak_reused_in_tx: usize,
    frame_peak_touched_states_in_tx: usize,
    root_retention: RootRecordRetention,
    record_pool_retention: BufferRetention,
    sweep_stack_retention: BufferRetention,
    allocated_in_tx_retention: BufferRetention,
    reused_in_tx_retention: BufferRetention,
    touched_states_in_tx_retention: BufferRetention,
    taken_input_handler: Option<(FrameRecordId, usize)>,

    // Rare lanes stored sparsely so empty views pay zero bytes and absent lanes skip in O(1).
    // Items that must interleave with children store `after_child` = parent's child count
    // at insertion time.
    line_layouts: SparseMap<SmallVec<[RecordedLineLayouts; 1]>>,
    tooltip_requests: SparseMap<SmallVec<[(u32, TooltipRequest); 1]>>,
    deferred_draws: SparseMap<SmallVec<[(u32, DeferredDrawId); 1]>>,
    input_handlers: SparseMap<SmallVec<[(u32, CheckoutSlot<PlatformInputHandler>); 1]>>,
    cursor_styles: SparseMap<SmallVec<[(u32, CursorStyleRequest); 1]>>,
    tab_stops: SparseMap<SmallVec<[(u32, TabStopOperation); 2]>>,
    painted_images: SparseMap<SmallVec<[ImageTileKey; 2]>>,
    root_painted_images: Vec<ImageTileKey>,
    prev_root_painted_images: Vec<ImageTileKey>,
    root_painted_images_retention: BufferRetention,
    window_control_hitboxes: SparseMap<SmallVec<[(u32, (WindowControlArea, HitboxId)); 1]>>,
    native_view_hitboxes: SparseMap<SmallVec<[(u32, (NativeViewId, usize)); 1]>>,
    timed_redraws: SparseMap<SmallVec<[TimedRedraw; 1]>>,
    outer_groups: SparseMap<SmallVec<[OuterGroupBinding; 1]>>,
    drag_over_hover: SparseMap<DragOverHoverBindings>,
    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    debug_bounds: SparseMap<Vec<(String, Bounds<Pixels>)>>,
    sparse_retention: SparseMapRetention,
}

impl Default for FrameRecords {
    fn default() -> Self {
        let mut records = CompactSlotMap::new();
        let root = records.insert(FrameRecord::default());
        Self {
            records,
            root_pool: None,
            record_pool: Vec::new(),
            root,
            current: root,
            open: SmallVec::new(),
            open_layers: SmallVec::new(),
            frame_generation: 0,
            tx_depth: 0,
            allocated_in_tx: Vec::new(),
            reused_in_tx: Vec::new(),
            touched_states_in_tx: Vec::new(),
            sweep_stack: Vec::new(),
            frame_peak_allocated_in_tx: 0,
            frame_peak_reused_in_tx: 0,
            frame_peak_touched_states_in_tx: 0,
            root_retention: RootRecordRetention::default(),
            record_pool_retention: BufferRetention::default(),
            sweep_stack_retention: BufferRetention::default(),
            allocated_in_tx_retention: BufferRetention::default(),
            reused_in_tx_retention: BufferRetention::default(),
            touched_states_in_tx_retention: BufferRetention::default(),
            taken_input_handler: None,
            line_layouts: SparseMap::with_hasher(FxBuildHasher),
            tooltip_requests: SparseMap::with_hasher(FxBuildHasher),
            deferred_draws: SparseMap::with_hasher(FxBuildHasher),
            input_handlers: SparseMap::with_hasher(FxBuildHasher),
            cursor_styles: SparseMap::with_hasher(FxBuildHasher),
            tab_stops: SparseMap::with_hasher(FxBuildHasher),
            painted_images: SparseMap::with_hasher(FxBuildHasher),
            root_painted_images: Vec::new(),
            prev_root_painted_images: Vec::new(),
            root_painted_images_retention: BufferRetention::default(),
            window_control_hitboxes: SparseMap::with_hasher(FxBuildHasher),
            native_view_hitboxes: SparseMap::with_hasher(FxBuildHasher),
            timed_redraws: SparseMap::with_hasher(FxBuildHasher),
            outer_groups: SparseMap::with_hasher(FxBuildHasher),
            drag_over_hover: SparseMap::with_hasher(FxBuildHasher),
            #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
            debug_bounds: SparseMap::with_hasher(FxBuildHasher),
            sparse_retention: SparseMapRetention::default(),
        }
    }
}

impl FrameRecords {
    pub(crate) fn root(&self) -> FrameRecordId {
        self.root
    }

    #[inline]
    pub(crate) fn current_id(&self) -> FrameRecordId {
        self.current
    }

    #[inline]
    pub(crate) fn is_at_root(&self) -> bool {
        self.current == self.root
    }

    pub(crate) fn push_line_layouts(&mut self, id: FrameRecordId, range: Range<LineLayoutIndex>) {
        if !LineLayoutIndex::has_layouts(&range) || self.records.get(id).is_none() {
            return;
        }
        let generation = self.frame_generation;
        Self::sparse_entry(&mut self.line_layouts, id)
            .push(RecordedLineLayouts { generation, range });
    }

    /// Returns the lines of `id` that can be replayed from the previous frame.
    pub(crate) fn previous_line_layouts(
        &self,
        id: FrameRecordId,
    ) -> SmallVec<[Range<LineLayoutIndex>; 2]> {
        if self.line_layouts.is_empty() || self.records.get(id).is_none() {
            return SmallVec::new();
        }
        self.line_layouts
            .get(&id)
            .map_or_else(SmallVec::new, |entries| {
                entries
                    .iter()
                    .filter(|layouts| layouts.generation == self.frame_generation.wrapping_sub(1))
                    .map(|layouts| layouts.range.clone())
                    .collect()
            })
    }

    /// Updates the lines of `id` and its descendants after `from` was replayed as `to`, so
    /// that a descendant can still replay its own lines when `id` is drawn again.
    pub(crate) fn move_line_layouts(
        &mut self,
        id: FrameRecordId,
        from: &Range<LineLayoutIndex>,
        to: &Range<LineLayoutIndex>,
    ) {
        if self.line_layouts.is_empty() || self.records.get(id).is_none() {
            return;
        }
        if let Some(entries) = self.line_layouts.get_mut(&id) {
            for layouts in entries {
                if layouts.generation == self.frame_generation.wrapping_sub(1)
                    && let Some(range) = LineLayoutIndex::moved_range(&layouts.range, from, to)
                {
                    *layouts = RecordedLineLayouts {
                        generation: self.frame_generation,
                        range,
                    };
                }
            }
        }
        let mut child_ix = 0;
        while let Some(child) = self.paint_child(id, child_ix) {
            self.move_line_layouts(child.record, from, to);
            child_ix += 1;
        }
    }

    #[inline]
    pub(crate) fn depth(&self) -> usize {
        self.open.len()
    }

    #[inline]
    pub(crate) fn current(&mut self) -> &mut FrameRecord {
        &mut self.records[self.current]
    }

    pub(crate) fn get(&self, id: FrameRecordId) -> Option<&FrameRecord> {
        self.records.get(id)
    }

    /// Whether `id` is part of the frame being drawn, by itself or inside a reused record. Reuse
    /// marks only the outermost record, so this looks through the parents.
    pub(crate) fn is_used_this_frame(&self, id: FrameRecordId) -> bool {
        let mut current = self.records.get(id);
        while let Some(record) = current {
            if record.last_used_frame == self.frame_generation {
                return true;
            }
            if !record.painted {
                return false;
            }
            current = self.records.get(record.parent);
        }
        false
    }

    pub(crate) fn is_reusable(&self, id: FrameRecordId) -> bool {
        self.records.get(id).is_some_and(|record| record.painted)
    }

    pub(super) fn record_drag_over_hover(&mut self, hitbox: DragOverHoverBinding) {
        let bindings = Self::sparse_entry(&mut self.drag_over_hover, self.current);
        bindings.paint_generation = self.frame_generation;
        bindings.hitboxes.push(hitbox);
    }

    pub(super) fn record_hover_style(&mut self, style: HoverStyleBinding) {
        let bindings = Self::sparse_entry(&mut self.drag_over_hover, self.current);
        bindings.paint_generation = self.frame_generation;
        bindings.hover_styles.push(style);
    }

    pub(super) fn record_hover_listener(&mut self, listener: HoverListener) {
        let bindings = Self::sparse_entry(&mut self.drag_over_hover, self.current);
        bindings.paint_generation = self.frame_generation;
        bindings.hover_listeners.push(listener);
    }

    pub(super) fn reused_hover_bindings(&self) -> impl Iterator<Item = &DragOverHoverBindings> {
        self.drag_over_hover
            .values()
            .filter(|bindings| bindings.paint_generation != self.frame_generation)
    }

    pub(crate) fn bind_outer_group(
        &mut self,
        name: &SharedString,
        hitbox_id: HitboxId,
        push_depth: usize,
        was_containing_mouse: bool,
        was_hovered: bool,
    ) -> Rc<Cell<HitboxId>> {
        let ancestor_levels = (self.open.len() - push_depth) as u32;
        self.mark_ancestors_have_outer_groups(push_depth);
        let bindings = Self::sparse_entry(&mut self.outer_groups, self.current);
        if let Some(existing) = bindings
            .iter()
            .find(|b| b.name == *name && b.ancestor_levels == ancestor_levels)
            && let Some(hitbox) = &existing.hitbox
        {
            return hitbox.clone();
        }
        let hitbox = Rc::new(Cell::new(hitbox_id));
        bindings.push(OuterGroupBinding {
            name: name.clone(),
            hitbox: Some(hitbox.clone()),
            ancestor_levels,
            was_containing_mouse,
            was_hovered,
        });
        hitbox
    }

    pub(crate) fn record_missing_outer_group(&mut self, name: &SharedString) {
        if self.open.is_empty() {
            return;
        }
        self.mark_ancestors_have_outer_groups(0);
        let bindings = Self::sparse_entry(&mut self.outer_groups, self.current);
        if bindings
            .iter()
            .any(|b| b.name == *name && b.hitbox.is_none())
        {
            return;
        }
        bindings.push(OuterGroupBinding {
            name: name.clone(),
            hitbox: None,
            ancestor_levels: u32::MAX,
            was_containing_mouse: false,
            was_hovered: false,
        });
    }

    pub(crate) fn outer_groups_match(
        &self,
        id: FrameRecordId,
        cur_depth: u32,
        is_prev_hovered: &impl Fn(HitboxId) -> bool,
        lookup: &impl Fn(&SharedString) -> Option<(u32, bool)>,
    ) -> bool {
        self.outer_groups_match_at(id, cur_depth, 0, is_prev_hovered, lookup)
    }

    fn outer_groups_match_at(
        &self,
        id: FrameRecordId,
        cur_depth: u32,
        rel_depth: u32,
        is_prev_hovered: &impl Fn(HitboxId) -> bool,
        lookup: &impl Fn(&SharedString) -> Option<(u32, bool)>,
    ) -> bool {
        let Some(record) = self.records.get(id) else {
            return false;
        };
        if !record.has_outer_groups {
            return true;
        }
        if let Some(bindings) = self.outer_groups.get(&id) {
            for binding in bindings {
                if binding.ancestor_levels <= rel_depth {
                    continue;
                }
                if let Some(hitbox) = &binding.hitbox {
                    let expected_depth =
                        (cur_depth + 1 + rel_depth).checked_sub(binding.ancestor_levels);
                    if is_prev_hovered(hitbox.get()) != binding.was_hovered
                        || expected_depth.is_none_or(|depth| {
                            lookup(&binding.name) != Some((depth, binding.was_containing_mouse))
                        })
                    {
                        return false;
                    }
                } else if lookup(&binding.name).is_some() {
                    return false;
                }
            }
        }
        for child in &record.prepaint_children {
            if !self.outer_groups_match_at(
                child.record,
                cur_depth,
                rel_depth + 1,
                is_prev_hovered,
                lookup,
            ) {
                return false;
            }
        }
        true
    }

    pub(crate) fn rebind_outer_groups(
        &self,
        id: FrameRecordId,
        cur_depth: u32,
        rebind: &mut impl FnMut(&SharedString, Option<&Cell<HitboxId>>, bool, u32),
    ) {
        self.rebind_outer_groups_at(id, cur_depth, 0, rebind);
    }

    fn rebind_outer_groups_at(
        &self,
        id: FrameRecordId,
        cur_depth: u32,
        rel_depth: u32,
        rebind: &mut impl FnMut(&SharedString, Option<&Cell<HitboxId>>, bool, u32),
    ) {
        let Some(record) = self.records.get(id) else {
            return;
        };
        if !record.has_outer_groups {
            return;
        }
        if let Some(bindings) = self.outer_groups.get(&id) {
            for binding in bindings {
                if binding.ancestor_levels > rel_depth {
                    let provider_depth =
                        (cur_depth + 1 + rel_depth).saturating_sub(binding.ancestor_levels);
                    rebind(
                        &binding.name,
                        binding.hitbox.as_deref(),
                        binding.was_hovered,
                        provider_depth,
                    );
                }
            }
        }
        for child in &record.paint_children {
            self.rebind_outer_groups_at(child.record, cur_depth, rel_depth + 1, rebind);
        }
    }

    pub(crate) fn mark_ancestors_have_outer_groups(&mut self, push_depth: usize) {
        if self.open.len() > push_depth {
            if let Some(record) = self.records.get_mut(self.current) {
                record.has_outer_groups = true;
            }
            for &ancestor in &self.open[push_depth + 1..] {
                if let Some(record) = self.records.get_mut(ancestor) {
                    record.has_outer_groups = true;
                }
            }
        }
    }

    pub(crate) fn first_dispatch_node(&self, id: FrameRecordId) -> Option<DispatchNodeId> {
        let record = self.records.get(id)?;
        if let Some(&node) = record.dispatch_nodes.first() {
            return Some(node);
        }
        for child in &record.prepaint_children {
            if let Some(node) = self.first_dispatch_node(child.record) {
                return Some(node);
            }
        }
        None
    }

    /// Starts a new frame while keeping the previous frame's records alive in the
    /// [`CompactSlotMap`] so clean cached views can be reused in O(1). Returns the previous
    /// root to sweep at end-of-frame via [`Self::finish_frame`].
    pub(crate) fn begin_frame(&mut self) -> FrameRecordId {
        let prev_root = self.root;
        self.frame_generation = self.frame_generation.wrapping_add(1).max(1);
        // LIFO reuse can leave large buffers at the bottom of the pool indefinitely.
        if self
            .frame_generation
            .is_multiple_of(RECORD_POOL_SWEEP_INTERVAL)
        {
            self.record_pool.retain(|record| {
                self.frame_generation.wrapping_sub(record.last_used_frame)
                    <= RECORD_POOL_SWEEP_INTERVAL
            });
        }
        let mut root_record = self.root_pool.take().unwrap_or_default();
        root_record.parent = FrameRecordId::default();
        root_record.last_used_frame = self.frame_generation;
        root_record.painted = false;
        root_record.has_outer_groups = false;
        let new_root = self.records.insert(root_record);
        self.root = new_root;
        self.current = new_root;
        mem::swap(
            &mut self.prev_root_painted_images,
            &mut self.root_painted_images,
        );
        self.root_painted_images.clear();
        self.open.clear();
        self.open_layers.clear();
        self.tx_depth = 0;
        self.frame_peak_allocated_in_tx = self
            .frame_peak_allocated_in_tx
            .max(self.allocated_in_tx.len());
        self.frame_peak_reused_in_tx = self.frame_peak_reused_in_tx.max(self.reused_in_tx.len());
        self.frame_peak_touched_states_in_tx = self
            .frame_peak_touched_states_in_tx
            .max(self.touched_states_in_tx.len());
        self.allocated_in_tx.clear();
        self.reused_in_tx.clear();
        self.touched_states_in_tx.clear();
        prev_root
    }

    /// Sweeps `prev_root`, freeing every record that was not stamped with the current frame's
    /// generation, clearing stale paint output on reused-but-unpainted (hidden) subtrees,
    /// and stopping immediately at reused painted subtrees.
    pub(crate) fn finish_frame(&mut self, prev_root: FrameRecordId, freed: &mut FreedRecords) {
        if prev_root == self.root {
            return;
        }
        self.sweep_stack.clear();
        self.sweep_stack.push((prev_root, false));
        let mut peak_sweep_stack = self.sweep_stack.len();
        while let Some((id, hidden_paint_clear)) = self.sweep_stack.pop() {
            let Some(record) = self.records.get(id) else {
                continue;
            };
            let reused = record.last_used_frame == self.frame_generation;
            if reused && record.painted {
                continue;
            }
            if hidden_paint_clear || reused {
                self.clear_record_paint_output(id, freed);
            } else {
                self.remove_record_single(id, id == prev_root, freed, true);
            }
            peak_sweep_stack = peak_sweep_stack.max(self.sweep_stack.len());
        }
        freed.note_usage();
        shrink_vec(
            &mut self.sweep_stack,
            &mut self.sweep_stack_retention,
            peak_sweep_stack,
        );
        let record_pool_used = self.record_pool.len();
        shrink_vec(
            &mut self.record_pool,
            &mut self.record_pool_retention,
            record_pool_used,
        );
        if self.tx_depth == 0 {
            let allocated_used = mem::take(&mut self.frame_peak_allocated_in_tx);
            let reused_used = mem::take(&mut self.frame_peak_reused_in_tx);
            let touched_used = mem::take(&mut self.frame_peak_touched_states_in_tx);
            shrink_vec(
                &mut self.allocated_in_tx,
                &mut self.allocated_in_tx_retention,
                allocated_used,
            );
            shrink_vec(
                &mut self.reused_in_tx,
                &mut self.reused_in_tx_retention,
                reused_used,
            );
            shrink_vec(
                &mut self.touched_states_in_tx,
                &mut self.touched_states_in_tx_retention,
                touched_used,
            );
        }
        self.records.compact_after_frame();
        let prev_root_images_used = self.prev_root_painted_images.len();
        self.prev_root_painted_images.clear();
        shrink_vec(
            &mut self.prev_root_painted_images,
            &mut self.root_painted_images_retention,
            prev_root_images_used,
        );
        self.shrink_sparse_maps();
    }

    fn shrink_sparse_maps(&mut self) {
        shrink_sparse_map(
            &mut self.line_layouts,
            &mut self.sparse_retention.line_layouts,
        );
        shrink_sparse_map(
            &mut self.tooltip_requests,
            &mut self.sparse_retention.tooltip_requests,
        );
        shrink_sparse_map(
            &mut self.deferred_draws,
            &mut self.sparse_retention.deferred_draws,
        );
        shrink_sparse_map(
            &mut self.input_handlers,
            &mut self.sparse_retention.input_handlers,
        );
        shrink_sparse_map(
            &mut self.cursor_styles,
            &mut self.sparse_retention.cursor_styles,
        );
        shrink_sparse_map(&mut self.tab_stops, &mut self.sparse_retention.tab_stops);
        shrink_sparse_map(
            &mut self.painted_images,
            &mut self.sparse_retention.painted_images,
        );
        shrink_sparse_map(
            &mut self.window_control_hitboxes,
            &mut self.sparse_retention.window_control_hitboxes,
        );
        shrink_sparse_map(
            &mut self.native_view_hitboxes,
            &mut self.sparse_retention.native_view_hitboxes,
        );
        shrink_sparse_map(
            &mut self.timed_redraws,
            &mut self.sparse_retention.timed_redraws,
        );
        shrink_sparse_map(
            &mut self.outer_groups,
            &mut self.sparse_retention.outer_groups,
        );
        shrink_sparse_map(
            &mut self.drag_over_hover,
            &mut self.sparse_retention.drag_over_hover,
        );
        #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
        shrink_sparse_map(
            &mut self.debug_bounds,
            &mut self.sparse_retention.debug_bounds,
        );
    }

    fn clear_paint_sparse_lanes(&mut self, id: FrameRecordId) {
        if !self.input_handlers.is_empty() {
            self.input_handlers.remove(&id);
        }
        if !self.cursor_styles.is_empty() {
            self.cursor_styles.remove(&id);
        }
        if !self.tab_stops.is_empty() {
            self.tab_stops.remove(&id);
        }
        if id == self.root {
            self.root_painted_images.clear();
        }
        if !self.painted_images.is_empty() {
            self.painted_images.remove(&id);
        }
        if !self.window_control_hitboxes.is_empty() {
            self.window_control_hitboxes.remove(&id);
        }
        if !self.outer_groups.is_empty() {
            self.outer_groups.remove(&id);
        }
        if !self.drag_over_hover.is_empty() {
            self.drag_over_hover.remove(&id);
        }
        #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
        if !self.debug_bounds.is_empty() {
            self.debug_bounds.remove(&id);
        }
    }

    fn clear_record_paint_output(&mut self, id: FrameRecordId, freed: &mut FreedRecords) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        record.painted = false;
        record.has_outer_groups = false;
        record.mouse_listeners.clear();
        record.paint_operations.clear();
        record.painted_lines = None;
        freed
            .cleared_paint_dispatch_nodes
            .extend(record.dispatch_nodes.iter().copied());
        self.sweep_stack.extend(
            record
                .paint_children
                .drain(..)
                .map(|child| (child.record, true)),
        );
        self.clear_paint_sparse_lanes(id);
    }

    fn recycle(&mut self, mut record: FrameRecord, is_root: bool, usage: RecordUsage) {
        if !is_root && self.record_pool.len() >= MAX_RECORD_POOL {
            return;
        }
        record.hitboxes.clear();
        record.mouse_listeners.clear();
        record.paint_operations.clear();
        record.dispatch_nodes.clear();
        record.element_states.clear();
        record.layout_scopes.clear();
        record.prepaint_children.clear();
        record.paint_children.clear();
        record.painted_lines = None;
        record.painted = false;
        record.has_outer_groups = false;
        if is_root {
            let current_root = self.records.get(self.root);
            self.root_retention.shrink(&mut record, current_root, usage);
            self.root_pool = Some(record);
        } else {
            record.shrink_pooled_child(usage);
            self.record_pool.push(record);
        }
    }

    fn remove_record_single(
        &mut self,
        id: FrameRecordId,
        is_root: bool,
        freed: &mut FreedRecords,
        push_children: bool,
    ) {
        let Some(mut record) = self.records.remove(id) else {
            return;
        };
        let usage = record.usage();
        freed.dispatch_nodes.append(&mut record.dispatch_nodes);
        freed.element_states.append(&mut record.element_states);
        freed.layout_scopes.append(&mut record.layout_scopes);
        if !self.line_layouts.is_empty() {
            self.line_layouts.remove(&id);
        }
        if !self.deferred_draws.is_empty()
            && let Some(mut draws) = self.deferred_draws.remove(&id)
        {
            freed
                .deferred_draws
                .extend(draws.drain(..).map(|(_, dd)| dd));
        }
        if !self.tooltip_requests.is_empty() {
            self.tooltip_requests.remove(&id);
        }
        if !self.native_view_hitboxes.is_empty() {
            self.native_view_hitboxes.remove(&id);
        }
        if !self.timed_redraws.is_empty() {
            self.timed_redraws.remove(&id);
        }
        self.clear_paint_sparse_lanes(id);

        if push_children {
            self.sweep_stack.extend(
                record
                    .prepaint_children
                    .drain(..)
                    .map(|child| (child.record, false)),
            );
        }
        self.recycle(record, is_root, usage);
    }

    fn allocate(&mut self, parent: FrameRecordId) -> FrameRecordId {
        let mut record = self.record_pool.pop().unwrap_or_default();
        record.parent = parent;
        record.last_used_frame = self.frame_generation;
        record.painted = false;
        record.has_outer_groups = false;
        let id = self.records.insert(record);
        if self.tx_depth > 0 {
            self.allocated_in_tx.push(id);
        }
        id
    }

    #[inline]
    pub(crate) fn push_element_state(&mut self, id: ElementStateId, prev_owner: FrameRecordId) {
        self.records[self.current].element_states.push(id);
        if self.tx_depth > 0 {
            self.touched_states_in_tx.push((id, prev_owner));
        }
    }

    /// Allocates a new child record attached to the current record and makes it active
    /// until [`Self::end_record`].
    pub(crate) fn begin_prepaint(&mut self) -> FrameRecordId {
        let id = self.allocate(self.current);
        self.attach_prepaint_child(id);
        self.open.push(self.current);
        self.current = id;
        id
    }

    /// Allocates a standalone record (not yet attached to `current.prepaint_children`)
    /// for deferred draws, which are attached in priority order once all rounds finish.
    /// `deferred_in` is the record that deferred the draw.
    pub(crate) fn begin_standalone_prepaint(
        &mut self,
        deferred_in: FrameRecordId,
    ) -> FrameRecordId {
        let id = self.allocate(deferred_in);
        self.open.push(self.current);
        self.current = id;
        id
    }

    pub(crate) fn end_record(&mut self) {
        if let Some(parent) = self.open.pop() {
            self.current = parent;
        }
    }

    /// Attaches an existing record into `current.prepaint_children` and marks it live
    /// for this frame.
    pub(crate) fn reuse_prepaint(&mut self, id: FrameRecordId) {
        self.mark_used(id);
        self.take_from_parent(id);
        self.attach_prepaint_child(id);
    }

    /// Moves `id` into the current record. The records it was in can no longer be reused, or `id`
    /// would be in the frame twice.
    fn take_from_parent(&mut self, id: FrameRecordId) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        let mut ancestor = mem::replace(&mut record.parent, self.current);
        while let Some(record) = self.records.get_mut(ancestor)
            && record.painted
            && record.last_used_frame != self.frame_generation
        {
            if self.tx_depth > 0 {
                self.reused_in_tx.push(ReusedRecord {
                    id: ancestor,
                    parent: record.parent,
                    last_used_frame: record.last_used_frame,
                    painted: record.painted,
                });
            }
            record.painted = false;
            ancestor = record.parent;
        }
    }

    /// Marks a standalone record (such as a reused deferred draw) live for this frame
    /// without attaching it to `current.prepaint_children` yet.
    pub(crate) fn mark_used(&mut self, id: FrameRecordId) {
        if let Some(record) = self.records.get_mut(id) {
            let prev = record.last_used_frame;
            if prev != self.frame_generation {
                if self.tx_depth > 0 {
                    self.reused_in_tx.push(ReusedRecord {
                        id,
                        parent: record.parent,
                        last_used_frame: prev,
                        painted: record.painted,
                    });
                }
                record.last_used_frame = self.frame_generation;
                record.painted = false;
            }
        }
    }

    /// Attaches an already-prepared record to `current.prepaint_children` (used to
    /// attach deferred draw records to the root in priority order).
    pub(crate) fn attach_prepaint_child(&mut self, id: FrameRecordId) {
        let parent = self.current();
        let offset = parent.hitboxes.len() as u32;
        parent.prepaint_children.push(Child { record: id, offset });
    }

    /// Begins painting into `id` and inserts a child link and a paint operation
    /// for it into the current parent record.
    pub(crate) fn begin_paint(&mut self, id: FrameRecordId) {
        self.attach_paint_child(id, PaintChild::Still(id));
        self.open.push(self.current);
        self.current = id;
    }

    pub(super) fn begin_scroll_band(
        &mut self,
        down: ScaledPixels,
        top: ScaledPixels,
        bottom: ScaledPixels,
    ) {
        let id = self.begin_prepaint();
        self.end_record();
        self.attach_paint_child(id, PaintChild::Scrolled(id, down, top, bottom));
        self.open.push(self.current);
        self.current = id;
    }

    pub(super) fn repaint_canvas(&mut self, id: FrameRecordId) {
        self.open.push(self.current);
        self.current = id;
        let record = &mut self.records[id];
        record.paint_operations.clear();
        record.painted_lines = None;
        self.painted_images.remove(&id);
        self.cursor_styles.remove(&id);
    }

    /// Reuses an already-painted record in exact paint order without re-running paint.
    pub(crate) fn reuse_paint(&mut self, id: FrameRecordId) {
        self.attach_paint_child(id, PaintChild::Still(id));
    }

    fn attach_paint_child(&mut self, id: FrameRecordId, child: PaintChild) {
        if let Some(record) = self.records.get_mut(id) {
            record.painted = true;
        }
        let is_root = self.is_at_root();
        let current = self.current;
        let parent = &mut self.records[current];
        let offset = parent.mouse_listeners.len() as u32;
        parent.paint_children.push(Child { record: id, offset });
        // Root streams directly into Scene, so only non-root cached records buffer
        // child markers for later replay.
        if !is_root {
            if let Some((record_id, layer)) = self.open_layers.last_mut()
                && *record_id == current
            {
                layer.invalidate();
            }
            parent.paint_operations.push_child(child);
        }
    }

    // --- Recording helpers for sparse rare lanes ---

    #[inline]
    fn sparse_entry<T: Default>(map: &mut SparseMap<T>, id: FrameRecordId) -> &mut T {
        map.entry(id).or_default()
    }

    pub(crate) fn push_tooltip_request(&mut self, request: TooltipRequest) {
        let after = self.records[self.current].prepaint_children.len() as u32;
        Self::sparse_entry(&mut self.tooltip_requests, self.current).push((after, request));
    }

    pub(crate) fn push_deferred_draw(&mut self, draw_id: DeferredDrawId) {
        let after = self.records[self.current].prepaint_children.len() as u32;
        Self::sparse_entry(&mut self.deferred_draws, self.current).push((after, draw_id));
    }

    pub(crate) fn push_native_view_hitbox(
        &mut self,
        native_view_id: NativeViewId,
        hitbox_ix: usize,
    ) {
        let after = self.records[self.current].prepaint_children.len() as u32;
        Self::sparse_entry(&mut self.native_view_hitboxes, self.current)
            .push((after, (native_view_id, hitbox_ix)));
    }

    pub(crate) fn push_input_handler(&mut self, handler: PlatformInputHandler) {
        let after = self.records[self.current].paint_children.len() as u32;
        Self::sparse_entry(&mut self.input_handlers, self.current)
            .push((after, CheckoutSlot::Present(handler)));
    }

    pub(crate) fn push_cursor_style(&mut self, request: CursorStyleRequest) {
        let after = self.records[self.current].paint_children.len() as u32;
        Self::sparse_entry(&mut self.cursor_styles, self.current).push((after, request));
    }

    pub(super) fn push_tab_stop(&mut self, op: TabStopOperation) {
        let after = self.records[self.current].paint_children.len() as u32;
        Self::sparse_entry(&mut self.tab_stops, self.current).push((after, op));
    }

    #[inline]
    pub(super) fn push_painted_image(&mut self, key: ImageTileKey) {
        if self.current == self.root {
            if self.root_painted_images.last() != Some(&key) {
                self.root_painted_images.push(key);
            }
            return;
        }
        let images = Self::sparse_entry(&mut self.painted_images, self.current);
        if images.last() != Some(&key) {
            images.push(key);
        }
    }

    pub(crate) fn push_window_control_hitbox(&mut self, area: WindowControlArea, hitbox: HitboxId) {
        let after = self.records[self.current].paint_children.len() as u32;
        Self::sparse_entry(&mut self.window_control_hitboxes, self.current)
            .push((after, (area, hitbox)));
    }

    pub(crate) fn push_timed_redraw(&mut self, at: Instant, view: Option<EntityId>) {
        let redraws = Self::sparse_entry(&mut self.timed_redraws, self.current);
        if !redraws
            .iter()
            .any(|redraw| redraw.view == view && redraw.at <= at)
        {
            redraws.push(TimedRedraw { at, view });
        }
    }

    /// When the rendered frame first needs a redraw. Call this between frames, when no records of
    /// an earlier frame are left.
    pub(crate) fn next_timed_redraw(&self) -> Option<Instant> {
        self.timed_redraws
            .values()
            .flatten()
            .map(|redraw| redraw.at)
            .min()
    }

    /// Takes the redraws that are due by `now`, as the view to draw again or `None` for the whole
    /// window.
    pub(crate) fn take_due_redraws(&mut self, now: Instant) -> Vec<Option<EntityId>> {
        let mut due = Vec::new();
        self.timed_redraws.retain(|_, redraws| {
            redraws.retain(|redraw| {
                let is_due = redraw.at <= now;
                if is_due {
                    due.push(redraw.view);
                }
                !is_due
            });
            !redraws.is_empty()
        });
        due
    }

    #[inline]
    pub(crate) fn push_layout_scope(&mut self, scope: PathHash) {
        self.records[self.current].layout_scopes.push(scope);
    }

    pub(crate) fn extend_layout_scopes(&mut self, scopes: impl IntoIterator<Item = PathHash>) {
        self.records[self.current].layout_scopes.extend(scopes);
    }

    /// Returns the atlas tiles that the recorded sprites, including those of reused views, show.
    #[cfg(test)]
    pub(super) fn painted_tiles(&self) -> FxHashSet<(AtlasTextureId, TileId)> {
        let mut painted = FxHashSet::default();
        self.collect_painted_tiles(&mut painted);
        painted
    }

    pub(super) fn collect_painted_tiles(&self, painted: &mut FxHashSet<(AtlasTextureId, TileId)>) {
        painted.extend(
            self.records
                .values()
                .flat_map(|record| record.paint_operations.tiles())
                .map(|tile| (tile.texture_id, tile.tile_id)),
        );
    }

    pub(super) fn release_hidden_buffers(&mut self) {
        for record in self.records.values_mut() {
            let FrameRecord {
                hitboxes,
                mouse_listeners,
                paint_operations,
                dispatch_nodes,
                element_states,
                layout_scopes,
                prepaint_children,
                paint_children,
                painted_lines,
                parent: _,
                last_used_frame: _,
                painted,
                has_outer_groups,
                low_usage_frames,
            } = record;
            *hitboxes = Vec::new();
            *mouse_listeners = Vec::new();
            *paint_operations = PaintOperations::default();
            dispatch_nodes.shrink_to_fit();
            element_states.shrink_to_fit();
            *layout_scopes = Vec::new();
            prepaint_children.shrink_to_fit();
            *paint_children = Vec::new();
            *painted_lines = None;
            *painted = false;
            *has_outer_groups = false;
            *low_usage_frames = [0; 11];
        }
        self.root_pool = None;
        self.record_pool = Vec::new();
        self.sweep_stack = Vec::new();
        self.allocated_in_tx = Vec::new();
        self.reused_in_tx = Vec::new();
        self.touched_states_in_tx = Vec::new();
        self.frame_peak_allocated_in_tx = 0;
        self.frame_peak_reused_in_tx = 0;
        self.frame_peak_touched_states_in_tx = 0;
        self.root_retention = RootRecordRetention::default();
        self.record_pool_retention = BufferRetention::default();
        self.sweep_stack_retention = BufferRetention::default();
        self.allocated_in_tx_retention = BufferRetention::default();
        self.reused_in_tx_retention = BufferRetention::default();
        self.touched_states_in_tx_retention = BufferRetention::default();
        self.taken_input_handler = None;
        self.line_layouts = SparseMap::with_hasher(FxBuildHasher);
        self.tooltip_requests = SparseMap::with_hasher(FxBuildHasher);
        self.deferred_draws = SparseMap::with_hasher(FxBuildHasher);
        self.input_handlers = SparseMap::with_hasher(FxBuildHasher);
        self.cursor_styles = SparseMap::with_hasher(FxBuildHasher);
        self.tab_stops = SparseMap::with_hasher(FxBuildHasher);
        self.painted_images = SparseMap::with_hasher(FxBuildHasher);
        self.root_painted_images = Vec::new();
        self.prev_root_painted_images = Vec::new();
        self.root_painted_images_retention.reset();
        self.window_control_hitboxes = SparseMap::with_hasher(FxBuildHasher);
        self.native_view_hitboxes = SparseMap::with_hasher(FxBuildHasher);
        self.outer_groups = SparseMap::with_hasher(FxBuildHasher);
        self.drag_over_hover = SparseMap::with_hasher(FxBuildHasher);
        #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
        {
            self.debug_bounds = SparseMap::with_hasher(FxBuildHasher);
        }
        self.sparse_retention = SparseMapRetention::default();
        self.records.trim_excess_capacity();
    }

    pub(super) fn painted_image_keys(&self) -> impl Iterator<Item = &ImageTileKey> {
        self.root_painted_images
            .iter()
            .chain(self.prev_root_painted_images.iter())
            .chain(self.painted_images.values().flatten())
    }

    pub(super) fn contains_painted_image(&self, key: ImageTileKey) -> bool {
        self.root_painted_images.contains(&key)
            || self.prev_root_painted_images.contains(&key)
            || self
                .painted_images
                .values()
                .any(|images| images.contains(&key))
    }

    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    pub(crate) fn push_debug_bounds(&mut self, selector: String, bounds: Bounds<Pixels>) {
        Self::sparse_entry(&mut self.debug_bounds, self.current).push((selector, bounds));
    }

    /// Lets `id` copy lines of text from `last`, which the same view recorded before.
    pub(super) fn repeat_lines_of(&mut self, last: FrameRecordId, id: FrameRecordId) {
        let last_lines = self
            .records
            .get(last)
            .and_then(|last| last.painted_lines.as_deref());
        let lines = PaintedLines::new(last, last_lines);
        self.records[id].painted_lines = Some(Box::new(lines));
    }

    pub(super) fn last_and_current(&mut self) -> Option<(&FrameRecord, &mut FrameRecord)> {
        let last = self.current().painted_lines.as_ref()?.last;
        self.records.get_pair(last, self.current)
    }

    /// Notes that the open layer has another one inside.
    pub(super) fn nest_layer(&mut self) {
        if let Some((record_id, outer)) = self.open_layers.last_mut()
            && *record_id == self.current
        {
            outer.invalidate();
        }
    }

    pub(crate) fn push_layer(&mut self) {
        self.nest_layer();
        let current = self.current;
        let layer = self.records[current].paint_operations.push_layer();
        self.open_layers.push((current, layer));
    }

    pub(crate) fn pop_layer(&mut self) {
        let current = self.current;
        let layer = self.open_layers.pop().and_then(|(record_id, layer)| {
            debug_assert_eq!(record_id, current);
            (record_id == current).then_some(layer)
        });
        self.records[current].paint_operations.pop_layer(layer);
    }

    #[inline]
    pub(crate) fn insert_primitive(&mut self, primitive: impl Into<Primitive>) -> bool {
        let primitive = primitive.into();
        let clipped_bounds = primitive.clipped_bounds();
        if clipped_bounds.is_empty() {
            return false;
        }
        let current = self.current;
        if let Some((record_id, layer)) = self.open_layers.last_mut()
            && *record_id == current
        {
            layer.record_primitive(&primitive, clipped_bounds);
        }
        self.records[current]
            .paint_operations
            .push_primitive(primitive);
        true
    }

    /// Records sprites into the current record and layer, which stay the same until it is dropped.
    #[inline]
    pub(crate) fn record_sprites<S: GlyphSprite>(&mut self) -> SpriteRecorder<'_, S, PaintChild> {
        let current = self.current;
        let layer = self
            .open_layers
            .last_mut()
            .filter(|(record_id, _)| *record_id == current)
            .map(|(_, layer)| layer);
        SpriteRecorder::new(&mut self.records[current].paint_operations, layer)
    }

    pub(crate) fn insert_animated_sprite(
        &mut self,
        sprite: MonochromeSprite,
        animation: SpriteAnimation,
    ) {
        let current = self.current;
        if let Some((record_id, layer)) = self.open_layers.last_mut()
            && *record_id == current
        {
            layer.invalidate();
        }
        self.records[current]
            .paint_operations
            .push_animated_sprite(sprite, animation);
    }

    // --- Transaction checkpoint & rollback ---

    pub(crate) fn checkpoint(&mut self) -> FrameRecordsCheckpoint {
        self.tx_depth += 1;
        let record_id = self.current;
        let record = &self.records[record_id];
        FrameRecordsCheckpoint {
            record: record_id,
            hitboxes: record.hitboxes.len(),
            dispatch_nodes: record.dispatch_nodes.len(),
            element_states: record.element_states.len(),
            prepaint_children: record.prepaint_children.len(),
            tooltip_requests: self.tooltip_requests.get(&record_id).map_or(0, |v| v.len()),
            deferred_draws: self.deferred_draws.get(&record_id).map_or(0, |v| v.len()),
            native_view_hitboxes: self
                .native_view_hitboxes
                .get(&record_id)
                .map_or(0, |v| v.len()),
            timed_redraws: self.timed_redraws.get(&record_id).map_or(0, |v| v.len()),
            allocated_in_tx: self.allocated_in_tx.len(),
            reused_in_tx: self.reused_in_tx.len(),
            touched_states_in_tx: self.touched_states_in_tx.len(),
        }
    }

    pub(crate) fn commit_checkpoint(&mut self) {
        self.tx_depth = self.tx_depth.saturating_sub(1);
        if self.tx_depth == 0 {
            self.frame_peak_allocated_in_tx = self
                .frame_peak_allocated_in_tx
                .max(self.allocated_in_tx.len());
            self.frame_peak_reused_in_tx =
                self.frame_peak_reused_in_tx.max(self.reused_in_tx.len());
            self.frame_peak_touched_states_in_tx = self
                .frame_peak_touched_states_in_tx
                .max(self.touched_states_in_tx.len());
            self.allocated_in_tx.clear();
            self.reused_in_tx.clear();
            self.touched_states_in_tx.clear();
        }
    }

    /// Rolls back prepaint state to `checkpoint`: frees only newly allocated child records
    /// (returning all of their [`FreedRecords`]) and restores `last_used_frame` on any reused
    /// cached views without destroying them.
    pub(crate) fn rollback_checkpoint(
        &mut self,
        checkpoint: FrameRecordsCheckpoint,
    ) -> FreedRecords {
        self.frame_peak_allocated_in_tx = self
            .frame_peak_allocated_in_tx
            .max(self.allocated_in_tx.len());
        self.frame_peak_reused_in_tx = self.frame_peak_reused_in_tx.max(self.reused_in_tx.len());
        self.frame_peak_touched_states_in_tx = self
            .frame_peak_touched_states_in_tx
            .max(self.touched_states_in_tx.len());
        self.tx_depth = self.tx_depth.saturating_sub(1);
        let record_id = checkpoint.record;
        let mut freed = FreedRecords::default();
        if let Some(record) = self.records.get_mut(record_id) {
            record.hitboxes.truncate(checkpoint.hitboxes);
            freed
                .dispatch_nodes
                .extend(record.dispatch_nodes.drain(checkpoint.dispatch_nodes..));
            freed
                .element_states
                .extend(record.element_states.drain(checkpoint.element_states..));
            record
                .prepaint_children
                .truncate(checkpoint.prepaint_children);
        }
        if let Some(tooltips) = self.tooltip_requests.get_mut(&record_id) {
            tooltips.truncate(checkpoint.tooltip_requests);
            if tooltips.is_empty() {
                self.tooltip_requests.remove(&record_id);
            }
        }
        if let Some(draws) = self.deferred_draws.get_mut(&record_id) {
            freed
                .deferred_draws
                .extend(draws.drain(checkpoint.deferred_draws..).map(|(_, dd)| dd));
            if draws.is_empty() {
                self.deferred_draws.remove(&record_id);
            }
        }
        if let Some(natives) = self.native_view_hitboxes.get_mut(&record_id) {
            natives.truncate(checkpoint.native_view_hitboxes);
            if natives.is_empty() {
                self.native_view_hitboxes.remove(&record_id);
            }
        }
        if let Some(redraws) = self.timed_redraws.get_mut(&record_id) {
            redraws.truncate(checkpoint.timed_redraws);
            if redraws.is_empty() {
                self.timed_redraws.remove(&record_id);
            }
        }

        // Restore `parent`, `last_used_frame` and `painted` on any cached records reused during the
        // aborted attempt so they remain intact for a retry, and get swept at end-of-frame
        // if never re-attached.
        for ReusedRecord {
            id,
            parent,
            last_used_frame,
            painted,
        } in self.reused_in_tx.drain(checkpoint.reused_in_tx..).rev()
        {
            if let Some(record) = self.records.get_mut(id) {
                record.parent = parent;
                record.last_used_frame = last_used_frame;
                record.painted = painted;
            }
        }

        freed.rolled_back_element_states.extend(
            self.touched_states_in_tx
                .drain(checkpoint.touched_states_in_tx..),
        );

        // Free only records freshly allocated during the aborted transaction without recursing
        // into `prepaint_children`: any newly allocated descendant is already in `allocated_in_tx`,
        // while any reused descendant belongs to `reused_in_tx` and must remain intact.
        let newly_allocated: SmallVec<[FrameRecordId; 8]> = self
            .allocated_in_tx
            .drain(checkpoint.allocated_in_tx..)
            .collect();
        for new_id in newly_allocated {
            self.remove_record_single(new_id, false, &mut freed, false);
        }

        if self.tx_depth == 0 {
            self.allocated_in_tx.clear();
            self.reused_in_tx.clear();
            self.touched_states_in_tx.clear();
        }
        freed
    }

    // --- Flattening & tree queries ---

    /// Streams `id`'s recorded paint operations (and nested cached children) into `scene`.
    pub(crate) fn flatten_record(&self, id: FrameRecordId, scene: &mut Scene) {
        let Some(record) = self.records.get(id) else {
            return;
        };
        scene.replay_operations(&record.paint_operations, &mut |scene, child| match child {
            PaintChild::Still(id) => self.flatten_record(id, scene),
            PaintChild::Scrolled(id, down, top, bottom) => {
                if let Some(record) = self.records.get(id) {
                    scene.replay_scrolled(&record.paint_operations, down, top, bottom);
                }
            }
        });
    }

    /// Visits every hitbox under `self.root` from last inserted (topmost) to first.
    pub(crate) fn hitboxes_rev<'a>(
        &'a self,
        mut visit: impl FnMut(&'a RecordedHitbox) -> ControlFlow<()>,
    ) {
        let _ = self.walk_hitboxes_rev(self.root, &mut visit);
    }

    fn walk_hitboxes_rev<'a>(
        &'a self,
        id: FrameRecordId,
        visit: &mut impl FnMut(&'a RecordedHitbox) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let Some(record) = self.records.get(id) else {
            return ControlFlow::Continue(());
        };
        let mut end = record.hitboxes.len();
        for child in record.prepaint_children.iter().rev() {
            let start = (child.offset as usize).min(end);
            for hitbox in record.hitboxes[start..end].iter().rev() {
                visit(hitbox)?;
            }
            self.walk_hitboxes_rev(child.record, visit)?;
            end = start;
        }
        for hitbox in record.hitboxes[..end].iter().rev() {
            visit(hitbox)?;
        }
        ControlFlow::Continue(())
    }

    /// Visits interleaved sparse entries (tagged with `after_child`) in forward tree order.
    fn walk_sparse_fwd<'a, T: 'a, A: smallvec::Array<Item = (u32, T)> + 'a>(
        &'a self,
        id: FrameRecordId,
        children: fn(&FrameRecord) -> &[Child],
        map: &'a SparseMap<SmallVec<A>>,
        visit: &mut impl FnMut(FrameRecordId, &'a T),
    ) {
        let Some(record) = self.records.get(id) else {
            return;
        };
        let entries = map.get(&id).map(SmallVec::as_slice).unwrap_or(&[]);
        let mut entry_ix = 0;
        for (child_ix, child) in children(record).iter().enumerate() {
            while let Some((after, item)) = entries.get(entry_ix)
                && (*after as usize) <= child_ix
            {
                visit(id, item);
                entry_ix += 1;
            }
            self.walk_sparse_fwd(child.record, children, map, visit);
        }
        for (_, item) in &entries[entry_ix..] {
            visit(id, item);
        }
    }

    /// Visits non-interleaved sparse paint-phase lanes in forward paint-tree order.
    fn walk_paint_sparse<'a, C: 'a>(
        &'a self,
        id: FrameRecordId,
        map: &'a SparseMap<C>,
        visit: &mut impl FnMut(&'a C),
    ) {
        let Some(record) = self.records.get(id) else {
            return;
        };
        if let Some(entries) = map.get(&id) {
            visit(entries);
        }
        for child in &record.paint_children {
            self.walk_paint_sparse(child.record, map, visit);
        }
    }

    /// Visits interleaved sparse entries (tagged with `after_child`) in reverse order (topmost first).
    fn walk_sparse_rev<'a, T: 'a, A: smallvec::Array<Item = (u32, T)> + 'a>(
        &'a self,
        id: FrameRecordId,
        children: fn(&FrameRecord) -> &[Child],
        map: &'a SparseMap<SmallVec<A>>,
        visit: &mut impl FnMut(FrameRecordId, usize, &'a T) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let Some(record) = self.records.get(id) else {
            return ControlFlow::Continue(());
        };
        let entries = map.get(&id).map(SmallVec::as_slice).unwrap_or(&[]);
        let mut entry_end = entries.len();
        for (child_ix, child) in children(record).iter().enumerate().rev() {
            while entry_end > 0 && (entries[entry_end - 1].0 as usize) > child_ix {
                entry_end -= 1;
                visit(id, entry_end, &entries[entry_end].1)?;
            }
            self.walk_sparse_rev(child.record, children, map, visit)?;
        }
        for (ix, (_, item)) in entries[..entry_end].iter().enumerate().rev() {
            visit(id, ix, item)?;
        }
        ControlFlow::Continue(())
    }

    pub(super) fn deferred_groups_match(
        &self,
        id: FrameRecordId,
        mut matches: impl FnMut(DeferredDrawId) -> bool,
    ) -> bool {
        if self.outer_groups.is_empty() || self.deferred_draws.is_empty() {
            return true;
        }
        self.walk_sparse_rev(
            id,
            |record| &record.prepaint_children,
            &self.deferred_draws,
            &mut |_, _, draw| {
                if matches(*draw) {
                    ControlFlow::Continue(())
                } else {
                    ControlFlow::Break(())
                }
            },
        )
        .is_continue()
    }

    pub(crate) fn deferred_draws_in(&self, id: FrameRecordId, out: &mut Vec<DeferredDrawId>) {
        if self.deferred_draws.is_empty() {
            return;
        }
        self.walk_sparse_fwd(
            id,
            |r| &r.prepaint_children,
            &self.deferred_draws,
            &mut |_, dd_id| out.push(*dd_id),
        );
    }

    pub(crate) fn tooltip_requests_rev(&self) -> SmallVec<[TooltipRequest; 2]> {
        let mut requests = SmallVec::new();
        if self.tooltip_requests.is_empty() {
            return requests;
        }
        let _ = self.walk_sparse_rev(
            self.root,
            |r| &r.prepaint_children,
            &self.tooltip_requests,
            &mut |_, _, req| {
                requests.push(req.clone());
                ControlFlow::Continue(())
            },
        );
        requests
    }

    pub(crate) fn cursor_styles_rev(
        &self,
        mut visit: impl FnMut(&CursorStyleRequest) -> ControlFlow<()>,
    ) {
        if self.cursor_styles.is_empty() {
            return;
        }
        let _ = self.walk_sparse_rev(
            self.root,
            |r| &r.paint_children,
            &self.cursor_styles,
            &mut |_, _, req| visit(req),
        );
    }

    /// Takes the last painted input handler so it can be installed on the platform window,
    /// remembering its generational location so [`Self::restore_input_handler`] can return it.
    pub(crate) fn take_input_handler(&mut self) -> Option<CheckoutSlot<PlatformInputHandler>> {
        if self.input_handlers.is_empty() {
            self.taken_input_handler = None;
            return None;
        }
        let mut found = None;
        let _ = self.walk_sparse_rev(
            self.root,
            |r| &r.paint_children,
            &self.input_handlers,
            &mut |id, ix, slot| {
                if slot.is_present() || self.taken_input_handler == Some((id, ix)) {
                    found = Some((id, ix));
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        self.taken_input_handler = found;
        let (record_id, ix) = found?;
        let slot = &mut self.input_handlers.get_mut(&record_id)?.get_mut(ix)?.1;
        Some(mem::replace(slot, CheckoutSlot::CheckedOut))
    }

    /// Returns a previously taken input handler back to its owning record if that record
    /// is still alive. If the record was freed, the stale handler is dropped.
    pub(crate) fn restore_input_handler(&mut self, handler: PlatformInputHandler) {
        let Some((record_id, ix)) = self.taken_input_handler.take() else {
            return;
        };
        if let Some((_, slot)) = self
            .input_handlers
            .get_mut(&record_id)
            .and_then(|entries| entries.get_mut(ix))
        {
            slot.restore(handler);
        }
    }

    /// Replays all tab stop operations under `self.root` into `tab_stops` in exact paint order.
    pub(super) fn replay_tab_stops(&self, tab_stops: &mut TabStopMap) {
        tab_stops.clear();
        if self.tab_stops.is_empty() {
            return;
        }
        self.walk_sparse_fwd(
            self.root,
            |r| &r.paint_children,
            &self.tab_stops,
            &mut |_, op| tab_stops.apply(op),
        );
    }

    pub(super) fn collect_painted_images(&self, out: &mut Vec<ImageTileKey>) {
        out.clear();
        out.extend_from_slice(&self.root_painted_images);
        if !self.painted_images.is_empty() {
            self.walk_paint_sparse(self.root, &self.painted_images, &mut |images| {
                out.extend_from_slice(images);
            });
        }
    }

    pub(crate) fn collect_window_control_hitboxes(
        &self,
        out: &mut Vec<(WindowControlArea, HitboxId)>,
    ) {
        out.clear();
        if !self.window_control_hitboxes.is_empty() {
            self.walk_sparse_fwd(
                self.root,
                |r| &r.paint_children,
                &self.window_control_hitboxes,
                &mut |_, &entry| out.push(entry),
            );
        }
    }

    #[cfg(any(feature = "inspector", debug_assertions))]
    pub(crate) fn find_hitbox(&self, id: HitboxId) -> Option<Hitbox> {
        self.find_recorded_hitbox(id)
            .map(RecordedHitbox::public_hitbox)
    }

    pub(super) fn find_recorded_hitbox(&self, id: HitboxId) -> Option<RecordedHitbox> {
        let mut found = None;
        self.hitboxes_rev(|hitbox| {
            if hitbox.id == id {
                found = Some(*hitbox);
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        found
    }

    /// Marks the first visible occurrence of each native view in prepaint order as
    /// `BlockMouse` and duplicates as `Normal`.
    pub(crate) fn prepare_native_view_hitboxes(&mut self) {
        if self.native_view_hitboxes.is_empty() {
            return;
        }
        let mut ordered = SmallVec::<[(FrameRecordId, NativeViewId, usize); 4]>::new();
        self.walk_sparse_fwd(
            self.root,
            |r| &r.prepaint_children,
            &self.native_view_hitboxes,
            &mut |record_id, &(native_id, hitbox_ix)| {
                ordered.push((record_id, native_id, hitbox_ix))
            },
        );
        let mut seen = FxHashSet::default();
        for (record_id, native_id, hitbox_ix) in ordered {
            if let Some(hitbox) = self
                .records
                .get_mut(record_id)
                .and_then(|record| record.hitboxes.get_mut(hitbox_ix))
            {
                hitbox.behavior = if seen.insert(native_id) {
                    crate::HitboxBehavior::BlockMouse
                } else {
                    crate::HitboxBehavior::Normal
                };
            }
        }
    }

    pub(crate) fn has_native_view_hitboxes(&self) -> bool {
        !self.native_view_hitboxes.is_empty()
    }

    /// Syncs native-view hitbox blocking with the native views that survived scene finishing.
    /// Returns whether any hitbox behavior changed.
    pub(crate) fn reconcile_native_view_hitboxes(&mut self, kept: &FxHashSet<HitboxId>) -> bool {
        if self.native_view_hitboxes.is_empty() {
            return false;
        }
        let mut ordered = SmallVec::<[(FrameRecordId, usize); 4]>::new();
        self.walk_sparse_fwd(
            self.root,
            |r| &r.prepaint_children,
            &self.native_view_hitboxes,
            &mut |record_id, &(_, hitbox_ix)| ordered.push((record_id, hitbox_ix)),
        );
        let mut changed = false;
        for (record_id, hitbox_ix) in ordered {
            if let Some(hitbox) = self
                .records
                .get_mut(record_id)
                .and_then(|record| record.hitboxes.get_mut(hitbox_ix))
            {
                let behavior = if kept.contains(&hitbox.id) {
                    crate::HitboxBehavior::BlockMouse
                } else {
                    crate::HitboxBehavior::Normal
                };
                changed |= hitbox.behavior != behavior;
                hitbox.behavior = behavior;
            }
        }
        changed
    }

    #[cfg(any(test, all(debug_assertions, feature = "test-support")))]
    pub(crate) fn collect_debug_bounds(
        &self,
        out: &mut gpui_util::collections::FxHashMap<String, Bounds<Pixels>>,
    ) {
        out.clear();
        if !self.debug_bounds.is_empty() {
            self.walk_paint_sparse(self.root, &self.debug_bounds, &mut |entries| {
                for (selector, bounds) in entries {
                    out.insert(selector.clone(), *bounds);
                }
            });
        }
    }

    /// Takes the mouse listeners of `id` and its paint child count so listeners can run with
    /// mutable access to [`super::Window`], then put back via [`Self::restore_mouse_listeners`].
    pub(crate) fn take_mouse_listeners(
        &mut self,
        id: FrameRecordId,
    ) -> Option<(Vec<AnyMouseListener>, usize)> {
        let record = self.records.get_mut(id)?;
        let child_count = record.paint_children.len();
        Some((mem::take(&mut record.mouse_listeners), child_count))
    }

    pub(crate) fn paint_child(&self, id: FrameRecordId, index: usize) -> Option<Child> {
        self.records.get(id)?.paint_children.get(index).copied()
    }

    pub(crate) fn restore_mouse_listeners(
        &mut self,
        id: FrameRecordId,
        listeners: Vec<AnyMouseListener>,
    ) {
        if let Some(record) = self.records.get_mut(id) {
            record.mouse_listeners = listeners;
        }
    }

    #[cfg(test)]
    pub(crate) fn live_dispatch_nodes(&self) -> Vec<DispatchNodeId> {
        let mut out = Vec::new();
        self.collect_live_dispatch_nodes(self.root, &mut out);
        out
    }

    #[cfg(test)]
    fn collect_live_dispatch_nodes(&self, id: FrameRecordId, out: &mut Vec<DispatchNodeId>) {
        let Some(record) = self.records.get(id) else {
            return;
        };
        out.extend_from_slice(&record.dispatch_nodes);
        for child in &record.prepaint_children {
            self.collect_live_dispatch_nodes(child.record, out);
        }
    }

    #[cfg(test)]
    pub(crate) fn hitboxes(&self) -> Vec<Hitbox> {
        let mut hitboxes = Vec::new();
        self.hitboxes_rev(|hitbox| {
            hitboxes.push(hitbox.public_hitbox());
            ControlFlow::Continue(())
        });
        hitboxes.reverse();
        hitboxes
    }

    #[cfg(test)]
    pub(crate) fn count_mouse_listeners(&self) -> usize {
        self.count_record_mouse_listeners(self.root)
    }

    #[cfg(test)]
    fn count_record_mouse_listeners(&self, id: FrameRecordId) -> usize {
        let Some(record) = self.records.get(id) else {
            return 0;
        };
        let mut count = record.mouse_listeners.len();
        for child in &record.paint_children {
            count += self.count_record_mouse_listeners(child.record);
        }
        count
    }

    #[cfg(test)]
    pub(crate) fn tooltip_presence_in_order(&self) -> Vec<bool> {
        let mut out = Vec::new();
        if self.tooltip_requests.is_empty() {
            return out;
        }
        self.walk_sparse_fwd(
            self.root,
            |r| &r.prepaint_children,
            &self.tooltip_requests,
            &mut |_, _| out.push(true),
        );
        out
    }

    #[cfg(test)]
    pub(crate) fn input_handler_presence_in_order(&self) -> Vec<bool> {
        let mut out = Vec::new();
        if self.input_handlers.is_empty() {
            return out;
        }
        let _ = self.walk_sparse_rev(
            self.root,
            |r| &r.paint_children,
            &self.input_handlers,
            &mut |_, _, slot| {
                out.push(slot.is_present());
                ControlFlow::Continue(())
            },
        );
        out.reverse();
        out
    }

    #[cfg(test)]
    pub(crate) fn cursor_styles_in_order(&self) -> Vec<CursorStyleRequest> {
        let mut out = Vec::new();
        self.cursor_styles_rev(|req| {
            out.push(req.clone());
            ControlFlow::Continue(())
        });
        out.reverse();
        out
    }

    #[cfg(test)]
    pub(crate) fn memory_stats(&self) -> FrameRecordsMemoryStats {
        let mut hitboxes_capacity = 0;
        let mut mouse_listeners_capacity = 0;
        let mut layout_scopes_capacity = 0;
        let mut paint_children_capacity = 0;
        for record in self.records.values() {
            hitboxes_capacity += record.hitboxes.capacity();
            mouse_listeners_capacity += record.mouse_listeners.capacity();
            layout_scopes_capacity += record.layout_scopes.capacity();
            paint_children_capacity += record.paint_children.capacity();
        }
        FrameRecordsMemoryStats {
            records_len: self.records.len(),
            records_capacity: self.records.capacity(),
            free_indices_capacity: self.records.free_indices_capacity(),
            hitboxes_capacity,
            mouse_listeners_capacity,
            layout_scopes_capacity,
            paint_children_capacity,
            sparse_transient_entries: self.line_layouts.len()
                + self.tooltip_requests.len()
                + self.deferred_draws.len()
                + self.input_handlers.len()
                + self.cursor_styles.len()
                + self.tab_stops.len()
                + self.painted_images.len()
                + self.window_control_hitboxes.len()
                + self.native_view_hitboxes.len()
                + self.timed_redraws.len()
                + self.outer_groups.len()
                + self.drag_over_hover.len(),
            sparse_transient_capacity: self.line_layouts.capacity()
                + self.tooltip_requests.capacity()
                + self.deferred_draws.capacity()
                + self.input_handlers.capacity()
                + self.cursor_styles.capacity()
                + self.tab_stops.capacity()
                + self.painted_images.capacity()
                + self.window_control_hitboxes.capacity()
                + self.native_view_hitboxes.capacity()
                + self.timed_redraws.capacity()
                + self.outer_groups.capacity()
                + self.drag_over_hover.capacity(),
            pool_len: self.record_pool.len() + usize::from(self.root_pool.is_some()),
        }
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameRecordsMemoryStats {
    pub(crate) records_len: usize,
    pub(crate) records_capacity: usize,
    pub(crate) free_indices_capacity: usize,
    pub(crate) hitboxes_capacity: usize,
    pub(crate) mouse_listeners_capacity: usize,
    pub(crate) layout_scopes_capacity: usize,
    pub(crate) paint_children_capacity: usize,
    pub(crate) sparse_transient_entries: usize,
    pub(crate) sparse_transient_capacity: usize,
    pub(crate) pool_len: usize,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_retention::MAX_IDLE_BUFFER_BYTES;
    use crate::{
        AtlasTextureId, AtlasTextureKind, AtlasTile, ContentMask, Quad, ScaledPixels,
        SpriteAnimationId, SubpixelSprite, TileId, TimedTransformation, TransformationMatrix,
        Underline, hsla, point, px, size,
    };
    use rand::{Rng as _, SeedableRng as _, rngs::StdRng};
    use std::time::Duration;

    #[test]
    fn rollback_preserves_reused_child_inside_newly_allocated_parent() {
        let mut records = FrameRecords::default();

        // Frame 1: root -> old_parent -> reused_child.
        let prev_root = records.begin_frame();
        let old_parent = records.begin_prepaint();
        let reused_child = records.begin_prepaint();
        records.end_record();
        records.end_record();
        records.begin_paint(old_parent);
        records.begin_paint(reused_child);
        records.end_record();
        records.end_record();
        let mut freed = FreedRecords::default();
        records.finish_frame(prev_root, &mut freed);
        assert!(records.is_reusable(reused_child));

        // Frame 2: inside a transaction, allocate a fresh mid record that reuses `reused_child`,
        // then roll back. `new_mid` must be freed while `reused_child` stays alive and reusable.
        let prev_root = records.begin_frame();
        let checkpoint = records.checkpoint();
        let new_mid = records.begin_prepaint();
        records.reuse_prepaint(reused_child);
        records.end_record();
        assert!(!records.is_reusable(old_parent));

        let _rolled_back = records.rollback_checkpoint(checkpoint);
        assert!(records.get(new_mid).is_none());
        assert!(records.is_reusable(reused_child));
        assert!(records.is_reusable(old_parent));

        // Re-attaching `reused_child` on the retry keeps it alive and reusable past `finish_frame`.
        records.reuse_prepaint(reused_child);
        records.reuse_paint(reused_child);
        freed.clear();
        records.finish_frame(prev_root, &mut freed);
        assert!(records.is_reusable(reused_child));

        // Frame 3: inside another transaction, reuse `reused_child` and roll back WITHOUT
        // re-attaching on retry. Its rewound `last_used_frame` must allow `finish_frame` to sweep it.
        let prev_root = records.begin_frame();
        let checkpoint = records.checkpoint();
        records.reuse_prepaint(reused_child);
        let _rolled_back = records.rollback_checkpoint(checkpoint);
        assert!(records.is_reusable(reused_child));

        freed.clear();
        records.finish_frame(prev_root, &mut freed);
        assert!(records.get(reused_child).is_none());
    }

    /// Paints random primitives, layers and nested records into both a record and a scene.
    fn paint_randomly(
        rng: &mut StdRng,
        depth: usize,
        records: &mut FrameRecords,
        scene: &mut Scene,
    ) {
        let square = |x: f32, y: f32| Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(y)),
            size: size(ScaledPixels(10.), ScaledPixels(10.)),
        };
        // Some primitives lie outside the mask and are culled.
        let content_mask = ContentMask {
            bounds: Bounds {
                origin: point(ScaledPixels(0.), ScaledPixels(0.)),
                size: size(ScaledPixels(90.), ScaledPixels(90.)),
            },
        };
        for _ in 0..rng.random_range(0..12) {
            let bounds = square(
                rng.random_range(0..12) as f32 * 8.,
                rng.random_range(0..12) as f32 * 8.,
            );
            let color = hsla(rng.random_range(0. ..1.), 1., 0.5, 1.);
            let tile = AtlasTile {
                texture_id: AtlasTextureId {
                    index: rng.random_range(0..2),
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(rng.random_range(0..1_000)),
                padding: 0,
                bounds: Bounds::default(),
            };
            let monochrome_sprite = MonochromeSprite {
                order: 0,
                animation: SpriteAnimationId::NONE,
                tile,
                bounds,
                content_mask,
                color,
                transformation: TransformationMatrix::unit(),
            };
            let primitive = match rng.random_range(0..12) {
                0..=2 => monochrome_sprite.into(),
                3..=5 => SubpixelSprite {
                    order: 0,
                    pad: 0,
                    tile,
                    bounds,
                    content_mask,
                    color,
                    transformation: TransformationMatrix::unit(),
                }
                .into(),
                6 => Quad {
                    bounds,
                    content_mask,
                    background: color.into(),
                    ..Default::default()
                }
                .into(),
                7 => Underline {
                    order: 0,
                    wave_thickness: ScaledPixels(1.),
                    bounds,
                    content_mask,
                    color,
                    thickness: ScaledPixels(1.),
                    wavy: false.into(),
                }
                .into(),
                8 => {
                    let animation = SpriteAnimation::new(
                        TimedTransformation::new(Duration::from_secs(1)),
                        point(px(0.), px(0.)),
                        1.,
                    );
                    records.insert_animated_sprite(monochrome_sprite, animation);
                    scene.insert_animated_sprite(monochrome_sprite, animation);
                    continue;
                }
                9 | 10 if depth < 4 => {
                    records.push_layer();
                    scene.push_layer();
                    paint_randomly(rng, depth + 1, records, scene);
                    records.pop_layer();
                    scene.pop_layer();
                    continue;
                }
                11 if depth < 4 => {
                    let child = records.begin_prepaint();
                    records.end_record();
                    records.begin_paint(child);
                    paint_randomly(rng, depth + 1, records, scene);
                    records.end_record();
                    continue;
                }
                _ => continue,
            };
            let primitive: Primitive = primitive;
            records.insert_primitive(primitive.clone());
            scene.insert_primitive(primitive);
        }
    }

    #[test]
    fn a_replayed_record_matches_painting_into_the_scene() {
        for seed in 0..500 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut records = FrameRecords::default();
            // Later rounds paint into recycled records.
            for _ in 0..3 {
                let prev = records.begin_frame();
                let record = records.begin_prepaint();
                records.end_record();
                let mut painted = Scene::default();
                records.begin_paint(record);
                paint_randomly(&mut rng, 0, &mut records, &mut painted);
                records.end_record();
                records.finish_frame(prev, &mut FreedRecords::default());
                painted.finish();

                let tiles = records.painted_tiles();
                let sprite_tiles = painted
                    .monochrome_sprites
                    .iter()
                    .map(|sprite| sprite.tile)
                    .chain(painted.subpixel_sprites.iter().map(|sprite| sprite.tile));
                for tile in sprite_tiles {
                    assert!(
                        tiles.contains(&(tile.texture_id, tile.tile_id)),
                        "seed {seed}"
                    );
                }

                for _ in 0..2 {
                    let mut replayed = Scene::default();
                    records.flatten_record(record, &mut replayed);
                    replayed.finish();
                    assert_eq!(replayed.quads, painted.quads, "seed {seed}");
                    assert_eq!(replayed.underlines, painted.underlines, "seed {seed}");
                    assert_eq!(
                        replayed.monochrome_sprites, painted.monochrome_sprites,
                        "seed {seed}"
                    );
                    assert_eq!(
                        replayed.subpixel_sprites, painted.subpixel_sprites,
                        "seed {seed}"
                    );
                }
            }
        }
    }

    #[test]
    fn idle_records_release_paint_buffers() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let prev = records.begin_frame();
        for _ in 0..64 {
            let child = records.begin_prepaint();
            records.end_record();
            records.begin_paint(child);
            for _ in 0..128 {
                records.push_layer();
                records.pop_layer();
            }
            records.end_record();
        }
        records.finish_frame(prev, &mut freed);

        let pooled_slots = |records: &FrameRecords| {
            records
                .record_pool
                .iter()
                .map(|record| record.paint_operations.capacity())
                .sum::<usize>()
        };
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        assert_eq!(pooled_slots(&records), 64 * 256);

        for _ in 0..128 {
            let prev = records.begin_frame();
            records.finish_frame(prev, &mut freed);
        }
        assert_eq!(pooled_slots(&records), 0);
    }

    #[test]
    fn flat_layer_replay_applies_composite_clipping_and_culling() {
        use crate::{ContentMask, Quad, point, px, size};

        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(16.), px(12.))).scale(1.);
        let mut records = FrameRecords::default();
        let child = records.begin_prepaint();
        records.end_record();
        records.begin_paint(child);
        records.push_layer();
        records.insert_primitive(Quad {
            bounds,
            content_mask: ContentMask { bounds },
            background: crate::red().into(),
            ..Quad::default()
        });
        records.pop_layer();
        records.end_record();

        let mut scene = Scene::default();
        scene.set_composite_recording(true);
        let viewport = Bounds::new(point(px(4.), px(2.)), size(px(8.), px(6.))).scale(1.);
        scene.set_viewport(viewport);
        records.flatten_record(child, &mut scene);
        scene.finish();
        assert_eq!(scene.quads[0].content_mask.bounds, viewport);
        assert_eq!(scene.composite_groups()[0].visible_bounds, viewport);

        scene.clear();
        scene.push_composite_group();
        scene.set_open_layer_opacity(0.);
        records.flatten_record(child, &mut scene);
        scene.pop_composite_group();
        scene.finish();
        assert!(scene.quads.is_empty());
        assert_eq!(scene.culled_primitives(), 1);
    }

    #[test]
    fn replaying_a_cached_layer_clips_an_effect_to_its_group() {
        use crate::{ContentMask, PaintCustom, point, px, size};

        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(16.), px(12.))).scale(1.);
        let clip = Bounds::new(point(px(0.), px(0.)), size(px(10.), px(12.))).scale(1.);
        let mut records = FrameRecords::default();
        let child = records.begin_prepaint();
        records.end_record();
        records.begin_paint(child);
        records.push_layer();
        records.insert_primitive(PaintCustom::backdrop_effect(
            std::rc::Rc::new(crate::test_effects::inversion([0., 0., 16., 12.], [64, 64])),
            ContentMask { bounds: clip },
        ));
        records.pop_layer();
        records.end_record();

        let mut scene = Scene::default();
        scene.set_composite_recording(true);
        let viewport = Bounds::new(point(px(4.), px(2.)), size(px(8.), px(6.))).scale(1.);
        scene.set_viewport(viewport);
        // Twice, as each frame replays what was recorded once.
        for _ in 0..2 {
            scene.clear();
            scene.set_viewport(viewport);
            records.flatten_record(child, &mut scene);
            scene.finish();
            let custom = scene.customs.first().expect("the effect");
            assert_eq!(custom.content_mask.bounds, bounds);
            let visible = clip.intersect(&viewport);
            assert_eq!(custom.effect().expect("an effect").clip.bounds, visible);
            assert_eq!(scene.composite_groups()[0].visible_bounds, visible);
        }
    }

    #[test]
    fn hiding_parent_preserves_child_painted_elsewhere() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let prev = records.begin_frame();
        let parent = records.begin_prepaint();
        let child = records.begin_prepaint();
        records.end_record();
        let hidden_child = records.begin_prepaint();
        records.end_record();
        records.end_record();

        records.begin_paint(parent);
        for id in [child, hidden_child] {
            records.begin_paint(id);
            records.push_layer();
            records.pop_layer();
            records
                .current()
                .mouse_listeners
                .push(AnyMouseListener::Window(Box::new(|_, _, _, _| {})));
            records.push_tab_stop(TabStopOperation::Cover);
            records.end_record();
        }
        records.end_record();
        records.finish_frame(prev, &mut freed);

        freed.clear();
        let prev = records.begin_frame();
        records.reuse_prepaint(parent);
        records.reuse_prepaint(child);
        records.reuse_paint(child);
        records.finish_frame(prev, &mut freed);

        let visible = records.get(child).unwrap();
        assert!(visible.painted);
        assert_eq!(visible.paint_operations.operations.len(), 2);
        assert_eq!(visible.mouse_listeners.len(), 1);
        assert_eq!(records.tab_stops[&child].len(), 1);

        let hidden = records.get(hidden_child).unwrap();
        assert!(!hidden.painted);
        assert!(hidden.paint_operations.operations.is_empty());
        assert!(hidden.mouse_listeners.is_empty());
        assert!(!records.tab_stops.contains_key(&hidden_child));
    }

    #[test]
    fn finish_frame_sweeps_deep_tree_iteratively() {
        let mut records = FrameRecords::default();
        let prev_root = records.begin_frame();
        const DEPTH: usize = 2_000;
        let mut ids = Vec::with_capacity(DEPTH);
        for _ in 0..DEPTH {
            ids.push(records.begin_prepaint());
        }
        for _ in 0..DEPTH {
            records.end_record();
        }
        let mut freed = FreedRecords::default();
        records.finish_frame(prev_root, &mut freed);

        // Next frame reuses nothing: all 2,000 nested records are swept cleanly.
        let prev_root = records.begin_frame();
        freed.clear();
        records.finish_frame(prev_root, &mut freed);
        for id in ids {
            assert!(records.get(id).is_none());
        }
    }

    #[test]
    fn root_record_buffers_shrink_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        let run_root_frame =
            |records: &mut FrameRecords, freed: &mut FreedRecords, count: usize| {
                freed.clear();
                let prev = records.begin_frame();
                let root = records.current();
                for index in 0..count {
                    root.layout_scopes.push(PathHash::EMPTY.mix_depth(index));
                    root.hitboxes.push(RecordedHitbox {
                        id: HitboxId::placeholder(),
                        bounds: crate::Bounds::default(),
                        clip: crate::Bounds::default().into(),
                        behavior: crate::HitboxBehavior::Normal,
                    });
                }
                records.finish_frame(prev, freed);
            };

        // 1-frame spike grows root A while alternating root B stays small.
        run_root_frame(&mut records, &mut freed, 3_000);
        run_root_frame(&mut records, &mut freed, 4);

        let root_capacities = |records: &FrameRecords| {
            let active = &records.records[records.root];
            let pooled = records.root_pool.as_ref().unwrap();
            (
                active.hitboxes.capacity().max(pooled.hitboxes.capacity()),
                active
                    .layout_scopes
                    .capacity()
                    .max(pooled.layout_scopes.capacity()),
            )
        };
        let (peak_hitboxes, peak_scopes) = root_capacities(&records);
        assert!(peak_hitboxes >= 3_000);
        assert!(peak_scopes >= 3_000);

        // 20 low frames followed by a recovery frame must reset the streak.
        for _ in 0..20 {
            run_root_frame(&mut records, &mut freed, 4);
        }
        assert_eq!(root_capacities(&records), (peak_hitboxes, peak_scopes));

        run_root_frame(&mut records, &mut freed, peak_hitboxes / 2);
        assert_eq!(root_capacities(&records), (peak_hitboxes, peak_scopes));

        // Frame 1 after recovery recycles the recovery root (high usage); then
        // SHRINK_FRAMES - 1 low recycles keep capacity intact.
        run_root_frame(&mut records, &mut freed, 4);
        for _ in 0..(SHRINK_FRAMES - 1) {
            run_root_frame(&mut records, &mut freed, 4);
        }
        assert_eq!(root_capacities(&records), (peak_hitboxes, peak_scopes));

        // Two more low frames shrink both alternating root records.
        run_root_frame(&mut records, &mut freed, 4);
        run_root_frame(&mut records, &mut freed, 4);
        let (shrunk_hitboxes, shrunk_scopes) = root_capacities(&records);
        assert!(
            shrunk_hitboxes < peak_hitboxes / 4,
            "expected root hitboxes capacity < {}, got {shrunk_hitboxes}",
            peak_hitboxes / 4
        );
        assert!(
            shrunk_scopes < peak_scopes / 4,
            "expected root layout_scopes capacity < {}, got {shrunk_scopes}",
            peak_scopes / 4
        );
    }

    #[test]
    fn actively_reused_child_record_shrinks_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        // Frame 1: child spikes every vector of paint_operations well above 16 KiB.
        let prev = records.begin_frame();
        let child = records.begin_prepaint();
        records.end_record();
        records.begin_paint(child);
        for _ in 0..512 {
            records.push_layer();
            records.pop_layer();
        }
        let bounds = Bounds {
            origin: point(ScaledPixels(0.), ScaledPixels(0.)),
            size: size(ScaledPixels(10.), ScaledPixels(10.)),
        };
        let tile = AtlasTile {
            texture_id: AtlasTextureId {
                index: 0,
                kind: AtlasTextureKind::Monochrome,
            },
            tile_id: TileId(0),
            padding: 0,
            bounds: Bounds::default(),
        };
        for _ in 0..2_048 {
            records.insert_primitive(MonochromeSprite {
                order: 0,
                animation: SpriteAnimationId::NONE,
                tile,
                bounds,
                content_mask: ContentMask { bounds },
                color: hsla(0., 0., 0., 1.),
                transformation: TransformationMatrix::unit(),
            });
        }
        for _ in 0..2_048 {
            records.insert_primitive(SubpixelSprite {
                order: 0,
                pad: 0,
                tile,
                bounds,
                content_mask: ContentMask { bounds },
                color: hsla(0., 0., 0., 1.),
                transformation: TransformationMatrix::unit(),
            });
        }
        records.end_record();
        records.finish_frame(prev, &mut freed);

        // Frame 2: drop that child into `record_pool`.
        freed.clear();
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        let peak_cap = records.record_pool[0].paint_operations.capacity();
        assert!(peak_cap >= 1_024);

        // Reuse the same hot pooled record on every single frame (so idle sweep never
        // drops it) with only 2 paint operations per frame.
        let run_small_child = |records: &mut FrameRecords, freed: &mut FreedRecords| {
            freed.clear();
            let prev = records.begin_frame();
            let child = records.begin_prepaint();
            records.end_record();
            records.begin_paint(child);
            records.push_layer();
            records.pop_layer();
            records.end_record();
            records.finish_frame(prev, freed);
        };

        // Two child records alternate between active and `record_pool` across frames,
        // so the spiked record is recycled on every even call (still staying fresh
        // against the 64-frame idle sweep).
        let max_child_paint_cap = |records: &FrameRecords| {
            records
                .record_pool
                .iter()
                .chain(
                    records
                        .records
                        .iter()
                        .filter(|&(id, _)| id != records.root)
                        .map(|(_, record)| record),
                )
                .map(|record| record.paint_operations.capacity())
                .max()
                .unwrap_or(0)
        };

        for _ in 0..(2 * (SHRINK_FRAMES - 1) + 1) {
            run_small_child(&mut records, &mut freed);
        }
        assert_eq!(max_child_paint_cap(&records), peak_cap);

        // Next recycle crosses the 64th low-usage recycle and shrinks the hot child.
        run_small_child(&mut records, &mut freed);
        let shrunk_cap = max_child_paint_cap(&records);
        assert!(
            shrunk_cap < peak_cap / 4,
            "expected active child paint_operations capacity < {}, got {shrunk_cap}",
            peak_cap / 4
        );
    }

    #[test]
    fn record_pool_sweep_stack_and_freed_records_shrink_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        // Build a deep tree of 2,500 nested children with layout scopes.
        let prev = records.begin_frame();
        for index in 0..2_500usize {
            records.begin_prepaint();
            records.push_layout_scope(PathHash::EMPTY.mix_depth(index));
        }
        for _ in 0..2_500 {
            records.end_record();
        }
        records.finish_frame(prev, &mut freed);

        // Next frame drops all 2,500 records, growing record_pool, sweep_stack, and freed.
        freed.clear();
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        let peak_pool_cap = records.record_pool.capacity();
        let peak_freed_scopes_cap = freed.layout_scopes.capacity();
        assert!(peak_pool_cap >= MAX_RECORD_POOL);
        assert!(peak_freed_scopes_cap >= 2_500);

        // Simulate Window::sweep_freed_records draining a lane before `freed.clear()`.
        freed.layout_scopes.drain(..);
        freed.clear();
        assert_eq!(freed.layout_scopes.capacity(), peak_freed_scopes_cap);

        // Advance past idle record pool eviction (128 frames) + shrink window (64 frames).
        for _ in 0..(RECORD_POOL_SWEEP_INTERVAL as usize * 3 + SHRINK_FRAMES as usize) {
            freed.clear();
            let prev = records.begin_frame();
            records.finish_frame(prev, &mut freed);
        }
        assert!(
            records.record_pool.capacity() < peak_pool_cap / 4,
            "expected record_pool capacity < {}, got {}",
            peak_pool_cap / 4,
            records.record_pool.capacity()
        );
        assert!(
            freed.layout_scopes.capacity() < peak_freed_scopes_cap / 4,
            "expected freed.layout_scopes capacity < {}, got {}",
            peak_freed_scopes_cap / 4,
            freed.layout_scopes.capacity()
        );
    }

    #[test]
    fn freed_records_keeps_capacity_when_drained_after_heavy_usage() {
        let mut freed = FreedRecords::default();
        for index in 0..3_000usize {
            freed.layout_scopes.push(PathHash::EMPTY.mix_depth(index));
        }
        let peak_cap = freed.layout_scopes.capacity();
        assert!(peak_cap >= 3_000);

        for _ in 0..(SHRINK_FRAMES + 5) {
            freed.layout_scopes.clear();
            for index in 0..(peak_cap / 2) {
                freed.layout_scopes.push(PathHash::EMPTY.mix_depth(index));
            }
            freed.note_usage();
            // Even if callers drain before clear, `note_usage()` keeps the streak reset.
            freed.layout_scopes.drain(..);
            freed.clear();
        }
        assert_eq!(freed.layout_scopes.capacity(), peak_cap);
    }

    #[test]
    fn sparse_maps_shrink_after_sustained_low_usage_and_preserve_live_entries() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let count = 2_000usize;

        let prev = records.begin_frame();
        let mut kept = None;
        for index in 0..count {
            let child = records.begin_prepaint();
            records.end_record();
            records.begin_paint(child);
            records.push_window_control_hitbox(WindowControlArea::Drag, HitboxId::placeholder());
            records
                .drag_over_hover
                .insert(child, DragOverHoverBindings::default());
            if index > 0 {
                records.push_debug_bounds(format!("node-{index}"), Bounds::default());
            }
            records.end_record();
            if index == 0 {
                kept = Some(child);
            }
        }
        records.finish_frame(prev, &mut freed);

        let kept = kept.expect("kept child");
        let peak_wc_cap = records.window_control_hitboxes.capacity();
        let peak_drag_cap = records.drag_over_hover.capacity();
        let peak_dbg_cap = records.debug_bounds.capacity();
        assert!(peak_wc_cap >= count);
        assert!(peak_drag_cap >= count);
        assert!(peak_dbg_cap >= count - 1);

        // Drop every sparse child except `kept` (leaving `debug_bounds` empty and
        // `window_control_hitboxes` with one live entry).
        let step_kept = |records: &mut FrameRecords, freed: &mut FreedRecords| {
            freed.clear();
            let prev = records.begin_frame();
            records.reuse_prepaint(kept);
            records.reuse_paint(kept);
            records.finish_frame(prev, freed);
        };
        for _ in 0..SHRINK_FRAMES - 1 {
            step_kept(&mut records, &mut freed);
        }
        assert_eq!(records.window_control_hitboxes.capacity(), peak_wc_cap);
        assert_eq!(records.drag_over_hover.capacity(), peak_drag_cap);
        assert_eq!(records.debug_bounds.capacity(), peak_dbg_cap);
        assert!(records.window_control_hitboxes.contains_key(&kept));
        assert!(records.debug_bounds.is_empty());

        // Frame 64 crosses the hysteresis window and rebuilds both sparse maps smaller.
        step_kept(&mut records, &mut freed);
        assert!(records.drag_over_hover.capacity() < peak_drag_cap / 4);
        assert_eq!(records.drag_over_hover.len(), 1);
        assert!(records.drag_over_hover.contains_key(&kept));
        assert!(
            records.window_control_hitboxes.capacity() < peak_wc_cap / 4,
            "expected window_control_hitboxes capacity < {}, got {}",
            peak_wc_cap / 4,
            records.window_control_hitboxes.capacity()
        );
        assert_eq!(records.debug_bounds.capacity(), 0);
        assert_eq!(
            records
                .window_control_hitboxes
                .get(&kept)
                .map(|items| items.len()),
            Some(1)
        );
        assert!(records.debug_bounds.is_empty());
    }

    #[test]
    fn sparse_maps_keep_capacity_under_sustained_load() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let count = 1_200usize;

        let prev = records.begin_frame();
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            let child = records.begin_prepaint();
            records.end_record();
            records.begin_paint(child);
            records.push_window_control_hitbox(WindowControlArea::Drag, HitboxId::placeholder());
            records.end_record();
            children.push(child);
        }
        records.finish_frame(prev, &mut freed);

        let peak_cap = records.window_control_hitboxes.capacity();
        // Keep more than one quarter of peak capacity alive every frame.
        let keep = peak_cap / 4 + 1;
        assert!(keep <= children.len());
        for _ in 0..(SHRINK_FRAMES + 5) {
            freed.clear();
            let prev = records.begin_frame();
            for &child in &children[..keep] {
                records.reuse_prepaint(child);
                records.reuse_paint(child);
            }
            records.finish_frame(prev, &mut freed);
        }
        assert_eq!(records.window_control_hitboxes.capacity(), peak_cap);
    }

    #[test]
    fn has_native_view_hitboxes_tracks_live_entries() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        assert!(!records.has_native_view_hitboxes());

        let prev = records.begin_frame();
        records.begin_prepaint();
        records.push_native_view_hitbox(NativeViewId::FIRST, 0);
        records.end_record();
        records.finish_frame(prev, &mut freed);
        assert!(records.has_native_view_hitboxes());

        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        assert!(!records.has_native_view_hitboxes());
    }

    #[test]
    fn pooled_child_shrinks_idle_lane_while_another_lane_stays_busy() {
        let mut record = FrameRecord::default();
        let hitbox_cap = (MAX_IDLE_BUFFER_BYTES / size_of::<RecordedHitbox>()) * 2;
        let child_cap = (MAX_IDLE_BUFFER_BYTES / size_of::<Child>()) * 2;
        record.hitboxes.reserve_exact(hitbox_cap);
        record.paint_children.reserve_exact(child_cap);
        let initial_hitbox_cap = record.hitboxes.capacity();
        let initial_child_cap = record.paint_children.capacity();
        let busy_children = initial_child_cap / 2;

        let usage = RecordUsage {
            hitboxes: 0,
            mouse_listeners: 0,
            paint_operations: 0,
            primitives: 0,
            monochrome_sprites: 0,
            subpixel_sprites: 0,
            dispatch_nodes: 0,
            element_states: 0,
            layout_scopes: 0,
            prepaint_children: 0,
            paint_children: busy_children,
        };
        for _ in 0..SHRINK_FRAMES - 1 {
            record.shrink_pooled_child(usage);
            assert_eq!(record.hitboxes.capacity(), initial_hitbox_cap);
            assert_eq!(record.paint_children.capacity(), initial_child_cap);
        }
        record.shrink_pooled_child(usage);
        assert_eq!(record.hitboxes.capacity(), 0);
        assert_eq!(record.paint_children.capacity(), initial_child_cap);
    }

    #[test]
    fn pooled_child_shrinks_lanes_below_root_idle_floor() {
        let mut record = FrameRecord::default();
        let sprite_size = size_of::<crate::MonochromeSprite>();
        let cap = (MAX_IDLE_POOLED_RECORD_BYTES * 3) / sprite_size;
        record
            .paint_operations
            .monochrome_sprites
            .reserve_exact(cap);
        let initial_cap = record.paint_operations.monochrome_sprites.capacity();
        assert!(initial_cap * sprite_size > MAX_IDLE_POOLED_RECORD_BYTES);
        assert!(initial_cap * sprite_size < MAX_IDLE_BUFFER_BYTES);

        let usage = RecordUsage {
            hitboxes: 0,
            mouse_listeners: 0,
            paint_operations: 0,
            primitives: 0,
            monochrome_sprites: 0,
            subpixel_sprites: 0,
            dispatch_nodes: 0,
            element_states: 0,
            layout_scopes: 0,
            prepaint_children: 0,
            paint_children: 0,
        };
        for _ in 0..SHRINK_FRAMES - 1 {
            record.shrink_pooled_child(usage);
            assert_eq!(
                record.paint_operations.monochrome_sprites.capacity(),
                initial_cap
            );
        }
        record.shrink_pooled_child(usage);
        assert_eq!(record.paint_operations.monochrome_sprites.capacity(), 0);
    }

    #[test]
    fn frame_record_stays_compact_and_skips_empty_line_layouts() {
        assert!(
            size_of::<FrameRecord>() <= 304,
            "FrameRecord grew to {} bytes",
            size_of::<FrameRecord>()
        );

        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        let prev = records.begin_frame();
        let child = records.begin_prepaint();
        records.end_record();
        // Equal start/end and mismatched font generation must not allocate a sparse entry.
        records.push_line_layouts(
            child,
            LineLayoutIndex::for_test(1, 2, 0)..LineLayoutIndex::for_test(1, 2, 0),
        );
        records.push_line_layouts(
            child,
            LineLayoutIndex::for_test(1, 0, 0)..LineLayoutIndex::for_test(2, 3, 0),
        );
        assert!(records.line_layouts.is_empty());

        let recorded_range = LineLayoutIndex::for_test(1, 2, 0)..LineLayoutIndex::for_test(1, 5, 0);
        records.push_line_layouts(child, recorded_range.clone());
        assert_eq!(records.line_layouts.len(), 1);
        records.finish_frame(prev, &mut freed);

        // Next frame replays the previous range and moves it to the new generation.
        let prev = records.begin_frame();
        records.reuse_prepaint(child);
        records.reuse_paint(child);
        let previous = records.previous_line_layouts(child);
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0].start.lines_index(), 2);
        assert_eq!(previous[0].end.lines_index(), 5);
        let to = LineLayoutIndex::for_test(1, 10, 0)..LineLayoutIndex::for_test(1, 13, 0);
        records.move_line_layouts(child, &recorded_range, &to);
        records.finish_frame(prev, &mut freed);

        // Following frame sees the moved range, then dropping the child removes its entry.
        let prev = records.begin_frame();
        let moved = records.previous_line_layouts(child);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].start.lines_index(), 10);
        assert_eq!(moved[0].end.lines_index(), 13);
        records.finish_frame(prev, &mut freed);
        assert!(records.line_layouts.is_empty());
    }

    #[test]
    fn frame_records_slot_storage_shrinks_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let count = 2_000usize;

        let prev = records.begin_frame();
        let mut dropped_ids = Vec::with_capacity(2);
        for index in 0..count {
            let child = records.begin_prepaint();
            records.end_record();
            if index == count - 1 || index == count - 2 {
                dropped_ids.push(child);
            }
        }
        records.finish_frame(prev, &mut freed);

        let peak_cap = records.records.capacity();
        assert!(peak_cap >= count);

        for _ in 0..SHRINK_FRAMES - 1 {
            freed.clear();
            let prev = records.begin_frame();
            records.finish_frame(prev, &mut freed);
        }
        assert_eq!(records.records.capacity(), peak_cap);

        freed.clear();
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        assert!(
            records.records.capacity() < peak_cap / 4,
            "expected records capacity < {}, got {}",
            peak_cap / 4,
            records.records.capacity()
        );

        // Allocating new records after tail truncation must not revive stale IDs.
        let prev = records.begin_frame();
        for _ in 0..16 {
            let _ = records.begin_prepaint();
            records.end_record();
        }
        records.finish_frame(prev, &mut freed);
        for stale in dropped_ids {
            assert!(records.get(stale).is_none());
        }
    }

    #[test]
    fn line_layouts_sparse_map_shrinks_after_sustained_low_usage() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();
        let count = 2_000usize;

        let prev = records.begin_frame();
        let mut kept = None;
        for index in 0..count {
            let child = records.begin_prepaint();
            records.end_record();
            records.push_line_layouts(
                child,
                LineLayoutIndex::for_test(1, index, 0)..LineLayoutIndex::for_test(1, index + 1, 0),
            );
            if index == 0 {
                kept = Some(child);
            }
        }
        records.finish_frame(prev, &mut freed);

        let kept = kept.expect("kept child");
        let peak_cap = records.line_layouts.capacity();
        assert!(peak_cap >= count);

        let step_kept = |records: &mut FrameRecords, freed: &mut FreedRecords| {
            freed.clear();
            let prev = records.begin_frame();
            records.reuse_prepaint(kept);
            records.reuse_paint(kept);
            records.finish_frame(prev, freed);
        };
        for _ in 0..SHRINK_FRAMES - 1 {
            step_kept(&mut records, &mut freed);
        }
        assert_eq!(records.line_layouts.capacity(), peak_cap);

        step_kept(&mut records, &mut freed);
        assert!(
            records.line_layouts.capacity() < peak_cap / 4,
            "expected line_layouts capacity < {}, got {}",
            peak_cap / 4,
            records.line_layouts.capacity()
        );
        assert_eq!(records.line_layouts.len(), 1);
        assert!(records.line_layouts.contains_key(&kept));
    }

    #[test]
    fn release_hidden_buffers_drops_transient_lanes_while_preserving_sweep_graph() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        let prev = records.begin_frame();
        for _ in 0..512 {
            let _ = records.begin_prepaint();
            records.end_record();
        }
        records.finish_frame(prev, &mut freed);
        freed.clear();
        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        freed.clear();

        let prev = records.begin_frame();
        let child = records.begin_prepaint();
        let state_id = ElementStateId {
            index: 7,
            generation: 1,
        };
        let mut dispatch_tree = crate::key_dispatch::DispatchTree::new(
            std::rc::Rc::new(std::cell::RefCell::new(crate::Keymap::default())),
            std::rc::Rc::new(crate::action::ActionRegistry::default()),
        );
        let root_dispatch = dispatch_tree.push_node();
        let child_dispatch = dispatch_tree.push_node();
        records.current().dispatch_nodes.push(child_dispatch);
        records.push_element_state(state_id, FrameRecordId::default());
        for index in 0..128 {
            records.current().hitboxes.push(RecordedHitbox {
                id: HitboxId::placeholder(),
                bounds: Bounds::new(point(px(0.), px(0.)), size(px(10.), px(10.))),
                clip: Bounds::new(point(px(0.), px(0.)), size(px(10.), px(10.))).into(),
                behavior: crate::HitboxBehavior::Normal,
            });
            records.push_layout_scope(PathHash::EMPTY.mix_depth(index as usize));
        }
        records.push_deferred_draw(DeferredDrawId {
            index: 1,
            generation: 1,
        });
        records.end_record();
        records.current().dispatch_nodes.push(root_dispatch);

        records.begin_paint(child);
        for _ in 0..64 {
            records
                .current()
                .mouse_listeners
                .push(AnyMouseListener::Window(Box::new(|_, _, _, _| {})));
        }
        records.push_cursor_style(CursorStyleRequest {
            hitbox_id: None,
            style: crate::CursorStyle::PointingHand,
        });
        records.push_window_control_hitbox(WindowControlArea::Drag, HitboxId::placeholder());
        records.end_record();
        records.finish_frame(prev, &mut freed);
        freed.clear();

        let before = records.memory_stats();
        assert!(before.records_capacity >= 512);
        assert!(before.hitboxes_capacity >= 128);
        assert!(before.mouse_listeners_capacity >= 64);
        assert!(before.layout_scopes_capacity >= 128);
        assert!(before.paint_children_capacity > 0);
        assert!(before.sparse_transient_entries > 0);

        records.release_hidden_buffers();

        let after = records.memory_stats();
        assert_eq!(after.hitboxes_capacity, 0);
        assert_eq!(after.mouse_listeners_capacity, 0);
        assert_eq!(after.layout_scopes_capacity, 0);
        assert_eq!(after.paint_children_capacity, 0);
        assert_eq!(after.sparse_transient_entries, 0);
        assert_eq!(after.sparse_transient_capacity, 0);
        assert_eq!(after.pool_len, 0);
        assert!(
            after.records_capacity < before.records_capacity / 4,
            "expected slot capacity to compact from {}, got {}",
            before.records_capacity,
            after.records_capacity
        );
        assert!(!records.is_reusable(child));

        let prev = records.begin_frame();
        records.finish_frame(prev, &mut freed);
        assert_eq!(freed.element_states, vec![state_id]);
        assert!(freed.dispatch_nodes.contains(&root_dispatch));
        assert!(freed.dispatch_nodes.contains(&child_dispatch));
        assert_eq!(records.records.len(), 1);
    }

    #[test]
    fn root_painted_images_track_collect_dedup_and_release() {
        let mut records = FrameRecords::default();
        let mut freed = FreedRecords::default();

        let key_a = ImageTileKey::Frame(crate::RenderImageParams {
            image_id: crate::ImageId(1),
            frame_index: 0,
        });
        let key_b = ImageTileKey::Frame(crate::RenderImageParams {
            image_id: crate::ImageId(2),
            frame_index: 0,
        });
        let key_child = ImageTileKey::Frame(crate::RenderImageParams {
            image_id: crate::ImageId(3),
            frame_index: 0,
        });

        let prev = records.begin_frame();
        records.push_painted_image(key_a);
        records.push_painted_image(key_a);
        records.push_painted_image(key_b);
        let child = records.begin_prepaint();
        records.end_record();
        records.begin_paint(child);
        records.push_painted_image(key_child);
        records.push_painted_image(key_child);
        records.end_record();
        records.finish_frame(prev, &mut freed);
        freed.clear();

        let mut collected = Vec::new();
        records.collect_painted_images(&mut collected);
        assert!(collected == [key_a, key_b, key_child]);
        assert!(records.contains_painted_image(key_a));
        assert!(records.contains_painted_image(key_b));
        assert!(records.contains_painted_image(key_child));

        let prev = records.begin_frame();
        assert!(records.contains_painted_image(key_a));
        assert!(records.contains_painted_image(key_child));
        records.finish_frame(prev, &mut freed);
        freed.clear();
        assert!(!records.contains_painted_image(key_a));
        assert!(!records.contains_painted_image(key_child));

        records.push_painted_image(key_a);
        records.release_hidden_buffers();
        assert!(!records.contains_painted_image(key_a));
    }
}
