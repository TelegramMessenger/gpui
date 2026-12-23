use super::*;
use heapless::Vec as ArrayVec;
use std::{cmp::Ordering, sync::Arc};

#[derive(Clone)]
struct StackEntry<'a, T: Item, D> {
    tree: &'a SumTree<T>,
    index: u32,
    position: D,
}

impl<'a, T: Item, D> StackEntry<'a, T, D> {
    #[inline]
    fn index(&self) -> usize {
        self.index as usize
    }
}

impl<T: Item + fmt::Debug, D: fmt::Debug> fmt::Debug for StackEntry<'_, T, D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StackEntry")
            .field("index", &self.index)
            .field("position", &self.position)
            .finish()
    }
}

#[derive(Clone)]
pub struct Cursor<'a, 'b, T: Item, D> {
    tree: &'a SumTree<T>,
    stack: ArrayVec<StackEntry<'a, T, D>, 16, u8>,
    pub position: D,
    did_seek: bool,
    at_end: bool,
    cx: <T::Summary as Summary>::Context<'b>,
}

impl<T: Item + fmt::Debug, D: fmt::Debug> fmt::Debug for Cursor<'_, '_, T, D>
where
    T::Summary: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cursor")
            .field("tree", &self.tree)
            .field("stack", &self.stack)
            .field("position", &self.position)
            .field("did_seek", &self.did_seek)
            .field("at_end", &self.at_end)
            .finish()
    }
}

pub struct Iter<'a, T: Item> {
    root: Option<&'a SumTree<T>>,
    stack: ArrayVec<&'a [SumTree<T>], 16, u8>,
    items: &'a [T],
}

