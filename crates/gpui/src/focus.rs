use crate::util::atomic_incr_if_not_zero;
use parking_lot::RwLock;
use slotmap::SlotMap;
use smallvec::SmallVec;
use std::sync::{
    Arc, Weak,
    atomic::{
        AtomicBool, AtomicUsize,
        Ordering::{Acquire, Release},
    },
};

slotmap::new_key_type! {
    /// An identifier for a focusable element, unique within its app.
    pub struct FocusId;
}

#[derive(Default)]
pub(crate) struct FocusRegistry {
    inner: Arc<FocusState>,
}

#[derive(Default)]
struct FocusState {
    map: RwLock<FocusMap>,
    // Both transitions happen under the map's write lock so draining a batch
    // cannot clear a concurrent final drop's notification.
    has_drops: AtomicBool,
}

#[derive(Default)]
struct FocusMap {
    handles: SlotMap<FocusId, FocusRef>,
    dropped_handles: SmallVec<[FocusId; 4]>,
}

struct FocusRef {
    ref_count: AtomicUsize,
    tab_index: isize,
    tab_stop: bool,
}

/// A handle which can be used to track and manipulate the focused element in a window.
pub struct FocusHandle {
    pub(crate) id: FocusId,
    handles: Arc<FocusState>,
    /// The index of this element in the tab order.
    pub tab_index: isize,
    /// Whether this element can be focused by tab navigation.
    pub tab_stop: bool,
}

impl std::fmt::Debug for FocusHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_fmt(format_args!("FocusHandle({:?})", self.id))
    }
}

impl FocusRegistry {
    pub(crate) fn allocate(&self) -> FocusHandle {
        let id = self.inner.map.write().handles.insert(FocusRef {
            ref_count: AtomicUsize::new(1),
            tab_index: 0,
            tab_stop: false,
        });

        FocusHandle {
            id,
            tab_index: 0,
            tab_stop: false,
            handles: self.inner.clone(),
        }
    }

    pub(crate) fn get(&self, id: FocusId) -> Option<FocusHandle> {
        FocusHandle::for_id(id, &self.inner)
    }

    pub(crate) fn weak(&self, id: FocusId) -> WeakFocusHandle {
        WeakFocusHandle {
            id,
            handles: Arc::downgrade(&self.inner),
        }
    }

    pub(crate) fn reclaim_dropped(&self) -> SmallVec<[FocusId; 4]> {
        if !self.inner.has_drops.load(Acquire) {
            return SmallVec::new();
        }
        let mut map = self.inner.map.write();
        let dropped = std::mem::take(&mut map.dropped_handles);
        self.inner.has_drops.store(false, Release);
        for id in &dropped {
            map.handles.remove(*id);
        }
        dropped
    }
}

impl FocusHandle {
    fn for_id(id: FocusId, handles: &Arc<FocusState>) -> Option<Self> {
        let lock = handles.map.read();
        let focus = lock.handles.get(id)?;
        if atomic_incr_if_not_zero(&focus.ref_count) == 0 {
            return None;
        }
        Some(Self {
            id,
            tab_index: focus.tab_index,
            tab_stop: focus.tab_stop,
            handles: handles.clone(),
        })
    }

    /// Sets the tab index of the element associated with this handle.
    pub fn tab_index(mut self, index: isize) -> Self {
        self.tab_index = index;
        if let Some(focus) = self.handles.map.write().handles.get_mut(self.id) {
            focus.tab_index = index;
        }
        self
    }

    /// Sets whether the element associated with this handle is a tab stop.
    ///
    /// When `false`, the element will not be included in the tab order.
    pub fn tab_stop(mut self, tab_stop: bool) -> Self {
        self.tab_stop = tab_stop;
        if let Some(focus) = self.handles.map.write().handles.get_mut(self.id) {
            focus.tab_stop = tab_stop;
        }
        self
    }

    /// Converts this focus handle into a weak variant, which does not prevent it from being released.
    pub fn downgrade(&self) -> WeakFocusHandle {
        WeakFocusHandle {
            id: self.id,
            handles: Arc::downgrade(&self.handles),
        }
    }
}

impl Clone for FocusHandle {
    fn clone(&self) -> Self {
        Self::for_id(self.id, &self.handles).unwrap()
    }
}

impl PartialEq for FocusHandle {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && Arc::ptr_eq(&self.handles, &other.handles)
    }
}

impl Eq for FocusHandle {}

