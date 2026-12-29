use std::{
    alloc::{self, handle_alloc_error},
    cell::Cell,
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
    ptr::{self, NonNull},
    rc::Rc,
};

struct ArenaElement {
    value: *mut u8,
    drop: unsafe fn(*mut u8),
}

impl Drop for ArenaElement {
    #[inline(always)]
    fn drop(&mut self) {
        unsafe { (self.drop)(self.value) };
    }
}

struct Chunk {
    start: *mut u8,
    end: *mut u8,
    offset: *mut u8,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe {
            let chunk_size = self.end.offset_from_unsigned(self.start);
            // SAFETY: This succeeded during allocation.
            let layout = alloc::Layout::from_size_align_unchecked(chunk_size, 1);
            alloc::dealloc(self.start, layout);
        }
    }
}

impl Chunk {
    fn new(chunk_size: NonZeroUsize) -> Self {
        // this only fails if chunk_size is unreasonably huge
        let layout = alloc::Layout::from_size_align(chunk_size.get(), 1).unwrap();
        let start = unsafe { alloc::alloc(layout) };
        if start.is_null() {
            handle_alloc_error(layout);
        }
        let end = unsafe { start.add(chunk_size.get()) };
        Self {
            start,
            end,
            offset: start,
        }
    }

    fn allocate(&mut self, layout: alloc::Layout) -> Option<NonNull<u8>> {
        // Compute the allocation bounds in integer address space so that the
        // bounds check happens before any pointer offsetting. Offsetting a
        // pointer past the end of its allocation is undefined behavior even if
        // the result is never dereferenced (as happens on the chunk-spill
        // path), so `ptr::add` cannot be used until we know the result stays
        // in bounds. `checked_add` also handles the documented case where
        // `align_offset` returns `usize::MAX`.
        let base = self.offset.addr();
        let aligned_addr = base.checked_add(self.offset.align_offset(layout.align()))?;
        let next_addr = aligned_addr.checked_add(layout.size())?;

        if next_addr <= self.end.addr() {
            let aligned = self.offset.with_addr(aligned_addr);
            self.offset = self.offset.with_addr(next_addr);
            NonNull::new(aligned)
        } else {
            None
        }
    }

    fn capacity(&self) -> usize {
        self.end.addr() - self.start.addr()
    }

    fn used(&self) -> usize {
        self.offset.addr() - self.start.addr()
    }

    fn reset(&mut self) {
        self.offset = self.start;
    }
}

// Keep burst capacity across alternating windows and brief dips in frame size.
const CLEARS_BEFORE_SHRINK: u8 = 64;
const MAX_IDLE_ELEMENTS_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArenaTrimMode {
    /// Keep at most one standard-sized chunk for immediate reuse while visible,
    /// releasing surplus/oversized chunks and excess element-drop metadata.
    Idle,
    /// Release all chunks and element-drop metadata while no window is visible.
    Hidden,
}

pub(crate) struct Arena {
    chunks: Vec<Chunk>,
    elements: Vec<ArenaElement>,
    valid: Rc<Cell<bool>>,
    current_chunk_index: usize,
    chunk_size: NonZeroUsize,
    scope_depth: usize,
    underused_clears: u8,
    peak_low_chunks: usize,
    peak_used_oversized: bool,
    underused_element_clears: u8,
    peak_low_elements: usize,
}

impl Drop for Arena {
    fn drop(&mut self) {
        self.force_clear();
    }
}

