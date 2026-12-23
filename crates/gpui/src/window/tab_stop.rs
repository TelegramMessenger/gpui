use std::collections::hash_map::Entry;
use std::fmt::Debug;

use gpui_util::collections::FxHashMap;
use smallvec::SmallVec;

use crate::scene::{BufferRetention, shrink_map, shrink_vec};
use crate::{FocusHandle, FocusId};

#[derive(Debug, Default)]
struct TabStopRetention {
    insertion_history: BufferRetention,
    by_id: BufferRetention,
    nodes: BufferRetention,
}

/// Represents a collection of focus handles using the tab-index APIs.
///
/// Every focusable element is inserted on every frame, while the tab order is only needed
/// when the user moves focus with tab. Record just the operations during paint and
/// build the sorted order on the first navigation after an insertion.
#[derive(Debug, Default)]
pub(super) struct TabStopMap {
    insertion_history: Vec<TabStopOperation>,
    /// Before sorting, counting uses only the set of seen IDs. After sorting, each ID
    /// maps to the index of its most recent insertion in `nodes`.
    by_id: FxHashMap<FocusId, usize>,
    nodes: Vec<TabStopNode>,
    tab_stop_count: usize,
    sorted: bool,
    retention: TabStopRetention,
}

#[derive(Debug, Clone)]
pub(super) enum TabStopOperation {
    Insert(FocusHandle),
    /// The focus handle of the element that began the current group.
    InsertContainer(FocusHandle),
    Group(TabIndex),
    GroupEnd,
    /// What follows is drawn over everything before it, which Tab can no longer reach.
    Cover,
}

impl TabStopOperation {
    fn focus_handle(&self) -> Option<&FocusHandle> {
        match self {
            TabStopOperation::Insert(focus_handle)
            | TabStopOperation::InsertContainer(focus_handle) => Some(focus_handle),
            TabStopOperation::Group(_) | TabStopOperation::GroupEnd | TabStopOperation::Cover => {
                None
            }
        }
    }
}

type TabIndex = isize;

#[derive(Clone, Copy, Debug)]
struct TabStopNode {
    /// Index into `insertion_history`. Corresponds to insertion order.
    node_insertion_index: usize,
    /// Whether this node is an active tab stop.
    tab_stop: bool,
}

struct TreeGroup {
    first_child: Option<usize>,
    last_child: Option<usize>,
    last_tab_index: TabIndex,
    needs_sort: bool,
}

impl TreeGroup {
    const fn empty() -> Self {
        Self {
            first_child: None,
            last_child: None,
            last_tab_index: TabIndex::MIN,
            needs_sort: false,
        }
    }
}

#[derive(Clone, Copy)]
enum TreeChildKind {
    Leaf { tab_stop: bool },
    Group(usize),
}

#[derive(Clone, Copy)]
struct TreeChild {
    tab_index: TabIndex,
    op_index: usize,
    next_sibling: Option<usize>,
    kind: TreeChildKind,
}

#[derive(Clone, Copy)]
struct SortedChild {
    tab_index: TabIndex,
    op_index: usize,
    kind: TreeChildKind,
}

enum DfsFrame {
    Linked(usize),
    Sorted {
        start: usize,
        next: usize,
        end: usize,
    },
}

impl TabStopMap {
    pub(super) fn insert(&mut self, focus_handle: FocusHandle) {
        self.sorted = false;
        self.insertion_history
            .push(TabStopOperation::Insert(focus_handle));
    }

    /// The container comes before every tab stop inside its group, whatever their indices.
    fn insert_container(&mut self, focus_handle: FocusHandle) {
        self.sorted = false;
        self.insertion_history
            .push(TabStopOperation::InsertContainer(focus_handle));
    }

    pub(super) fn begin_group(&mut self, tab_index: isize) {
        self.insertion_history
            .push(TabStopOperation::Group(tab_index));
    }

    pub(super) fn end_group(&mut self) {
        self.insertion_history.push(TabStopOperation::GroupEnd);
    }

    fn cover(&mut self) {
        self.sorted = false;
        self.insertion_history.push(TabStopOperation::Cover);
    }