impl<'a, 'b, T, D> Cursor<'a, 'b, T, D>
where
    T: Item,
    D: Dimension<'a, T::Summary>,
{
    pub fn new(tree: &'a SumTree<T>, cx: <T::Summary as Summary>::Context<'b>) -> Self {
        Self {
            tree,
            stack: ArrayVec::new(),
            position: D::zero(cx),
            did_seek: false,
            at_end: tree.is_empty(),
            cx,
        }
    }

    pub fn reset(&mut self) {
        self.did_seek = false;
        self.at_end = self.tree.is_empty();
        self.stack.clear();
        self.position = D::zero(self.cx);
    }

    pub fn start(&self) -> &D {
        &self.position
    }

    #[track_caller]
    pub fn end(&self) -> D {
        if let Some(item_summary) = self.item_summary() {
            let mut end = self.start().clone();
            end.add_summary(item_summary, self.cx);
            end
        } else {
            self.start().clone()
        }
    }

    /// Item is None, when the list is empty, or this cursor is at the end of the list.
    #[track_caller]
    pub fn item(&self) -> Option<&'a T> {
        self.assert_did_seek();
        if let Some(entry) = self.stack.last() {
            match *entry.tree.0 {
                Node::Leaf { ref items, .. } => {
                    if entry.index() == items.len() {
                        None
                    } else {
                        Some(&items[entry.index()])
                    }
                }
                _ => unreachable!(),
            }
        } else {
            None
        }
    }

    #[track_caller]
    pub fn item_summary(&self) -> Option<&'a T::Summary> {
        self.assert_did_seek();
        if let Some(entry) = self.stack.last() {
            match *entry.tree.0 {
                Node::Leaf {
                    ref item_summaries, ..
                } => {
                    if entry.index() == item_summaries.len() {
                        None
                    } else {
                        Some(&item_summaries[entry.index()])
                    }
                }
                _ => unreachable!(),
            }
        } else {
            None
        }
    }

    #[track_caller]
    pub fn next_item(&self) -> Option<&'a T> {
        self.assert_did_seek();
        if let Some(entry) = self.stack.last() {
            if entry.index() == entry.tree.0.items().len() - 1 {
                if let Some(next_leaf) = self.next_leaf() {
                    Some(next_leaf.0.items().first().unwrap())
                } else {
                    None
                }
            } else {
                match *entry.tree.0 {
                    Node::Leaf { ref items, .. } => Some(&items[entry.index() + 1]),
                    _ => unreachable!(),
                }
            }
        } else if self.at_end {
            None
        } else {
            self.tree.first()
        }
    }

    #[track_caller]
    fn next_leaf(&self) -> Option<&'a SumTree<T>> {
        for entry in self.stack.iter().rev().skip(1) {
            if entry.index() < entry.tree.0.child_trees().len() - 1 {
                match *entry.tree.0 {
                    Node::Internal {
                        ref child_trees, ..
                    } => return Some(child_trees[entry.index() + 1].leftmost_leaf()),
                    Node::Leaf { .. } => unreachable!(),
                };
            }
        }
        None
    }

    #[track_caller]
    pub fn prev_item(&self) -> Option<&'a T> {
        self.assert_did_seek();
        if let Some(entry) = self.stack.last() {
            if entry.index() == 0 {
                if let Some(prev_leaf) = self.prev_leaf() {
                    Some(prev_leaf.0.items().last().unwrap())
                } else {
                    None
                }
            } else {
                match *entry.tree.0 {
                    Node::Leaf { ref items, .. } => Some(&items[entry.index() - 1]),
                    _ => unreachable!(),
                }
            }
        } else if self.at_end {
            self.tree.last()
        } else {
            None
        }
    }

    #[track_caller]
    fn prev_leaf(&self) -> Option<&'a SumTree<T>> {
        for entry in self.stack.iter().rev().skip(1) {
            if entry.index() != 0 {
                match *entry.tree.0 {
                    Node::Internal {
                        ref child_trees, ..
                    } => return Some(child_trees[entry.index() - 1].rightmost_leaf()),
                    Node::Leaf { .. } => unreachable!(),
                };
            }
        }
        None
    }

    #[track_caller]
    pub fn prev(&mut self) {
        self.search_backward(|_| true)
    }

    #[track_caller]
    pub fn search_backward<F>(&mut self, mut filter_node: F)
    where
        F: FnMut(&T::Summary) -> bool,
    {
        if !self.did_seek {
            self.did_seek = true;
            self.at_end = true;
        }

        if self.at_end {
            self.position = D::zero(self.cx);
            self.at_end = self.tree.is_empty();
            if self.tree.is_empty() {
                return;
            }
            self.stack
                .push(StackEntry {
                    tree: self.tree,
                    index: self.tree.0.child_summaries().len() as u32,
                    position: D::zero(self.cx),
                })
                .unwrap_oob();
        }

        while let Some((entry, parents)) = self.stack.split_last_mut() {
            let search_end = entry.index();
            if search_end == 0 {
                self.stack.pop();
                continue;
            }

            let tree = entry.tree;
            let (child_summaries, child_trees) = match tree.0.as_ref() {
                Node::Internal {
                    child_summaries,
                    child_trees,
                    ..
                } => (child_summaries.as_slice(), Some(child_trees.as_slice())),
                Node::Leaf { item_summaries, .. } => (item_summaries.as_slice(), None),
            };

            let Some(matched_index) = child_summaries[..search_end]
                .iter()
                .rposition(&mut filter_node)
            else {
                self.stack.pop();
                continue;
            };

            let mut position = match parents.last() {
                Some(parent) => parent.position.clone(),
                None => D::zero(self.cx),
            };
            for summary in &child_summaries[..matched_index] {
                position.add_summary(summary, self.cx);
            }

            entry.index = matched_index as u32;
            entry.position = position.clone();
            self.position = position;

            if let Some(child_trees) = child_trees {
                let child = &child_trees[matched_index];
                self.stack
                    .push(StackEntry {
                        position: D::zero(self.cx),
                        tree: child,
                        index: child.0.child_summaries().len() as u32,
                    })
                    .unwrap_oob();
            } else {
                return;
            }
        }

        self.position = D::zero(self.cx);
    }

    #[track_caller]
    pub fn next(&mut self) {
        self.search_forward(|_| true)
    }

    #[track_caller]
    pub fn search_forward<F>(&mut self, mut filter_node: F)
    where
        F: FnMut(&T::Summary) -> bool,
    {
        let mut descend = false;

        if self.stack.is_empty() {
            if !self.at_end {
                self.stack
                    .push(StackEntry {
                        tree: self.tree,
                        index: 0,
                        position: D::zero(self.cx),
                    })
                    .unwrap_oob();
                descend = true;
            }
            self.did_seek = true;
        }

        while !self.stack.is_empty() {
            let new_subtree = {
                let entry = self.stack.last_mut().unwrap();
                match entry.tree.0.as_ref() {
                    Node::Internal {
                        child_trees,
                        child_summaries,
                        ..
                    } => {
                        if !descend {
                            entry.index += 1;
                            entry.position = self.position.clone();
                        }

                        while entry.index() < child_summaries.len() {
                            let next_summary = &child_summaries[entry.index()];
                            if filter_node(next_summary) {
                                break;
                            } else {
                                entry.index += 1;
                                entry.position.add_summary(next_summary, self.cx);
                                self.position.add_summary(next_summary, self.cx);
                            }
                        }

                        child_trees.get(entry.index())
                    }
                    Node::Leaf { item_summaries, .. } => {
                        if !descend {
                            let item_summary = &item_summaries[entry.index()];
                            entry.index += 1;
                            entry.position.add_summary(item_summary, self.cx);
                            self.position.add_summary(item_summary, self.cx);
                        }

                        loop {
                            if let Some(next_item_summary) = item_summaries.get(entry.index()) {
                                if filter_node(next_item_summary) {
                                    return;
                                } else {
                                    entry.index += 1;
                                    entry.position.add_summary(next_item_summary, self.cx);
                                    self.position.add_summary(next_item_summary, self.cx);
                                }
                            } else {
                                break None;
                            }
                        }
                    }
                }
            };

            if let Some(subtree) = new_subtree {
                descend = true;
                self.stack
                    .push(StackEntry {
                        tree: subtree,
                        index: 0,
                        position: self.position.clone(),
                    })
                    .unwrap_oob();
            } else {
                descend = false;
                self.stack.pop();
            }
        }

        self.at_end = self.stack.is_empty();
        debug_assert!(self.stack.is_empty() || self.stack.last().unwrap().tree.0.is_leaf());
    }

    #[track_caller]
    fn assert_did_seek(&self) {
        assert!(
            self.did_seek,
            "Must call `seek`, `next` or `prev` before calling this method"
        );
    }

    pub fn did_seek(&self) -> bool {
        self.did_seek
    }
}