impl Drop for FocusHandle {
    fn drop(&mut self) {
        let mut map = self.handles.map.write();
        let focus = map.handles.get_mut(self.id).expect("focus handle missing");
        let count = focus.ref_count.get_mut();
        assert_ne!(*count, 0, "over-released focus handle");
        *count -= 1;
        if *count == 0 {
            map.dropped_handles.push(self.id);
            if map.dropped_handles.len() == 1 {
                self.handles.has_drops.store(true, Release);
            }
        }
    }
}

/// A weak reference to a focus handle.
#[derive(Clone, Debug)]
pub struct WeakFocusHandle {
    id: FocusId,
    handles: Weak<FocusState>,
}

impl WeakFocusHandle {
    /// Attempts to upgrade the [WeakFocusHandle] to a [FocusHandle].
    pub fn upgrade(&self) -> Option<FocusHandle> {
        let handles = self.handles.upgrade()?;
        FocusHandle::for_id(self.id, &handles)
    }
}

impl PartialEq for WeakFocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        self.id == other.id && Weak::ptr_eq(&self.handles, &other.handles)
    }
}

impl Eq for WeakFocusHandle {}

impl PartialEq<FocusHandle> for WeakFocusHandle {
    fn eq(&self, other: &FocusHandle) -> bool {
        self.id == other.id && std::ptr::eq(self.handles.as_ptr(), Arc::as_ptr(&other.handles))
    }
}

impl PartialEq<WeakFocusHandle> for FocusHandle {
    fn eq(&self, other: &WeakFocusHandle) -> bool {
        other == self
    }
}

#[cfg(test)]
mod tests {
    use crate::{self as gpui, AppContext as _, TestAppContext};

    #[test]
    fn focus_handles_compare_within_their_registry() {
        let origin = super::FocusRegistry::default();
        let other = super::FocusRegistry::default();
        let first = origin.allocate();
        let second = other.allocate();
        assert_eq!(first.id, second.id);
        assert_eq!(first, first.clone());
        assert_ne!(first, origin.allocate());
        assert_ne!(first, second);

        let weak_first = first.downgrade();
        let weak_second = second.downgrade();
        assert_eq!(weak_first, first);
        assert_eq!(first, weak_first);
        assert_ne!(weak_first, second);
        assert_ne!(first, weak_second);
        assert_ne!(weak_first, weak_second);

        drop(first);
        drop(origin);
        assert_eq!(weak_first, weak_first.clone());
        assert_ne!(weak_first, weak_second);
    }

    #[test]
    fn final_drops_are_reported_once_across_batches() {
        let registry = super::FocusRegistry::default();
        for count in [1, 12, 2] {
            let handles: Vec<_> = (0..count).map(|_| registry.allocate()).collect();
            let ids: Vec<_> = handles.iter().map(|handle| handle.id).collect();
            drop(handles[0].clone());
            assert!(registry.reclaim_dropped().is_empty());
            for handle in handles {
                drop(handle);
            }
            assert_eq!(registry.reclaim_dropped().as_slice(), ids);
            assert!(registry.reclaim_dropped().is_empty());
            assert!(ids.into_iter().all(|id| registry.get(id).is_none()));
        }
    }

    #[gpui::test]
    async fn test_focus_handle_release(cx: &mut TestAppContext) {
        let (handle, survivor) = cx.update(|cx| (cx.focus_handle(), cx.focus_handle()));
        let handle_id = handle.id;
        let registry = handle.handles.clone();
        let weak_handle = handle.downgrade();
        let retained = handle.clone();
        drop(handle);

        cx.update(|_| {});
        {
            let handles = registry.map.read();
            assert_eq!(handles.handles.len(), 2);
            assert!(handles.dropped_handles.is_empty());
        }
        assert_eq!(weak_handle.upgrade().as_ref(), Some(&retained));

        cx.background_spawn(async move { drop(retained) }).await;
        assert_eq!(weak_handle.upgrade(), None);
        assert_eq!(registry.map.read().dropped_handles.as_slice(), [handle_id]);
        cx.update(|_| {});
        {
            let handles = registry.map.read();
            assert_eq!(handles.handles.keys().collect::<Vec<_>>(), [survivor.id]);
            assert!(handles.dropped_handles.is_empty());
        }

        let replacements = cx.update(|cx| [cx.focus_handle(), cx.focus_handle()]);
        assert_eq!(weak_handle.upgrade(), None);
        cx.update(|cx| {
            drop(replacements);
            cx.defer(move |_| drop(survivor));
        });
        {
            let handles = registry.map.read();
            assert_eq!(handles.handles.len(), 0);
            assert!(handles.dropped_handles.is_empty());
        }
    }
}