    pub(super) fn clear(&mut self) {
        let used_history = self.insertion_history.len();
        let used_by_id = self.by_id.len();
        let used_nodes = self.nodes.len();
        self.insertion_history.clear();
        self.by_id.clear();
        self.nodes.clear();
        self.tab_stop_count = 0;
        self.sorted = false;
        shrink_vec(
            &mut self.insertion_history,
            &mut self.retention.insertion_history,
            used_history,
        );
        shrink_map(&mut self.by_id, &mut self.retention.by_id, used_by_id);
        shrink_vec(&mut self.nodes, &mut self.retention.nodes, used_nodes);
    }

    #[cfg(test)]
    fn allocated_bytes(&self) -> usize {
        self.insertion_history.capacity() * size_of::<TabStopOperation>()
            + self.by_id.capacity() * size_of::<(FocusId, usize)>()
            + self.nodes.capacity() * size_of::<TabStopNode>()
    }

    pub(super) fn next(&mut self, focused_id: Option<&FocusId>) -> Option<FocusHandle> {
        self.ensure_sorted();
        if self.tab_stop_count == 0 {
            return None;
        }
        let start = focused_id
            .and_then(|id| self.by_id.get(id))
            .map_or(0, |position| position + 1);
        let node = self.nodes[start..]
            .iter()
            .chain(&self.nodes[..start])
            .find(|node| node.tab_stop)?;
        self.focus_handle_for_order(node)
    }

    pub(super) fn prev(&mut self, focused_id: Option<&FocusId>) -> Option<FocusHandle> {
        self.ensure_sorted();
        if self.tab_stop_count == 0 {
            return None;
        }
        let end = focused_id
            .and_then(|id| self.by_id.get(id).copied())
            .unwrap_or(self.nodes.len());
        let node = self.nodes[..end]
            .iter()
            .rev()
            .chain(self.nodes[end..].iter().rev())
            .find(|node| node.tab_stop)?;
        self.focus_handle_for_order(node)
    }

    fn ensure_sorted(&mut self) {
        if self.sorted {
            return;
        }
        self.nodes.clear();
        self.by_id.clear();
        self.tab_stop_count = 0;

        let start = self
            .insertion_history
            .iter()
            .rposition(|op| matches!(op, TabStopOperation::Cover))
            .map_or(0, |index| index + 1);

        if start < self.insertion_history.len() {
            if !self.collect_ordered_nodes(start) {
                self.nodes.clear();
                if self.insertion_history[start..]
                    .iter()
                    .any(|op| matches!(op, TabStopOperation::Group(_)))
                {
                    self.sort_tree_into_nodes(start);
                } else {
                    self.sort_flat_into_nodes(start);
                }
            }

            self.by_id.reserve(self.nodes.len());
            let mut tab_stop_count = 0;
            for position in 0..self.nodes.len() {
                let node = self.nodes[position];
                let Some(focus_handle) = self
                    .insertion_history
                    .get(node.node_insertion_index)
                    .and_then(TabStopOperation::focus_handle)
                else {
                    continue;
                };
                match self.by_id.entry(focus_handle.id) {
                    Entry::Vacant(entry) => {
                        entry.insert(position);
                        tab_stop_count += usize::from(node.tab_stop);
                    }
                    Entry::Occupied(mut entry) => {
                        let latest = entry.get_mut();
                        if self.nodes[*latest].node_insertion_index < node.node_insertion_index {
                            let older = std::mem::replace(latest, position);
                            if self.nodes[older].tab_stop {
                                self.nodes[older].tab_stop = false;
                                tab_stop_count -= 1;
                            }
                            tab_stop_count += usize::from(node.tab_stop);
                        } else {
                            self.nodes[position].tab_stop = false;
                        }
                    }
                }
            }
            self.tab_stop_count = tab_stop_count;
        }
        self.sorted = true;
    }

    fn collect_ordered_nodes(&mut self, start: usize) -> bool {
        let mut parent_last = SmallVec::<[TabIndex; 8]>::new();
        let mut current_last = TabIndex::MIN;

        for (offset, op) in self.insertion_history[start..].iter().enumerate() {
            match op {
                TabStopOperation::Group(tab_index) => {
                    if current_last > *tab_index {
                        return false;
                    }
                    parent_last.push(*tab_index);
                    current_last = TabIndex::MIN;
                }
                TabStopOperation::GroupEnd => {
                    if let Some(last) = parent_last.pop() {
                        current_last = last;
                    }
                }
                TabStopOperation::Cover => {}
                TabStopOperation::Insert(handle) | TabStopOperation::InsertContainer(handle) => {
                    let tab_index = match op {
                        TabStopOperation::InsertContainer(_) => TabIndex::MIN,
                        _ => handle.tab_index,
                    };
                    if current_last > tab_index {
                        return false;
                    }
                    current_last = tab_index;
                    self.nodes.push(TabStopNode {
                        node_insertion_index: start + offset,
                        tab_stop: handle.tab_stop,
                    });
                }
            }
        }
        true
    }