impl<'a, 'b, T, D> Cursor<'a, 'b, T, D>
where
    T: Item,
    D: Dimension<'a, T::Summary>,
{
    /// Returns whether we found the item you were seeking for.
    #[track_caller]
    pub fn seek<Target>(&mut self, pos: &Target, bias: Bias) -> bool
    where
        Target: SeekTarget<'a, T::Summary, D>,
    {
        self.reset();
        self.seek_internal(pos, bias, &mut ());
        self.at_target(pos, bias)
    }

    /// Returns whether we found the item you were seeking for.
    ///
    /// # Panics
    ///
    /// If we did not seek before, use seek instead in that case.
    #[track_caller]
    pub fn seek_forward<Target>(&mut self, pos: &Target, bias: Bias) -> bool
    where
        Target: SeekTarget<'a, T::Summary, D>,
    {
        self.seek_internal(pos, bias, &mut ());
        self.at_target(pos, bias)
    }

    /// Advances the cursor and returns traversed items as a tree.
    #[track_caller]
    pub fn slice<Target>(&mut self, end: &Target, bias: Bias) -> SumTree<T>
    where
        Target: SeekTarget<'a, T::Summary, D>,
    {
        let mut slice = SliceSeekAggregate::new();
        self.seek_internal(end, bias, &mut slice);
        slice.finish(self.cx)
    }

    #[track_caller]
    pub fn suffix(&mut self) -> SumTree<T> {
        self.slice(&End::new(), Bias::Right)
    }

    #[track_caller]
    pub fn summary<Target, Output>(&mut self, end: &Target, bias: Bias) -> Output
    where
        Target: SeekTarget<'a, T::Summary, D>,
        Output: Dimension<'a, T::Summary>,
    {
        let mut summary = SummarySeekAggregate(Output::zero(self.cx));
        self.seek_internal(end, bias, &mut summary);
        summary.0
    }

    #[inline]
    #[track_caller]
    fn at_target<Target>(&self, target: &Target, bias: Bias) -> bool
    where
        Target: SeekTarget<'a, T::Summary, D>,
    {
        let mut end = self.position.clone();
        if bias == Bias::Left
            && let Some(summary) = self.item_summary()
        {
            end.add_summary(summary, self.cx);
        }

        target.cmp(&end, self.cx) == Ordering::Equal
    }

    #[inline]
    #[track_caller]
    fn seek_internal<Target, Aggregate>(
        &mut self,
        target: &Target,
        bias: Bias,
        aggregate: &mut Aggregate,
    ) where
        Target: SeekTarget<'a, T::Summary, D>,
        Aggregate: SeekAggregate<'a, T>,
    {
        assert!(
            target.cmp(&self.position, self.cx).is_ge(),
            "cannot seek backward",
        );

        if self.stack.is_empty() {
            if !self.at_end {
                self.stack
                    .push(StackEntry {
                        tree: self.tree,
                        index: 0,
                        position: D::zero(self.cx),
                    })
                    .unwrap_oob();
            }
            self.did_seek = true;
        }

        let mut ascending = false;
        'outer: while let Some(entry) = self.stack.last_mut() {
            match *entry.tree.0 {
                Node::Internal {
                    ref child_summaries,
                    ref child_trees,
                    ..
                } => {
                    let start_index = entry.index() + usize::from(ascending);
                    let mut index = start_index;

                    for (child_tree, child_summary) in child_trees[start_index..]
                        .iter()
                        .zip(&child_summaries[start_index..])
                    {
                        let mut child_end = self.position.clone();
                        child_end.add_summary(child_summary, self.cx);

                        let comparison = target.cmp(&child_end, self.cx);
                        if comparison == Ordering::Greater
                            || (comparison == Ordering::Equal && bias == Bias::Right)
                        {
                            self.position = child_end;
                            aggregate.push_tree(child_tree, child_summary, self.cx);
                            index += 1;
                        } else {
                            if Aggregate::COLLECT_SLICES && index > start_index {
                                aggregate.end_tree_slice(
                                    &child_trees[start_index..index],
                                    &child_summaries[start_index..index],
                                    None,
                                    ascending,
                                    self.cx,
                                );
                            }
                            entry.index = index as u32;
                            entry.position = self.position.clone();
                            self.stack
                                .push(StackEntry {
                                    tree: child_tree,
                                    index: 0,
                                    position: self.position.clone(),
                                })
                                .unwrap_oob();
                            ascending = false;
                            continue 'outer;
                        }
                    }

                    if Aggregate::COLLECT_SLICES && index > start_index {
                        if start_index == 0 {
                            aggregate.end_tree_slice(
                                std::slice::from_ref(entry.tree),
                                std::slice::from_ref(entry.tree.summary()),
                                None,
                                ascending,
                                self.cx,
                            );
                        } else {
                            let whole_parent = (ascending && entry.index() == 0)
                                .then_some((entry.tree, &child_trees[0]));
                            aggregate.end_tree_slice(
                                &child_trees[start_index..index],
                                &child_summaries[start_index..index],
                                whole_parent,
                                ascending,
                                self.cx,
                            );
                        }
                    }
                }
                Node::Leaf {
                    ref items,
                    ref item_summaries,
                    ..
                } => {
                    let start_index = entry.index();
                    let mut index = start_index;
                    for (item, item_summary) in items[start_index..]
                        .iter()
                        .zip(&item_summaries[start_index..])
                    {
                        let mut child_end = self.position.clone();
                        child_end.add_summary(item_summary, self.cx);

                        let comparison = target.cmp(&child_end, self.cx);
                        if comparison == Ordering::Greater
                            || (comparison == Ordering::Equal && bias == Bias::Right)
                        {
                            self.position = child_end;
                            aggregate.push_item(item, item_summary, self.cx);
                            index += 1;
                        } else {
                            if Aggregate::COLLECT_SLICES && index > start_index {
                                aggregate.end_leaf_slice(
                                    entry.tree,
                                    &items[start_index..index],
                                    &item_summaries[start_index..index],
                                    false,
                                    self.cx,
                                );
                            }
                            entry.index = index as u32;
                            break 'outer;
                        }
                    }

                    if Aggregate::COLLECT_SLICES && index > start_index {
                        aggregate.end_leaf_slice(
                            entry.tree,
                            &items[start_index..index],
                            &item_summaries[start_index..index],
                            start_index == 0,
                            self.cx,
                        );
                    }
                }
            }

            self.stack.pop();
            ascending = true;
        }

        self.at_end = self.stack.is_empty();
        debug_assert!(self.stack.is_empty() || self.stack.last().unwrap().tree.0.is_leaf());
    }
}