impl Arena {
    pub(crate) fn new(chunk_size: usize) -> Self {
        let chunk_size = NonZeroUsize::try_from(chunk_size).unwrap();
        Self {
            chunks: Vec::new(),
            elements: Vec::new(),
            valid: Rc::new(Cell::new(true)),
            current_chunk_index: 0,
            chunk_size,
            scope_depth: 0,
            underused_clears: 0,
            peak_low_chunks: 0,
            peak_used_oversized: false,
            underused_element_clears: 0,
            peak_low_elements: 0,
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.chunks.iter().map(Chunk::capacity).sum()
    }

    #[cfg(test)]
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[cfg(test)]
    pub(crate) fn elements_capacity(&self) -> usize {
        self.elements.capacity()
    }

    /// Returns whether nothing has been allocated since the arena was last cleared.
    pub(crate) fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    /// Returns whether the arena holds excess chunk or element-drop capacity beyond `mode`.
    ///
    /// Intentionally ignores `is_empty()` / `is_scoped()` so callers inside a draw can detect
    /// that an idle timer should be armed to trim once the draw scope finishes.
    pub(crate) fn has_trimmable_capacity(&self, mode: ArenaTrimMode) -> bool {
        match mode {
            ArenaTrimMode::Idle => {
                self.chunks.len() > 1
                    || self
                        .chunks
                        .iter()
                        .any(|chunk| chunk.capacity() > self.chunk_size.get())
                    || self
                        .elements
                        .capacity()
                        .saturating_mul(size_of::<ArenaElement>())
                        > MAX_IDLE_ELEMENTS_BYTES
            }
            ArenaTrimMode::Hidden => !self.chunks.is_empty() || self.elements.capacity() > 0,
        }
    }

    /// Releases excess or all chunk and element-drop capacity when the arena is idle or hidden.
    ///
    /// No-ops while any allocation is live or any scope is active.
    pub(crate) fn trim(&mut self, mode: ArenaTrimMode) {
        if !self.is_empty() || self.is_scoped() {
            return;
        }
        match mode {
            ArenaTrimMode::Idle => {
                self.chunks
                    .retain(|chunk| chunk.capacity() <= self.chunk_size.get());
                self.chunks.truncate(1);
                self.chunks.shrink_to_fit();
                let max_idle_elements = MAX_IDLE_ELEMENTS_BYTES / size_of::<ArenaElement>();
                if self.elements.capacity() > max_idle_elements {
                    self.elements.shrink_to(max_idle_elements);
                }
            }
            ArenaTrimMode::Hidden => {
                self.chunks = Vec::new();
                self.elements = Vec::new();
            }
        }
        self.current_chunk_index = 0;
        self.underused_clears = 0;
        self.peak_low_chunks = 0;
        self.peak_used_oversized = false;
        self.underused_element_clears = 0;
        self.peak_low_elements = 0;
    }

    /// Include worst-case padding because chunks are allocated with byte alignment.
    pub(crate) fn fits_in_chunk<T>(&self) -> bool {
        size_of::<T>() + align_of::<T>() - 1 <= self.chunk_size.get()
    }

    /// Marks the start of a scope (e.g. a window draw) whose allocations must stay
    /// live until the scope ends, even if `clear` is called by a nested scope in
    /// the meantime.
    pub(crate) fn begin_scope(&mut self) {
        self.scope_depth += 1;
    }

    pub(crate) fn is_scoped(&self) -> bool {
        self.scope_depth != 0
    }

    /// Ends the innermost scope started with `begin_scope`.
    ///
    /// Panics if no scope is active: an unbalanced `end_scope` would let `clear`
    /// run while an enclosing scope still references arena memory, which is
    /// exactly the use-after-free this bookkeeping exists to prevent, so failing
    /// loudly here is preferable.
    pub(crate) fn end_scope(&mut self) {
        self.scope_depth = self
            .scope_depth
            .checked_sub(1)
            .expect("Arena::end_scope called without a matching begin_scope");
    }

    /// Drops all allocations and resets the arena, unless a scope is still active.
    ///
    /// When a draw triggers a nested draw (e.g. re-entrant window procedure
    /// invocations on Windows, or opening a window from within a draw), the nested
    /// draw's clear must not free memory the outer draw still references, so it is
    /// deferred: the outer draw's own clear will drop both draws' allocations.
    pub(crate) fn clear(&mut self) {
        if !self.is_scoped() {
            let used_elements = self.elements.len();
            let used_chunks = if used_elements == 0 {
                0
            } else {
                self.current_chunk_index + 1
            };
            let used_oversized = self.chunks[..used_chunks]
                .iter()
                .any(|chunk| chunk.used() > self.chunk_size.get());
            let has_oversized = self
                .chunks
                .iter()
                .any(|chunk| chunk.capacity() > self.chunk_size.get());
            self.force_clear();
            // Only release unused chunks after the last live value has been
            // dropped, retaining the peak usage observed across the window.
            if !self.chunks.is_empty()
                && (used_chunks.saturating_mul(2) <= self.chunks.len()
                    || (has_oversized && !used_oversized))
            {
                self.peak_low_chunks = self.peak_low_chunks.max(used_chunks);
                self.peak_used_oversized |= used_oversized;
                self.underused_clears += 1;
                if self.underused_clears == CLEARS_BEFORE_SHRINK {
                    self.chunks.truncate(self.peak_low_chunks);
                    if !self.peak_used_oversized {
                        self.chunks
                            .retain(|chunk| chunk.capacity() <= self.chunk_size.get());
                    }
                    self.underused_clears = 0;
                    self.peak_low_chunks = 0;
                    self.peak_used_oversized = false;
                }
            } else {
                self.underused_clears = 0;
                self.peak_low_chunks = 0;
                self.peak_used_oversized = false;
            }
            let element_capacity = self.elements.capacity();
            if element_capacity.saturating_mul(size_of::<ArenaElement>()) > MAX_IDLE_ELEMENTS_BYTES
                && used_elements <= element_capacity / 4
            {
                self.peak_low_elements = self.peak_low_elements.max(used_elements);
                self.underused_element_clears += 1;
                if self.underused_element_clears == CLEARS_BEFORE_SHRINK {
                    let target = self.peak_low_elements.saturating_mul(2);
                    if target < element_capacity {
                        self.elements.shrink_to(target);
                    }
                    self.underused_element_clears = 0;
                    self.peak_low_elements = 0;
                }
            } else {
                self.underused_element_clears = 0;
                self.peak_low_elements = 0;
            }
        } else {
            log::debug!(
                "deferring arena clear; {} enclosing scope(s) still active",
                self.scope_depth
            );
        }
    }

    fn force_clear(&mut self) {
        self.valid.set(false);
        self.valid = Rc::new(Cell::new(true));
        if !self.chunks.is_empty() {
            for chunk_index in 0..=self.current_chunk_index {
                self.chunks[chunk_index].reset();
            }
        }
        self.current_chunk_index = 0;
        self.elements.clear();
    }

    #[inline(always)]
    pub(crate) fn alloc<T>(&mut self, f: impl FnOnce() -> T) -> ArenaBox<T> {
        #[inline(always)]
        unsafe fn inner_writer<T, F>(ptr: *mut T, f: F)
        where
            F: FnOnce() -> T,
        {
            unsafe { ptr::write(ptr, f()) };
        }

        unsafe fn drop<T>(ptr: *mut u8) {
            unsafe { std::ptr::drop_in_place(ptr.cast::<T>()) };
        }

        let layout = alloc::Layout::new::<T>();
        let ptr = if let Some(ptr) = self
            .chunks
            .get_mut(self.current_chunk_index)
            .and_then(|chunk| chunk.allocate(layout))
        {
            ptr.as_ptr()
        } else {
            self.allocate_next_chunk(layout)
        };

        unsafe { inner_writer(ptr.cast(), f) };
        self.elements.push(ArenaElement {
            value: ptr,
            drop: drop::<T>,
        });

        ArenaBox {
            ptr: ptr.cast(),
            valid: self.valid.clone(),
        }
    }

    #[inline(never)]
    fn allocate_next_chunk(&mut self, layout: alloc::Layout) -> *mut u8 {
        if !self.chunks.is_empty() {
            while self.current_chunk_index + 1 < self.chunks.len() {
                self.current_chunk_index += 1;
                if let Some(pointer) = self.chunks[self.current_chunk_index].allocate(layout) {
                    return pointer.as_ptr();
                }
            }
        }
        if layout.size() <= self.chunk_size.get() {
            let mut chunk = Chunk::new(self.chunk_size);
            if let Some(pointer) = chunk.allocate(layout) {
                self.chunks.push(chunk);
                self.current_chunk_index = self.chunks.len() - 1;
                log::trace!(
                    "increased element arena capacity to {}kb",
                    self.capacity() / 1024,
                );
                return pointer.as_ptr();
            }
        }
        let min_size = layout
            .size()
            .checked_add(layout.align() - 1)
            .expect("arena allocation size overflow");
        let alloc_size = NonZeroUsize::new(self.chunk_size.get().max(min_size)).unwrap();
        let mut chunk = Chunk::new(alloc_size);
        let pointer = chunk
            .allocate(layout)
            .expect("oversized arena chunk must fit allocation");
        self.chunks.push(chunk);
        self.current_chunk_index = self.chunks.len() - 1;
        log::trace!(
            "increased element arena capacity to {}kb",
            self.capacity() / 1024,
        );
        pointer.as_ptr()
    }
}

pub(crate) struct ArenaBox<T: ?Sized> {
    ptr: *mut T,
    valid: Rc<Cell<bool>>,
}

impl<T: ?Sized> ArenaBox<T> {
    #[inline(always)]
    pub(crate) fn map<U: ?Sized>(mut self, f: impl FnOnce(&mut T) -> &mut U) -> ArenaBox<U> {
        ArenaBox {
            ptr: f(&mut self),
            valid: self.valid,
        }
    }