    fn sort_flat_into_nodes(&mut self, start: usize) {
        let ops = &self.insertion_history[start..];
        let mut entries = Vec::with_capacity(ops.len());
        for (offset, op) in ops.iter().enumerate() {
            match op {
                TabStopOperation::Insert(handle) => {
                    entries.push((handle.tab_index, start + offset, handle.tab_stop));
                }
                TabStopOperation::InsertContainer(handle) => {
                    entries.push((TabIndex::MIN, start + offset, handle.tab_stop));
                }
                TabStopOperation::Group(_)
                | TabStopOperation::GroupEnd
                | TabStopOperation::Cover => {}
            }
        }
        entries.sort_unstable_by_key(|&(tab_index, op_index, _)| (tab_index, op_index));
        self.nodes.reserve(entries.len());
        for (_, node_insertion_index, tab_stop) in entries {
            self.nodes.push(TabStopNode {
                node_insertion_index,
                tab_stop,
            });
        }
    }

    fn sort_tree_into_nodes(&mut self, start: usize) {
        let ops = &self.insertion_history[start..];
        let mut groups = SmallVec::<[TreeGroup; 8]>::new();
        groups.push(TreeGroup::empty());
        let mut children = Vec::with_capacity(ops.len());
        let mut parent_stack = SmallVec::<[usize; 8]>::new();
        let mut current_group = 0usize;
        let mut leaf_count = 0usize;

        let push_child = |groups: &mut SmallVec<[TreeGroup; 8]>,
                          children: &mut Vec<TreeChild>,
                          parent_idx: usize,
                          tab_index: TabIndex,
                          op_index: usize,
                          kind: TreeChildKind| {
            let child_idx = children.len();
            children.push(TreeChild {
                tab_index,
                op_index,
                next_sibling: None,
                kind,
            });
            let parent = &mut groups[parent_idx];
            if parent.last_tab_index > tab_index {
                parent.needs_sort = true;
            }
            parent.last_tab_index = tab_index;
            if let Some(last_child) = parent.last_child {
                children[last_child].next_sibling = Some(child_idx);
            } else {
                parent.first_child = Some(child_idx);
            }
            parent.last_child = Some(child_idx);
        };

        for (offset, op) in ops.iter().enumerate() {
            let op_index = start + offset;
            match op {
                TabStopOperation::Group(tab_index) => {
                    let child_group = groups.len();
                    groups.push(TreeGroup::empty());
                    push_child(
                        &mut groups,
                        &mut children,
                        current_group,
                        *tab_index,
                        op_index,
                        TreeChildKind::Group(child_group),
                    );
                    parent_stack.push(current_group);
                    current_group = child_group;
                }
                TabStopOperation::GroupEnd => {
                    if let Some(parent) = parent_stack.pop() {
                        current_group = parent;
                    }
                }
                TabStopOperation::Cover => {}
                TabStopOperation::Insert(handle) | TabStopOperation::InsertContainer(handle) => {
                    let tab_index = match op {
                        TabStopOperation::InsertContainer(_) => TabIndex::MIN,
                        _ => handle.tab_index,
                    };
                    push_child(
                        &mut groups,
                        &mut children,
                        current_group,
                        tab_index,
                        op_index,
                        TreeChildKind::Leaf {
                            tab_stop: handle.tab_stop,
                        },
                    );
                    leaf_count += 1;
                }
            }
        }

        self.nodes.reserve(leaf_count);
        let mut sorted_children = Vec::new();
        let mut dfs_stack = SmallVec::<[DfsFrame; 8]>::new();
        Self::push_group_frame(0, &groups, &children, &mut sorted_children, &mut dfs_stack);

        while let Some(frame) = dfs_stack.last_mut() {
            let (op_index, kind) = match frame {
                DfsFrame::Linked(next) => {
                    let child = children[*next];
                    match child.next_sibling {
                        Some(sibling) => *next = sibling,
                        None => {
                            dfs_stack.pop();
                        }
                    }
                    (child.op_index, child.kind)
                }
                DfsFrame::Sorted { start, next, end } => {
                    if *next == *end {
                        let start = *start;
                        dfs_stack.pop();
                        sorted_children.truncate(start);
                        continue;
                    }
                    let child = sorted_children[*next];
                    *next += 1;
                    (child.op_index, child.kind)
                }
            };
            match kind {
                TreeChildKind::Leaf { tab_stop } => {
                    self.nodes.push(TabStopNode {
                        node_insertion_index: op_index,
                        tab_stop,
                    });
                }
                TreeChildKind::Group(child_group) => {
                    Self::push_group_frame(
                        child_group,
                        &groups,
                        &children,
                        &mut sorted_children,
                        &mut dfs_stack,
                    );
                }
            }
        }
    }