impl<'a, T: Item> Iter<'a, T> {
    pub(crate) fn new(tree: &'a SumTree<T>) -> Self {
        Self {
            root: Some(tree),
            stack: Default::default(),
            items: &[],
        }
    }
}

impl<'a, T: Item> Iterator for Iter<'a, T> {
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some((item, rest)) = self.items.split_first() {
                self.items = rest;
                return Some(item);
            }
            let tree = if let Some(children) = self.stack.last_mut() {
                let Some((child, rest)) = children.split_first() else {
                    self.stack.pop();
                    continue;
                };
                *children = rest;
                child
            } else {
                self.root.take()?
            };
            match tree.0.as_ref() {
                Node::Internal { child_trees, .. } => self.stack.push(child_trees).unwrap_oob(),
                Node::Leaf { items, .. } => self.items = items,
            }
        }
    }

    fn last(self) -> Option<Self::Item> {
        if let Some(root) = self.root {
            return root.last();
        }
        match self.stack.iter().find_map(|children| children.last()) {
            Some(tree) => tree.last(),
            None => self.items.last(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if let Some(root) = self.root {
            return (root.0.child_summaries().len(), None);
        }
        match self.stack.last() {
            Some(children) => (self.items.len() + children.len(), None),
            None => self.items.iter().size_hint(),
        }
    }
}

impl<'a, 'b, T: Item, D> Iterator for Cursor<'a, 'b, T, D>
where
    D: Dimension<'a, T::Summary>,
{
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.did_seek {
            self.next();
        }

        if let Some(item) = self.item() {
            self.next();
            Some(item)
        } else {
            None
        }
    }
}

pub struct FilterCursor<'a, 'b, F, T: Item, D> {
    cursor: Cursor<'a, 'b, T, D>,
    filter_node: F,
}

impl<'a, 'b, F, T: Item, D> FilterCursor<'a, 'b, F, T, D>
where
    F: FnMut(&T::Summary) -> bool,
    T: Item,
    D: Dimension<'a, T::Summary>,
{
    pub fn new(
        tree: &'a SumTree<T>,
        cx: <T::Summary as Summary>::Context<'b>,
        filter_node: F,
    ) -> Self {
        let cursor = tree.cursor::<D>(cx);
        Self {
            cursor,
            filter_node,
        }
    }

    pub fn start(&self) -> &D {
        self.cursor.start()
    }

    pub fn end(&self) -> D {
        self.cursor.end()
    }

    pub fn item(&self) -> Option<&'a T> {
        self.cursor.item()
    }

    pub fn item_summary(&self) -> Option<&'a T::Summary> {
        self.cursor.item_summary()
    }

    pub fn next(&mut self) {
        self.cursor.search_forward(&mut self.filter_node);
    }

    pub fn prev(&mut self) {
        self.cursor.search_backward(&mut self.filter_node);
    }
}

impl<'a, 'b, F, T: Item, U> Iterator for FilterCursor<'a, 'b, F, T, U>
where
    F: FnMut(&T::Summary) -> bool,
    U: Dimension<'a, T::Summary>,
{
    type Item = &'a T;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.cursor.did_seek {
            self.next();
        }

        if let Some(item) = self.item() {
            self.cursor.search_forward(&mut self.filter_node);
            Some(item)
        } else {
            None
        }
    }
}

trait SeekAggregate<'a, T: Item> {
    const COLLECT_SLICES: bool = false;

    #[inline(always)]
    fn push_item(&mut self, _: &'a T, _: &'a T::Summary, _: <T::Summary as Summary>::Context<'_>) {}
    #[inline(always)]
    fn push_tree(
        &mut self,
        _: &'a SumTree<T>,
        _: &'a T::Summary,
        _: <T::Summary as Summary>::Context<'_>,
    ) {
    }
    #[inline(always)]
    fn end_leaf_slice(
        &mut self,
        _: &'a SumTree<T>,
        _: &'a [T],
        _: &'a [T::Summary],
        _: bool,
        _: <T::Summary as Summary>::Context<'_>,
    ) {
    }
    #[inline(always)]
    fn end_tree_slice(
        &mut self,
        _: &'a [SumTree<T>],
        _: &'a [T::Summary],
        _: Option<(&'a SumTree<T>, &'a SumTree<T>)>,
        _: bool,
        _: <T::Summary as Summary>::Context<'_>,
    ) {
    }
}