    #[track_caller]
    fn validate(&self) {
        assert!(
            self.valid.get(),
            "attempted to dereference an ArenaRef after its Arena was cleared"
        );
    }
}

impl<T: ?Sized> Deref for ArenaBox<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.validate();
        unsafe { &*self.ptr }
    }
}

impl<T: ?Sized> DerefMut for ArenaBox<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.validate();
        unsafe { &mut *self.ptr }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use super::*;

    #[test]
    fn arena_releases_surplus_chunks_after_sustained_light_use() {
        let mut arena = Arena::new(64);
        let burst = |arena: &mut Arena| {
            for _ in 0..16 {
                arena.alloc(|| [0u8; 64]);
            }
            arena.clear();
        };
        burst(&mut arena);
        let peak = arena.capacity();
        for _ in 0..4 {
            for _ in 1..CLEARS_BEFORE_SHRINK {
                arena.alloc(|| 1u8);
                arena.clear();
            }
            assert_eq!(arena.capacity(), peak);
            burst(&mut arena);
        }

        arena.begin_scope();
        let live = arena.alloc(|| 42u8);
        for _ in 0..CLEARS_BEFORE_SHRINK {
            arena.clear();
        }
        assert_eq!(*live, 42);
        assert_eq!(arena.capacity(), peak);
        arena.end_scope();
        for _ in 0..3 * usize::from(CLEARS_BEFORE_SHRINK) {
            arena.clear();
        }
        assert!(arena.capacity() <= 2 * 64);
        burst(&mut arena);
        assert_eq!(arena.capacity(), peak);
    }

    #[gpui::test]
    fn element_arena_after_large_view(cx: &mut crate::App) {
        use crate::{IntoElement, div, window::ElementArenaScope};
        let draw = |cx: &mut crate::App, count| {
            let scope = ElementArenaScope::enter(&cx.element_arena);
            for _ in 0..count {
                std::hint::black_box(div().into_any_element());
            }
            drop(scope);
        };
        draw(cx, 16_384);
        let peak = cx.element_arena.borrow().capacity();
        for _ in 0..512 {
            draw(cx, 32);
        }
        assert!(cx.element_arena.borrow().capacity() < peak);
    }

    #[test]
    fn test_arena() {
        let mut arena = Arena::new(1024);
        let a = arena.alloc(|| 1u64);
        let b = arena.alloc(|| 2u32);
        let c = arena.alloc(|| 3u16);
        let d = arena.alloc(|| 4u8);
        assert_eq!(*a, 1);
        assert_eq!(*b, 2);
        assert_eq!(*c, 3);
        assert_eq!(*d, 4);

        arena.clear();
        let a = arena.alloc(|| 5u64);
        let b = arena.alloc(|| 6u32);
        let c = arena.alloc(|| 7u16);
        let d = arena.alloc(|| 8u8);
        assert_eq!(*a, 5);
        assert_eq!(*b, 6);
        assert_eq!(*c, 7);
        assert_eq!(*d, 8);

        // Ensure drop gets called.
        let dropped = Rc::new(Cell::new(false));
        struct DropGuard(Rc<Cell<bool>>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        arena.alloc(|| DropGuard(dropped.clone()));
        arena.clear();
        assert!(dropped.get());
    }

    #[test]
    fn test_arena_grow() {
        let mut arena = Arena::new(8);
        arena.alloc(|| [1u8; 8]);
        arena.alloc(|| [2u8; 8]);

        assert_eq!(arena.capacity(), 16);

        arena.alloc(|| [3u8; 4]);
        arena.alloc(|| [4u8; 4]);

        assert_eq!(arena.capacity(), 24);
    }

    #[test]
    fn test_arena_alignment() {
        let mut arena = Arena::new(256);
        let x1 = arena.alloc(|| 1u8);
        let x2 = arena.alloc(|| 2u16);
        let x3 = arena.alloc(|| 3u32);
        let x4 = arena.alloc(|| 4u64);
        let x5 = arena.alloc(|| 5u64);

        assert_eq!(*x1, 1);
        assert_eq!(*x2, 2);
        assert_eq!(*x3, 3);
        assert_eq!(*x4, 4);
        assert_eq!(*x5, 5);

        assert_eq!(x1.ptr.align_offset(std::mem::align_of_val(&*x1)), 0);
        assert_eq!(x2.ptr.align_offset(std::mem::align_of_val(&*x2)), 0);
    }

    #[test]
    #[should_panic(expected = "attempted to dereference an ArenaRef after its Arena was cleared")]
    fn test_arena_use_after_clear() {
        let mut arena = Arena::new(16);
        let value = arena.alloc(|| 1u64);

        arena.clear();
        let _read_value = *value;
    }

    #[test]
    fn test_clear_deferred_while_scope_active() {
        struct DropCounter(Rc<Cell<usize>>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }

        let drops = Rc::new(Cell::new(0));
        let mut arena = Arena::new(1024);

        // Outer draw starts and allocates.
        arena.begin_scope();
        let outer = arena.alloc(|| 42u64);
        arena.alloc({
            let drops = drops.clone();
            || DropCounter(drops)
        });

        // Nested draw runs to completion and requests a clear.
        arena.begin_scope();
        let inner = arena.alloc(|| 7u64);
        arena.alloc({
            let drops = drops.clone();
            || DropCounter(drops)
        });
        arena.end_scope();
        arena.clear();

        // The clear must be deferred: the outer draw's allocations are still live.
        assert_eq!(*outer, 42);
        assert_eq!(*inner, 7);
        assert_eq!(drops.get(), 0);

        // Once the outer draw finishes, its clear drops both draws' allocations.
        arena.end_scope();
        arena.clear();
        assert_eq!(drops.get(), 2);
    }

    #[test]
    fn test_clear_without_scope_is_immediate() {
        let mut arena = Arena::new(1024);
        let value = arena.alloc(|| 1u64);
        assert_eq!(*value, 1);
        arena.clear();
        assert!(!value.valid.get());
    }

    #[test]
    #[should_panic(expected = "Arena::end_scope called without a matching begin_scope")]
    fn test_unbalanced_end_scope_panics() {
        let mut arena = Arena::new(1024);
        arena.begin_scope();
        arena.end_scope();
        arena.end_scope();
    }

    #[test]
    fn test_elements_buffer_shrinks_after_sustained_low_usage() {
        let mut arena = Arena::new(4096);
        for _ in 0..16_384 {
            arena.alloc(|| 0u8);
        }
        let peak_bytes = arena.elements.capacity() * size_of::<ArenaElement>();
        assert!(
            peak_bytes >= 256 * 1024,
            "expected large peak: {peak_bytes}"
        );

        arena.clear();
        for _ in 0..CLEARS_BEFORE_SHRINK - 1 {
            arena.alloc(|| 1u8);
            arena.clear();
            assert_eq!(
                arena.elements.capacity() * size_of::<ArenaElement>(),
                peak_bytes
            );
        }

        arena.alloc(|| 2u8);
        arena.clear();
        let shrunk_bytes = arena.elements.capacity() * size_of::<ArenaElement>();
        assert!(
            shrunk_bytes <= MAX_IDLE_ELEMENTS_BYTES,
            "expected elements buffer to shrink from {peak_bytes}, got {shrunk_bytes}"
        );
        let value = arena.alloc(|| 99u64);
        assert_eq!(*value, 99);
    }

    #[test]
    fn arena_allocates_first_chunk_lazily_and_releases_when_idle() {
        let mut arena = Arena::new(64);
        assert_eq!(arena.capacity(), 0);
        assert!(arena.is_empty());

        arena.clear();
        assert_eq!(arena.capacity(), 0);

        arena.alloc(|| [0u8; 32]);
        assert_eq!(arena.capacity(), 64);

        arena.clear();
        for _ in 0..CLEARS_BEFORE_SHRINK - 1 {
            arena.clear();
            assert_eq!(arena.capacity(), 64);
        }

        arena.clear();
        assert_eq!(arena.capacity(), 0);

        let value = arena.alloc(|| 77u64);
        assert_eq!(arena.capacity(), 64);
        assert_eq!(*value, 77);
    }

    #[test]
    fn arena_shrinks_two_and_three_chunk_bursts_back_to_one_chunk() {
        for burst_chunks in [2usize, 3usize] {
            let mut arena = Arena::new(64);
            for _ in 0..burst_chunks {
                arena.alloc(|| [0u8; 64]);
            }
            assert_eq!(arena.capacity(), burst_chunks * 64);
            arena.clear();

            for _ in 0..CLEARS_BEFORE_SHRINK - 1 {
                arena.alloc(|| 1u8);
                arena.clear();
                assert_eq!(arena.capacity(), burst_chunks * 64);
            }

            arena.alloc(|| 1u8);
            arena.clear();
            assert_eq!(arena.capacity(), 64);

            let value = arena.alloc(|| 55u64);
            assert_eq!(*value, 55);
        }
    }

    #[test]
    fn arena_preserves_peak_low_chunks_within_shrink_window() {
        let mut arena = Arena::new(64);
        for _ in 0..4 {
            arena.alloc(|| [0u8; 64]);
        }
        assert_eq!(arena.capacity(), 4 * 64);
        arena.clear();

        for frame in 0..CLEARS_BEFORE_SHRINK {
            let chunks = if frame == 10 { 2 } else { 1 };
            for _ in 0..chunks {
                arena.alloc(|| [0u8; 64]);
            }
            arena.clear();
        }
        assert_eq!(arena.capacity(), 2 * 64);

        for _ in 0..CLEARS_BEFORE_SHRINK {
            arena.alloc(|| [0u8; 64]);
            arena.clear();
        }
        assert_eq!(arena.capacity(), 64);
    }

    #[test]
    fn arena_handles_oversized_allocations_and_releases_oversized_chunks() {
        #[repr(align(64))]
        struct Aligned([u8; 128]);

        let mut arena = Arena::new(64);
        let big = arena.alloc(|| [42u8; 256]);
        let aligned = arena.alloc(|| Aligned([7u8; 128]));
        assert!(big.iter().all(|&b| b == 42));
        assert!(aligned.0.iter().all(|&b| b == 7));
        assert_eq!(aligned.ptr.align_offset(64), 0);
        let peak = arena.capacity();
        assert!(peak >= 256 + 128);
        arena.clear();

        for _ in 0..CLEARS_BEFORE_SHRINK - 1 {
            arena.alloc(|| 1u8);
            arena.clear();
            assert_eq!(arena.capacity(), peak);
        }

        arena.alloc(|| 1u8);
        arena.clear();
        assert_eq!(arena.capacity(), 0);

        let small = arena.alloc(|| 9u64);
        assert_eq!(*small, 9);
        assert_eq!(arena.capacity(), 64);
    }

    #[test]
    fn arena_keeps_oversized_chunk_when_actively_used_in_shrink_window() {
        let mut arena = Arena::new(64);
        arena.alloc(|| [1u8; 256]);
        let oversized_cap = arena.capacity();
        assert!(oversized_cap >= 256);
        arena.clear();

        arena.alloc(|| [2u8; 256]);
        arena.alloc(|| [3u8; 64]);
        arena.alloc(|| [4u8; 64]);
        assert!(arena.capacity() > oversized_cap);
        arena.clear();

        for _ in 0..CLEARS_BEFORE_SHRINK - 1 {
            arena.alloc(|| [5u8; 128]);
            arena.clear();
            assert!(arena.capacity() > oversized_cap);
        }

        arena.alloc(|| [5u8; 128]);
        arena.clear();
        assert_eq!(arena.capacity(), oversized_cap);
    }

    #[test]
    fn test_clear_resets_chunks_after_drop_panic() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("drop boom");
            }
        }

        let mut arena = Arena::new(16);
        arena.alloc(|| [0u8; 16]);
        arena.alloc(|| PanicOnDrop);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            arena.clear();
        }));
        assert!(result.is_err());

        arena.alloc(|| [1u8; 16]);
        assert_eq!(arena.capacity(), 16);
    }

    #[test]
    fn arena_trim_idle_and_hidden_release_surplus_chunks_and_elements_immediately() {
        let chunk_size = 1024 * 1024;
        let mut arena = Arena::new(chunk_size);
        // Allocate a 4+ MiB spike across multiple 1 MiB chunks using modest stack frames,
        // plus enough small elements to grow `elements` past MAX_IDLE_ELEMENTS_BYTES.
        for _ in 0..64 {
            arena.alloc(|| [0u8; 64 * 1024]);
        }
        arena.alloc(|| vec![0u8; 1]);
        for _ in 0..4_096 {
            arena.alloc(|| 1u8);
        }
        assert!(arena.chunk_count() >= 4);
        assert!(arena.capacity() >= 4 * chunk_size);
        assert!(arena.elements.capacity() * size_of::<ArenaElement>() > MAX_IDLE_ELEMENTS_BYTES);

        // Single clear retains all chunks because of CLEARS_BEFORE_SHRINK hysteresis.
        arena.clear();
        assert!(arena.chunk_count() >= 4);
        assert!(arena.has_trimmable_capacity(ArenaTrimMode::Idle));
        assert!(arena.has_trimmable_capacity(ArenaTrimMode::Hidden));

        // Idle trim keeps 1 warm standard chunk and drops surplus chunks + excess elements cap.
        arena.trim(ArenaTrimMode::Idle);
        assert_eq!(arena.chunk_count(), 1);
        assert_eq!(arena.capacity(), chunk_size);
        assert!(arena.elements.capacity() * size_of::<ArenaElement>() <= MAX_IDLE_ELEMENTS_BYTES);
        assert!(!arena.has_trimmable_capacity(ArenaTrimMode::Idle));
        assert!(arena.has_trimmable_capacity(ArenaTrimMode::Hidden));

        // Subsequent allocation reuses the warm chunk without growing.
        let value = arena.alloc(|| 123u64);
        assert_eq!(*value, 123);
        assert_eq!(arena.chunk_count(), 1);
        arena.clear();

        // Hidden trim releases even the last warm chunk and elements buffer down to 0.
        arena.trim(ArenaTrimMode::Hidden);
        assert_eq!(arena.chunk_count(), 0);
        assert_eq!(arena.capacity(), 0);
        assert_eq!(arena.elements.capacity(), 0);
        assert!(!arena.has_trimmable_capacity(ArenaTrimMode::Idle));
        assert!(!arena.has_trimmable_capacity(ArenaTrimMode::Hidden));

        // Allocating after hidden trim works cleanly.
        let fresh = arena.alloc(|| 456u64);
        assert_eq!(*fresh, 456);
        assert_eq!(arena.chunk_count(), 1);
        assert_eq!(arena.capacity(), chunk_size);

        // Oversized chunks are also dropped immediately by Idle trim.
        let mut event_arena = Arena::new(16 * 1024);
        event_arena.alloc(|| [7u8; 64 * 1024]);
        event_arena.clear();
        assert!(event_arena.capacity() >= 64 * 1024);
        assert!(event_arena.has_trimmable_capacity(ArenaTrimMode::Idle));
        event_arena.trim(ArenaTrimMode::Idle);
        assert_eq!(event_arena.capacity(), 0);
        assert_eq!(event_arena.chunk_count(), 0);
    }

    #[test]
    fn arena_trim_is_noop_while_scoped_or_non_empty() {
        let mut arena = Arena::new(64);
        for _ in 0..4 {
            arena.alloc(|| [0u8; 64]);
        }
        let live = arena.alloc(|| 99u64);
        let peak = arena.capacity();

        // Non-empty arena must not be trimmed.
        arena.trim(ArenaTrimMode::Idle);
        arena.trim(ArenaTrimMode::Hidden);
        assert_eq!(arena.capacity(), peak);
        assert_eq!(*live, 99);

        // Empty arena inside an active scope must not be trimmed either.
        arena.clear();
        arena.begin_scope();
        arena.trim(ArenaTrimMode::Idle);
        arena.trim(ArenaTrimMode::Hidden);
        assert_eq!(arena.capacity(), peak);

        arena.end_scope();
        arena.trim(ArenaTrimMode::Hidden);
        assert_eq!(arena.capacity(), 0);
    }
}