    fn push_group_frame(
        group_idx: usize,
        groups: &[TreeGroup],
        children: &[TreeChild],
        sorted_children: &mut Vec<SortedChild>,
        dfs_stack: &mut SmallVec<[DfsFrame; 8]>,
    ) {
        let group = &groups[group_idx];
        let Some(first_child) = group.first_child else {
            return;
        };
        if !group.needs_sort {
            dfs_stack.push(DfsFrame::Linked(first_child));
            return;
        }
        let start = sorted_children.len();
        let mut cursor = Some(first_child);
        while let Some(idx) = cursor {
            let child = children[idx];
            sorted_children.push(SortedChild {
                tab_index: child.tab_index,
                op_index: child.op_index,
                kind: child.kind,
            });
            cursor = child.next_sibling;
        }
        sorted_children[start..].sort_unstable_by_key(|child| (child.tab_index, child.op_index));
        dfs_stack.push(DfsFrame::Sorted {
            start,
            next: start,
            end: sorted_children.len(),
        });
    }

    pub(super) fn apply(&mut self, op: &TabStopOperation) {
        match op {
            TabStopOperation::Insert(focus_handle) => self.insert(focus_handle.clone()),
            TabStopOperation::InsertContainer(focus_handle) => {
                self.insert_container(focus_handle.clone())
            }
            TabStopOperation::Group(tab_index) => self.begin_group(*tab_index),
            TabStopOperation::GroupEnd => self.end_group(),
            TabStopOperation::Cover => self.cover(),
        }
    }

    pub(super) fn tab_stop_count(&mut self) -> usize {
        if !self.sorted {
            self.by_id.clear();
            let mut count = 0;
            for (index, op) in self.insertion_history.iter().enumerate().rev() {
                if matches!(op, TabStopOperation::Cover) {
                    break;
                }
                if let Some(handle) = op.focus_handle()
                    && self.by_id.insert(handle.id, index).is_none()
                    && handle.tab_stop
                {
                    count += 1;
                }
            }
            return count;
        }
        self.tab_stop_count
    }

    fn focus_handle_for_order(&self, order: &TabStopNode) -> Option<FocusHandle> {
        let handle = self.insertion_history[order.node_insertion_index].focus_handle();
        debug_assert!(
            handle.is_some(),
            "The order node did not correspond to an element, this is a GPUI bug"
        );
        handle.cloned()
    }

    #[cfg(test)]
    pub(super) fn snapshot(
        &self,
        focus_index: impl Fn(FocusId) -> Option<usize>,
    ) -> Vec<TabStopSnapshot> {
        self.insertion_history
            .iter()
            .map(|op| match op {
                TabStopOperation::Insert(handle) | TabStopOperation::InsertContainer(handle) => {
                    TabStopSnapshot::Insert(
                        focus_index(handle.id),
                        handle.tab_index,
                        handle.tab_stop,
                    )
                }
                TabStopOperation::Group(index) => TabStopSnapshot::Group(*index),
                TabStopOperation::GroupEnd => TabStopSnapshot::End,
                TabStopOperation::Cover => TabStopSnapshot::Cover,
            })
            .collect()
    }
}

#[cfg(test)]
#[derive(Debug, PartialEq)]
pub(crate) enum TabStopSnapshot {
    Group(isize),
    End,
    Cover,
    Insert(Option<usize>, isize, bool),
}

#[cfg(test)]
mod tests {
    use itertools::Itertools as _;

    use super::{TabStopMap, TabStopOperation};
    use crate::{FocusHandle, FocusId, focus::FocusRegistry};

    #[test]
    fn test_tab_handles() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();