struct SliceSeekAggregate<'a, T: Item> {
    left: Option<SumTree<T>>,
    left_leaf: Option<(&'a [T], &'a [T::Summary])>,
    desc: ArrayVec<(&'a [SumTree<T>], &'a [T::Summary]), 16, u8>,
    right_leaf: Option<(&'a [T], &'a [T::Summary])>,
    descended: bool,
}

impl<'a, T: Item> SliceSeekAggregate<'a, T> {
    #[inline]
    fn new() -> Self {
        Self {
            left: None,
            left_leaf: None,
            desc: ArrayVec::new(),
            right_leaf: None,
            descended: false,
        }
    }

    fn flush_descending(&mut self, cx: <T::Summary as Summary>::Context<'_>) {
        let mut right = self
            .right_leaf
            .take()
            .map(|(items, summaries)| leaf_node(items, summaries, cx));
        while let Some((trees, summaries)) = self.desc.pop() {
            right = Some(prepend_descending_trees(trees, summaries, right, cx));
        }
        if let Some((items, summaries)) = self.left_leaf.take() {
            self.left = Some(leaf_node(items, summaries, cx));
        }
        match (&mut self.left, right) {
            (Some(left), Some(right)) => left.append(right, cx),
            (None, Some(right)) => self.left = Some(right),
            _ => {}
        }
    }

    #[inline]
    fn finish(mut self, cx: <T::Summary as Summary>::Context<'_>) -> SumTree<T> {
        if self.desc.is_empty() && self.right_leaf.is_none() {
            if let Some(left) = self.left {
                return left;
            }
            if let Some((items, summaries)) = self.left_leaf {
                return leaf_node(items, summaries, cx);
            }
            return SumTree::new(cx);
        }
        if self.left.is_none()
            && self.left_leaf.is_none()
            && self.right_leaf.is_none()
            && self.desc.len() == 1
        {
            let (trees, summaries) = self.desc[0];
            return wrap_slice(trees[0].0.height(), trees, summaries, cx);
        }

        self.flush_descending(cx);
        self.left.unwrap_or_else(|| SumTree::new(cx))
    }
}

#[inline(never)]
fn leaf_node<T: Item>(
    items: &[T],
    item_summaries: &[T::Summary],
    cx: <T::Summary as Summary>::Context<'_>,
) -> SumTree<T> {
    SumTree(Arc::new(Node::Leaf {
        summary: sum(item_summaries.iter(), cx),
        items: items.iter().cloned().collect(),
        item_summaries: item_summaries.iter().cloned().collect(),
    }))
}

fn build_internal<T: Item>(
    height: u8,
    prefix: (&[SumTree<T>], &[T::Summary]),
    first: SumTree<T>,
    second: Option<SumTree<T>>,
    suffix: (&[SumTree<T>], &[T::Summary]),
    cx: <T::Summary as Summary>::Context<'_>,
) -> SumTree<T> {
    let mut child_trees: ArrayVec<_, { 2 * TREE_BASE }, u8> = prefix.0.iter().cloned().collect();
    let mut child_summaries: ArrayVec<_, { 2 * TREE_BASE }, u8> =
        prefix.1.iter().cloned().collect();
    child_summaries.push(first.summary().clone()).unwrap_oob();
    child_trees.push(first).unwrap_oob();
    if let Some(second) = second {
        child_summaries.push(second.summary().clone()).unwrap_oob();
        child_trees.push(second).unwrap_oob();
    }
    child_trees.extend(suffix.0.iter().cloned());
    child_summaries.extend(suffix.1.iter().cloned());
    SumTree(Arc::new(Node::Internal {
        height,
        summary: sum(child_summaries.iter(), cx),
        child_summaries,
        child_trees,
    }))
}

fn wrap_slice<T: Item>(
    height: u8,
    trees: &[SumTree<T>],
    summaries: &[T::Summary],
    cx: <T::Summary as Summary>::Context<'_>,
) -> SumTree<T> {
    if trees.len() == 1 {
        trees[0].clone()
    } else {
        build_internal(
            height + 1,
            (&[], &[]),
            trees[0].clone(),
            None,
            (&trees[1..], &summaries[1..]),
            cx,
        )
    }
}

fn append_ascending_trees<T: Item>(
    left: Option<SumTree<T>>,
    trees: &[SumTree<T>],
    summaries: &[T::Summary],
    cx: <T::Summary as Summary>::Context<'_>,
) -> SumTree<T> {
    let h = trees[0].0.height();
    let Some(mut left) = left else {
        return wrap_slice(h, trees, summaries, cx);
    };

    let (first, second, tail_start) = match Ord::cmp(&left.0.height(), &h) {
        Ordering::Equal if !left.0.is_underflowing() => (left, None, 0),
        Ordering::Equal => {
            let split = left.push_tree_recursive(trees[0].clone(), cx);
            if trees.len() == 1 && split.is_none() {
                return left;
            }
            (left, split, 1)
        }
        Ordering::Less => {
            let mut right = trees[0].clone();
            let split = SumTree::append_large(left, &mut right, cx);
            if trees.len() == 1 && split.is_none() {
                return right;
            }
            match split {
                Some(left_half) => (left_half, Some(right), 1),
                None => (right, None, 1),
            }
        }
        Ordering::Greater => {
            for tree in trees {
                left.append(tree.clone(), cx);
            }
            return left;
        }
    };

    build_internal(
        h + 1,
        (&[], &[]),
        first,
        second,
        (&trees[tail_start..], &summaries[tail_start..]),
        cx,
    )
}

fn prepend_descending_trees<T: Item>(
    trees: &[SumTree<T>],
    summaries: &[T::Summary],
    right: Option<SumTree<T>>,
    cx: <T::Summary as Summary>::Context<'_>,
) -> SumTree<T> {
    let h = trees[0].0.height();
    let Some(mut right) = right else {
        return wrap_slice(h, trees, summaries, cx);
    };

    let last_ix = trees.len() - 1;
    let (head_end, first, second) = if right.0.height() == h {
        if !right.0.is_underflowing() {
            (trees.len(), right, None)
        } else {
            let split = SumTree::merge_into_right(trees[last_ix].clone(), &mut right, cx);
            if last_ix == 0 && split.is_none() {
                return right;
            }
            match split {
                Some(left_half) => (last_ix, left_half, Some(right)),
                None => (last_ix, right, None),
            }
        }
    } else {
        let mut last = trees[last_ix].clone();
        let split = last.push_tree_recursive(right, cx);
        if last_ix == 0 && split.is_none() {
            return last;
        }
        (last_ix, last, split)
    };

    build_internal(
        h + 1,
        (&trees[..head_end], &summaries[..head_end]),
        first,
        second,
        (&[], &[]),
        cx,
    )
}

struct SummarySeekAggregate<D>(D);

impl<T: Item> SeekAggregate<'_, T> for () {}

impl<'a, T: Item> SeekAggregate<'a, T> for SliceSeekAggregate<'a, T> {
    const COLLECT_SLICES: bool = true;

    #[inline]
    fn end_leaf_slice(
        &mut self,
        tree: &'a SumTree<T>,
        items: &'a [T],
        summaries: &'a [T::Summary],
        full_leaf: bool,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        if full_leaf {
            if self.left.is_none()
                && self.left_leaf.is_none()
                && self.desc.is_empty()
                && self.right_leaf.is_none()
            {
                self.left = Some(tree.clone());
            } else {
                self.end_tree_slice(
                    std::slice::from_ref(tree),
                    std::slice::from_ref(tree.summary()),
                    None,
                    false,
                    cx,
                );
            }
        } else if self.left.is_none()
            && self.left_leaf.is_none()
            && self.desc.is_empty()
            && self.right_leaf.is_none()
        {
            self.left_leaf = Some((items, summaries));
        } else {
            self.descended = true;
            if self.right_leaf.is_some() {
                self.flush_descending(cx);
            }
            self.right_leaf = Some((items, summaries));
        }
    }

    #[inline]
    fn end_tree_slice(
        &mut self,
        trees: &'a [SumTree<T>],
        summaries: &'a [T::Summary],
        whole_parent: Option<(&'a SumTree<T>, &'a SumTree<T>)>,
        ascending: bool,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        if ascending {
            if !self.desc.is_empty() || self.right_leaf.is_some() {
                self.flush_descending(cx);
            }
            if !self.descended
                && let Some((parent, first_child)) = whole_parent
                && self.left_leaf.is_none()
                && self
                    .left
                    .as_ref()
                    .is_some_and(|left| Arc::ptr_eq(&left.0, &first_child.0))
            {
                self.left = Some(parent.clone());
                return;
            }
            if let Some((items, item_summaries)) = self.left_leaf.take() {
                self.left = Some(leaf_node(items, item_summaries, cx));
            }
            self.left = Some(append_ascending_trees(
                self.left.take(),
                trees,
                summaries,
                cx,
            ));
        } else {
            self.descended = true;
            if self.right_leaf.is_some()
                || self
                    .desc
                    .last()
                    .is_some_and(|(prev, _)| prev[0].0.height() <= trees[0].0.height())
            {
                self.flush_descending(cx);
            }
            self.desc.push((trees, summaries)).unwrap_oob();
        }
    }
}

impl<'a, T: Item, D> SeekAggregate<'a, T> for SummarySeekAggregate<D>
where
    D: Dimension<'a, T::Summary>,
{
    #[inline(always)]
    fn push_item(
        &mut self,
        _: &T,
        summary: &'a T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        self.0.add_summary(summary, cx);
    }
    #[inline(always)]
    fn push_tree(
        &mut self,
        _: &SumTree<T>,
        summary: &'a T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        self.0.add_summary(summary, cx);
    }
}

struct End<D>(PhantomData<D>);

impl<D> End<D> {
    fn new() -> Self {
        Self(PhantomData)
    }
}

impl<'a, S: Summary, D: Dimension<'a, S>> SeekTarget<'a, S, D> for End<D> {
    fn cmp(&self, _: &D, _: S::Context<'_>) -> Ordering {
        Ordering::Greater
    }
}

impl<D> fmt::Debug for End<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("End").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct WeightedItem {
        id: usize,
        weight: f32,
        marked: bool,
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    struct WeightedSummary {
        count: usize,
        weight: f32,
        has_marked: bool,
    }

    impl Item for WeightedItem {
        type Summary = WeightedSummary;

        fn summary(&self, _cx: ()) -> Self::Summary {
            WeightedSummary {
                count: 1,
                weight: self.weight,
                has_marked: self.marked,
            }
        }
    }