        let focus_handles = [
            focus_map.allocate().tab_stop(true).tab_index(0),
            focus_map.allocate().tab_stop(true).tab_index(1),
            focus_map.allocate().tab_stop(true).tab_index(1),
            focus_map.allocate(),
            focus_map.allocate().tab_index(2),
            focus_map.allocate().tab_stop(true).tab_index(0),
            focus_map.allocate().tab_stop(true).tab_index(2),
        ];

        for handle in focus_handles.iter() {
            tab_index_map.insert(handle.clone());
        }
        let expected = [
            focus_handles[0].clone(),
            focus_handles[5].clone(),
            focus_handles[1].clone(),
            focus_handles[2].clone(),
            focus_handles[6].clone(),
        ];

        let mut prev = None;
        let mut found = vec![];
        for _ in 0..expected.len() {
            let handle = tab_index_map.next(prev.as_ref()).unwrap();
            prev = Some(handle.id);
            found.push(handle.id);
        }

        assert_eq!(
            found,
            expected.iter().map(|handle| handle.id).collect::<Vec<_>>()
        );

        // Select first tab index if no handle is currently focused.
        assert_eq!(tab_index_map.next(None), Some(expected[0].clone()));
        // Select last tab index if no handle is currently focused.
        assert_eq!(tab_index_map.prev(None), expected.last().cloned(),);