    impl ContextLessSummary for WeightedSummary {
        fn zero() -> Self {
            Self::default()
        }

        fn add_summary(&mut self, summary: &Self) {
            self.count += summary.count;
            self.weight += summary.weight;
            self.has_marked |= summary.has_marked;
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
    struct ItemIndex(usize);

    impl SeekTarget<'_, WeightedSummary, WeightedSummary> for ItemIndex {
        fn cmp(&self, other: &WeightedSummary, _cx: ()) -> Ordering {
            Ord::cmp(&self.0, &other.count)
        }
    }

    fn expected_tree_prefix_weight(tree: &SumTree<WeightedItem>, target_ix: usize) -> f32 {
        let mut cursor = tree.cursor::<WeightedSummary>(());
        cursor.seek(&ItemIndex(target_ix), Bias::Right);
        cursor.start().weight
    }

    fn reference_backward_trace(
        node: &SumTree<WeightedItem>,
        end_exclusive: usize,
        filter: &mut impl FnMut(&WeightedSummary) -> bool,
    ) -> Option<usize> {
        let child_summaries = node.0.child_summaries();
        let mut offset = 0usize;
        let mut ranges = Vec::with_capacity(child_summaries.len());
        for summary in child_summaries {
            ranges.push(offset..(offset + summary.count));
            offset += summary.count;
        }
        for (ix, (summary, range)) in child_summaries.iter().zip(ranges).enumerate().rev() {
            if range.start >= end_exclusive {
                continue;
            }
            match node.0.as_ref() {
                Node::Internal { child_trees, .. } => {
                    if end_exclusive < range.end {
                        if let Some(found) = reference_backward_trace(
                            &child_trees[ix],
                            end_exclusive - range.start,
                            filter,
                        ) {
                            return Some(range.start + found);
                        }
                    } else if filter(summary)
                        && let Some(found) =
                            reference_backward_trace(&child_trees[ix], summary.count, filter)
                    {
                        return Some(range.start + found);
                    }
                }
                Node::Leaf { .. } => {
                    if filter(summary) {
                        return Some(range.start);
                    }
                }
            }
        }
        None
    }

    #[test]
    fn test_slice_and_suffix_subtree_reuse_and_f32_reascend() {
        struct WeightTarget(f32);

        impl SeekTarget<'_, WeightedSummary, WeightedSummary> for WeightTarget {
            fn cmp(&self, other: &WeightedSummary, _cx: ()) -> Ordering {
                self.0.total_cmp(&other.weight)
            }
        }

        // Whole-tree slice/suffix reuse and partial rightmost edge (17 = 4*4 + 1).
        for count in [17usize, 70] {
            let items: Vec<WeightedItem> = (0..count)
                .map(|id| WeightedItem {
                    id,
                    weight: (id % 11 + 1) as f32,
                    marked: id % 7 == 0,
                })
                .collect();
            let mut tree = SumTree::from_iter(items.iter().cloned(), ());
            let snapshot = tree.clone();

            {
                let mut cursor = tree.cursor::<WeightedSummary>(());
                assert!(Arc::ptr_eq(&cursor.suffix().0, &tree.0));
                assert_eq!(cursor.start().count, count);

                let mut cursor = tree.cursor::<WeightedSummary>(());
                assert!(Arc::ptr_eq(
                    &cursor.slice(&ItemIndex(count), Bias::Right).0,
                    &tree.0
                ));
            }

            // Repeated mid-tree split + suffix + append reuses unmodified boundary subtrees.
            let mid = count / 2;
            for round in 0..3 {
                let mut cursor = tree.cursor::<WeightedSummary>(());
                let mut prefix = cursor.slice(&ItemIndex(mid), Bias::Right);
                let suffix = cursor.suffix();
                drop(cursor);
                if round > 0
                    && let Node::Internal { child_trees, .. } = tree.0.as_ref()
                {
                    let right_sub = child_trees
                        .iter()
                        .find(|child| child.first().is_some_and(|item| item.id == mid));
                    if let (
                        Some(expected_sub),
                        Node::Internal {
                            child_trees: s_children,
                            ..
                        },
                    ) = (right_sub, suffix.0.as_ref())
                    {
                        assert!(Arc::ptr_eq(&s_children[0].0, &expected_sub.0));
                    }
                }
                assert_eq!(prefix.items(()), items[..mid]);
                assert_eq!(suffix.items(()), items[mid..]);
                prefix.append(suffix, ());
                assert_eq!(prefix.items(()), items);
                tree = prefix;
            }
            assert_eq!(snapshot.items(()), items);
        }

        // Non-associative f32 summary rounding (as in Pixels heights + 0px unmeasured rows):
        // 2000.0 + sum([0.1; 4]) > (((2000.0 + 0.1) + 0.1) + 0.1) + 0.1, causing seek_internal
        // to descend into child[2], finish all of its items, and resume ascending across child[3].
        let f32_items: Vec<WeightedItem> = (0..64)
            .map(|id| WeightedItem {
                id,
                weight: if id < 32 {
                    62.5
                } else if (44..48).contains(&id) {
                    0.1
                } else {
                    0.0
                },
                marked: false,
            })
            .collect();
        let f32_tree = SumTree::from_iter(f32_items.iter().cloned(), ());
        let leaf_sum = (0..4).fold(0.0_f32, |acc, _| acc + 0.1_f32);
        let target = WeightTarget(2000.0_f32 + leaf_sum);
        let mut cursor = f32_tree.cursor::<WeightedSummary>(());
        let sliced = cursor.slice(&target, Bias::Left);
        assert_eq!(sliced.items(()), f32_items);
        let mut summary_cursor = f32_tree.cursor::<WeightedSummary>(());
        assert_eq!(
            summary_cursor
                .summary::<_, WeightedSummary>(&target, Bias::Left)
                .count,
            sliced.summary().count
        );
    }

    #[test]
    fn test_search_backward_filter_order_prefix_bits_and_post_miss_state() {
        let empty = SumTree::<WeightedItem>::default();
        let mut empty_cursor = empty.cursor::<WeightedSummary>(());
        let mut empty_calls = 0usize;
        empty_cursor.search_backward(|summary| {
            empty_calls += 1;
            summary.has_marked
        });
        assert_eq!(empty_calls, 0);
        assert_eq!(empty_cursor.item(), None);
        assert_eq!(empty_cursor.start(), &WeightedSummary::default());

        let items: Vec<WeightedItem> = (0..40)
            .map(|id| WeightedItem {
                id,
                weight: 11.13 + ((id * 19 + 7) % 37) as f32 * 0.29,
                marked: matches!(id, 5 | 23 | 39),
            })
            .collect();
        let tree = SumTree::from_iter(items.iter().cloned(), ());
        assert!(tree.0.height() >= 2);

        // Fresh (at_end) start and explicit seek-to-end start.
        let mut from_end = tree.cursor::<WeightedSummary>(());
        from_end.seek(&ItemIndex(items.len()), Bias::Right);
        from_end.search_backward(|summary| summary.has_marked);
        assert_eq!(from_end.item().map(|item| item.id), Some(39));
        assert_eq!(
            from_end.start().weight.to_bits(),
            expected_tree_prefix_weight(&tree, 39).to_bits()
        );

        let mut cursor = tree.cursor::<WeightedSummary>(());
        for expected_id in [39usize, 23, 5] {
            cursor.search_backward(|summary| summary.has_marked);
            assert_eq!(cursor.item().map(|item| item.id), Some(expected_id));
            assert_eq!(cursor.start().count, expected_id);
            assert_eq!(
                cursor.start().weight.to_bits(),
                expected_tree_prefix_weight(&tree, expected_id).to_bits()
            );
        }

        // Miss past start resets position to zero and leaves cursor usable for forward ops.
        cursor.search_backward(|summary| summary.has_marked);
        assert_eq!(cursor.item(), None);
        assert_eq!(cursor.start(), &WeightedSummary::default());
        assert_eq!(cursor.next_item().map(|item| item.id), Some(0));

        let mut repeat_miss_calls = 0usize;
        cursor.search_backward(|summary| {
            repeat_miss_calls += 1;
            summary.has_marked
        });
        assert_eq!(repeat_miss_calls, 0);
        assert_eq!(cursor.start(), &WeightedSummary::default());

        let mut after_miss_next = cursor.clone();
        after_miss_next.next();
        assert_eq!(after_miss_next.item().map(|item| item.id), Some(0));
        assert_eq!(after_miss_next.start().count, 0);

        let mut after_miss_seek = cursor.clone();
        assert!(after_miss_seek.seek_forward(&ItemIndex(10), Bias::Right));
        assert_eq!(after_miss_seek.item().map(|item| item.id), Some(10));
        assert_eq!(
            after_miss_seek.start().weight.to_bits(),
            expected_tree_prefix_weight(&tree, 10).to_bits()
        );

        let mut after_miss_slice = cursor.clone();
        let prefix = after_miss_slice.slice(&ItemIndex(4), Bias::Right);
        assert_eq!(
            prefix
                .items(())
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert_eq!(after_miss_slice.item().map(|item| item.id), Some(4));

        // Non-monotonic stateful predicate: accept one unmarked internal subtree to force
        // descent through all of its children and backtracking to earlier siblings.
        let run_non_monotonic = |trace: &mut Vec<(usize, u32, bool)>,
                                 accepted_unmarked: &mut bool,
                                 summary: &WeightedSummary| {
            trace.push((summary.count, summary.weight.to_bits(), summary.has_marked));
            if summary.has_marked {
                true
            } else if summary.count > 1 && !*accepted_unmarked {
                *accepted_unmarked = true;
                true
            } else {
                false
            }
        };

        let mut expected_trace = Vec::new();
        let mut expected_accepted = false;
        let expected_found = reference_backward_trace(&tree, 35, &mut |summary| {
            run_non_monotonic(&mut expected_trace, &mut expected_accepted, summary)
        });
        assert!(expected_accepted);
        assert_eq!(expected_found, Some(23));

        let mut actual_trace = Vec::new();
        let mut actual_accepted = false;
        let mut cursor = tree.cursor::<WeightedSummary>(());
        cursor.seek(&ItemIndex(35), Bias::Right);
        cursor.search_backward(|summary| {
            run_non_monotonic(&mut actual_trace, &mut actual_accepted, summary)
        });

        assert!(actual_accepted);
        assert_eq!(actual_trace, expected_trace);
        assert_eq!(cursor.item().map(|item| item.id), expected_found);
        assert_eq!(cursor.start().count, 23);
        assert_eq!(
            cursor.start().weight.to_bits(),
            expected_tree_prefix_weight(&tree, 23).to_bits()
        );
    }
}