        assert_eq!(
            tab_index_map.next(Some(&expected[0].id)),
            Some(expected[1].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[1].id)),
            Some(expected[2].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[2].id)),
            Some(expected[3].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[3].id)),
            Some(expected[4].clone())
        );
        assert_eq!(
            tab_index_map.next(Some(&expected[4].id)),
            Some(expected[0].clone())
        );

        // prev
        assert_eq!(tab_index_map.prev(None), Some(expected[4].clone()));
        assert_eq!(
            tab_index_map.prev(Some(&expected[0].id)),
            Some(expected[4].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[1].id)),
            Some(expected[0].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[2].id)),
            Some(expected[1].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[3].id)),
            Some(expected[2].clone())
        );
        assert_eq!(
            tab_index_map.prev(Some(&expected[4].id)),
            Some(expected[3].clone())
        );
    }

    #[test]
    fn test_tab_non_stop_filtering() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();

        // Check that we can query next from a non-stop tab
        let tab_non_stop_1 = focus_map.allocate().tab_stop(false).tab_index(1);
        let tab_stop_2 = focus_map.allocate().tab_stop(true).tab_index(2);
        tab_index_map.insert(tab_non_stop_1.clone());
        tab_index_map.insert(tab_stop_2.clone());
        let result = tab_index_map.next(Some(&tab_non_stop_1.id)).unwrap();
        assert_eq!(result.id, tab_stop_2.id);

        // Check that we skip over non-stop tabs
        let tab_stop_0 = focus_map.allocate().tab_stop(true).tab_index(0);
        let tab_non_stop_0 = focus_map.allocate().tab_stop(false).tab_index(0);
        tab_index_map.insert(tab_stop_0.clone());
        tab_index_map.insert(tab_non_stop_0);
        let result = tab_index_map.next(Some(&tab_stop_0.id)).unwrap();
        assert_eq!(result.id, tab_stop_2.id);
    }

    #[must_use]
    struct TabStopMapTest {
        tab_map: TabStopMap,
        focus_map: FocusRegistry,
        expected: Vec<(usize, FocusId)>,
    }

    impl TabStopMapTest {
        #[must_use]
        fn new() -> Self {
            Self {
                tab_map: TabStopMap::default(),
                focus_map: FocusRegistry::default(),
                expected: Vec::default(),
            }
        }

        #[must_use]
        fn tab_non_stop(mut self, index: isize) -> Self {
            let handle = self.focus_map.allocate().tab_stop(false).tab_index(index);
            self.tab_map.insert(handle);
            self
        }

        #[must_use]
        fn tab_stop(mut self, index: isize, expected: usize) -> Self {
            let handle = self.focus_map.allocate().tab_stop(true).tab_index(index);
            self.expected.push((expected, handle.id));
            self.tab_map.insert(handle);
            self.expected.sort_by_key(|(expected, _)| *expected);
            self
        }

        #[must_use]
        fn tab_group(mut self, tab_index: isize, children: impl FnOnce(Self) -> Self) -> Self {
            self.tab_map.begin_group(tab_index);
            self = children(self);
            self.tab_map.end_group();
            self
        }

        fn traverse_tab_map(
            &mut self,
            traverse: impl Fn(&mut TabStopMap, Option<&FocusId>) -> Option<FocusHandle>,
        ) -> Vec<FocusId> {
            let mut last_focus_id = None;
            let mut found = vec![];
            for _ in 0..self.expected.len() {
                let handle = traverse(&mut self.tab_map, last_focus_id.as_ref()).unwrap();
                last_focus_id = Some(handle.id);
                found.push(handle.id);
            }
            found
        }

        fn assert(mut self) {
            let mut expected = self.expected.iter().map(|(_, id)| *id).collect_vec();

            // Check next order
            let forward_found = self.traverse_tab_map(|tab_map, prev| tab_map.next(prev));
            assert_eq!(forward_found, expected);

            // Test overflow. Last to first
            assert_eq!(
                self.tab_map
                    .next(forward_found.last())
                    .map(|handle| handle.id),
                expected.first().cloned()
            );

            // Check previous order
            let reversed_found = self.traverse_tab_map(|tab_map, prev| tab_map.prev(prev));
            expected.reverse();
            assert_eq!(reversed_found, expected);

            // Test overflow. First to last
            assert_eq!(
                self.tab_map
                    .prev(reversed_found.last())
                    .map(|handle| handle.id),
                expected.first().cloned(),
            );
        }
    }

    #[test]
    fn test_deep_groups_duplicates_and_cover_match_path_order() {
        use gpui_util::collections::FxHashMap;

        fn reference_order(ops: &[TabStopOperation]) -> (Vec<FocusId>, usize) {
            let mut group_path: Vec<(isize, usize)> = Vec::new();
            let mut entries: Vec<(Vec<(isize, usize)>, usize, FocusId, bool)> = Vec::new();
            for (index, op) in ops.iter().enumerate() {
                match op {
                    TabStopOperation::Group(tab_index) => group_path.push((*tab_index, index)),
                    TabStopOperation::GroupEnd => {
                        group_path.pop();
                    }
                    TabStopOperation::Cover => {
                        entries.clear();
                        group_path.clear();
                    }
                    TabStopOperation::Insert(handle)
                    | TabStopOperation::InsertContainer(handle) => {
                        let tab_index = match op {
                            TabStopOperation::InsertContainer(_) => isize::MIN,
                            _ => handle.tab_index,
                        };
                        let mut path = group_path.clone();
                        path.push((tab_index, index));
                        entries.push((path, index, handle.id, handle.tab_stop));
                    }
                }
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            let mut latest_by_id: FxHashMap<FocusId, usize> = FxHashMap::default();
            for (pos, entry) in entries.iter().enumerate() {
                latest_by_id
                    .entry(entry.2)
                    .and_modify(|latest| {
                        if entries[*latest].1 < entry.1 {
                            *latest = pos;
                        }
                    })
                    .or_insert(pos);
            }
            let active: Vec<FocusId> = entries
                .iter()
                .enumerate()
                .filter(|(pos, entry)| latest_by_id.get(&entry.2) == Some(pos) && entry.3)
                .map(|(_, entry)| entry.2)
                .collect();
            let count = active.len();
            (active, count)
        }

        assert!(size_of::<super::TabStopNode>() <= 16);

        let registry = FocusRegistry::default();
        let handles: Vec<FocusHandle> = (0..12).map(|_| registry.allocate()).collect();

        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u64 = || {
            seed ^= seed >> 12;
            seed ^= seed << 25;
            seed ^= seed >> 27;
            seed.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };

        for case in 0..128 {
            let ordered_only = case % 4 == 0;
            let op_count = 1 + (next_u64() as usize % 64);
            let mut ops = Vec::with_capacity(op_count);
            for _ in 0..op_count {
                let roll = next_u64() % 100;
                if roll < 22 {
                    let ti = if ordered_only {
                        0
                    } else {
                        match next_u64() % 8 {
                            0 => isize::MIN,
                            1 => isize::MAX,
                            2 => -5,
                            _ => (next_u64() % 7) as isize - 2,
                        }
                    };
                    ops.push(TabStopOperation::Group(ti));
                } else if roll < 38 {
                    ops.push(TabStopOperation::GroupEnd);
                } else if roll < 44 {
                    ops.push(TabStopOperation::Cover);
                } else {
                    let handle_idx = next_u64() as usize % handles.len();
                    let tab_stop = next_u64() % 3 != 0;
                    let ti = if ordered_only {
                        0
                    } else {
                        match next_u64() % 8 {
                            0 => isize::MIN,
                            1 => isize::MAX,
                            2 => -3,
                            _ => (next_u64() % 7) as isize - 2,
                        }
                    };
                    let handle = handles[handle_idx].clone().tab_stop(tab_stop).tab_index(ti);
                    if roll < 54 {
                        ops.push(TabStopOperation::InsertContainer(handle));
                    } else {
                        ops.push(TabStopOperation::Insert(handle));
                    }
                }
            }

            let (expected_forward, expected_count) = reference_order(&ops);
            let mut map = TabStopMap::default();
            for op in &ops {
                map.apply(op);
            }
            assert_eq!(
                map.tab_stop_count(),
                expected_count,
                "unsorted count case {case}"
            );

            if expected_forward.is_empty() {
                assert_eq!(map.next(None), None, "case {case}");
                assert_eq!(map.prev(None), None, "case {case}");
            } else {
                let mut forward = Vec::with_capacity(expected_forward.len());
                let mut current = None;
                for _ in 0..expected_forward.len() {
                    let next = map.next(current.as_ref()).expect("expected next handle");
                    forward.push(next.id);
                    current = Some(next.id);
                }
                assert_eq!(forward, expected_forward, "forward order case {case}");
                assert_eq!(
                    map.next(forward.last()).map(|h| h.id),
                    expected_forward.first().copied(),
                    "forward wrap case {case}"
                );

                let mut backward = Vec::with_capacity(expected_forward.len());
                let mut current = None;
                for _ in 0..expected_forward.len() {
                    let prev = map.prev(current.as_ref()).expect("expected prev handle");
                    backward.push(prev.id);
                    current = Some(prev.id);
                }
                let mut expected_backward = expected_forward;
                expected_backward.reverse();
                assert_eq!(backward, expected_backward, "backward order case {case}");
                assert_eq!(
                    map.prev(backward.last()).map(|h| h.id),
                    expected_backward.first().copied(),
                    "backward wrap case {case}"
                );
            }
            assert_eq!(
                map.tab_stop_count(),
                expected_count,
                "sorted count case {case}"
            );
        }
    }

    #[test]
    fn test_insert_after_sorting() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let second = focus_map.allocate().tab_stop(true).tab_index(1);
        let first = focus_map.allocate().tab_stop(true).tab_index(0);

        tab_index_map.insert(second.clone());
        assert_eq!(tab_index_map.next(None), Some(second.clone()));

        tab_index_map.insert(first.clone());
        assert_eq!(tab_index_map.tab_stop_count(), 2);
        assert_eq!(tab_index_map.next(None), Some(first.clone()));
        assert_eq!(tab_index_map.tab_stop_count(), 2);
        assert_eq!(tab_index_map.next(Some(&first.id)), Some(second.clone()));
        assert_eq!(tab_index_map.prev(Some(&first.id)), Some(second.clone()));

        tab_index_map.insert(first.tab_stop(false));
        assert_eq!(tab_index_map.tab_stop_count(), 1);
        assert_eq!(tab_index_map.next(None), Some(second));
        assert_eq!(tab_index_map.tab_stop_count(), 1);
    }

    #[test]
    fn test_cover_removes_previous_tab_stops_from_navigation() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let covered = focus_map.allocate().tab_stop(true).tab_index(1);
        let first = focus_map.allocate().tab_stop(true).tab_index(0);
        let last = focus_map.allocate().tab_stop(true).tab_index(2);

        tab_index_map.begin_group(1);
        tab_index_map.begin_group(2);
        tab_index_map.insert(covered.clone());
        tab_index_map.apply(&TabStopOperation::Cover);
        tab_index_map.insert(first.clone());
        tab_index_map.insert(last.clone());
        tab_index_map.end_group();

        assert_eq!(
            tab_index_map
                .next(Some(&covered.id))
                .map(|handle| handle.id),
            Some(first.id)
        );
        assert_eq!(
            tab_index_map
                .prev(Some(&covered.id))
                .map(|handle| handle.id),
            Some(last.id)
        );
    }

    #[test]
    fn test_cover_with_no_tab_stops_returns_none() {
        let focus_map = FocusRegistry::default();
        let mut tab_index_map = TabStopMap::default();
        let covered = focus_map.allocate().tab_stop(true).tab_index(1);

        tab_index_map.insert(covered.clone());
        tab_index_map.apply(&TabStopOperation::Cover);

        assert_eq!(tab_index_map.next(Some(&covered.id)), None);
        assert_eq!(tab_index_map.prev(Some(&covered.id)), None);
    }

    #[test]
    fn test_with_disabled_tab_stop() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_non_stop(1)
            .tab_stop(2, 1)
            .tab_stop(3, 2)
            .assert();
    }

    #[test]
    fn test_with_multiple_disabled_tab_stops() {
        TabStopMapTest::new()
            .tab_non_stop(0)
            .tab_stop(1, 0)
            .tab_non_stop(3)
            .tab_stop(3, 1)
            .tab_non_stop(4)
            .assert();
    }

    #[test]
    fn test_tab_group_functionality() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(0, 1)
            .tab_group(2, |t| t.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(3, 4)
            .tab_stop(4, 5)
            .assert()
    }

    #[test]
    fn test_sibling_groups() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |test| test.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(3, 4)
            .tab_stop(4, 5)
            .tab_group(6, |test| test.tab_stop(0, 6).tab_stop(1, 7))
            .tab_stop(7, 8)
            .tab_stop(8, 9)
            .assert();
    }

    #[test]
    fn test_equal_tab_indices_keep_insertion_order() {
        TabStopMapTest::new()
            .tab_group(0, |t| t.tab_stop(0, 0).tab_stop(1, 1))
            .tab_group(0, |t| t.tab_stop(0, 2).tab_stop(1, 3))
            .tab_stop(0, 4)
            .assert();
    }

    #[test]
    fn test_nested_group() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |t| {
                t.tab_group(0, |t| t.tab_stop(0, 2).tab_stop(1, 3))
                    .tab_stop(1, 4)
            })
            .tab_stop(3, 5)
            .tab_stop(4, 6)
            .assert();
    }

    #[test]
    fn test_sibling_nested_groups() {
        TabStopMapTest::new()
            .tab_stop(0, 0)
            .tab_stop(1, 1)
            .tab_group(2, |builder| {
                builder
                    .tab_stop(0, 2)
                    .tab_stop(2, 5)
                    .tab_group(1, |builder| builder.tab_stop(0, 3).tab_stop(1, 4))
                    .tab_group(3, |builder| builder.tab_stop(0, 6).tab_stop(1, 7))
            })
            .tab_stop(3, 8)
            .tab_stop(4, 9)
            .assert();
    }

    #[test]
    fn test_sibling_nested_groups_out_of_order() {
        TabStopMapTest::new()
            .tab_stop(9, 9)
            .tab_stop(8, 8)
            .tab_group(7, |builder| {
                builder
                    .tab_stop(0, 2)
                    .tab_stop(2, 5)
                    .tab_group(3, |builder| builder.tab_stop(1, 7).tab_stop(0, 6))
                    .tab_group(1, |builder| builder.tab_stop(0, 3).tab_stop(1, 4))
            })
            .tab_stop(3, 0)
            .tab_stop(4, 1)
            .assert();
    }

    #[test]
    fn buffers_shrink_after_sustained_low_usage() {
        let registry = FocusRegistry::default();
        let handles: Vec<_> = (0..2_000)
            .map(|_| registry.allocate().tab_stop(true))
            .collect();
        let mut map = TabStopMap::default();
        for handle in &handles {
            map.insert(handle.clone());
        }
        assert!(map.next(None).is_some());
        let peak_bytes = map.allocated_bytes();
        assert!(peak_bytes > 100 * 1024, "expected large peak: {peak_bytes}");

        map.clear();
        for _ in 0..63 {
            map.insert(handles[0].clone());
            map.clear();
            assert_eq!(map.allocated_bytes(), peak_bytes);
        }

        map.insert(handles[0].clone());
        map.clear();
        let shrunk_bytes = map.allocated_bytes();
        assert!(
            shrunk_bytes <= 16 * 1024,
            "expected buffers to shrink from {peak_bytes}, got {shrunk_bytes}"
        );
        map.insert(handles[0].clone());
        map.insert(handles[1].clone());
        assert_eq!(map.next(None).as_ref().map(|h| h.id), Some(handles[0].id));
        assert_eq!(
            map.next(Some(&handles[0].id)).as_ref().map(|h| h.id),
            Some(handles[1].id)
        );
    }
}
