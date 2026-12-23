use super::*;
use heapless::Vec as ArrayVec;
use std::{cmp::Ordering, mem, sync::Arc};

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

    #[inline]
    #[track_caller]
    pub fn next(&mut self) {
        self.search_forward(|_| true)
    }

    #[inline]
    #[track_caller]
    pub fn search_forward<F>(&mut self, mut filter_node: F)
    where
        F: FnMut(&T::Summary) -> bool,
    {
        if let Some(entry) = self.stack.last_mut() {
            let Node::Leaf { item_summaries, .. } = entry.tree.0.as_ref() else {
                unreachable!();
            };
            let start = entry.index();
            self.position.add_summary(&item_summaries[start], self.cx);
            let next_index = start + 1;
            for (offset, item_summary) in item_summaries[next_index..].iter().enumerate() {
                if filter_node(item_summary) {
                    entry.index = (next_index + offset) as u32;
                    return;
                }
                self.position.add_summary(item_summary, self.cx);
            }
            self.stack.pop();
            self.search_forward_tree(None, filter_node);
        } else {
            self.did_seek = true;
            if self.at_end {
                return;
            }
            self.search_forward_tree(Some(self.tree), filter_node);
        }
    }

    #[track_caller]
    fn search_forward_tree<F>(
        &mut self,
        mut descend_tree: Option<&'a SumTree<T>>,
        mut filter_node: F,
    ) where
        F: FnMut(&T::Summary) -> bool,
    {
        'search: loop {
            while let Some(subtree) = descend_tree {
                match subtree.0.as_ref() {
                    Node::Internal {
                        child_trees,
                        child_summaries,
                        ..
                    } => {
                        descend_tree = None;
                        for (index, child_summary) in child_summaries.iter().enumerate() {
                            if filter_node(child_summary) {
                                self.stack
                                    .push(StackEntry {
                                        tree: subtree,
                                        index: index as u32,
                                        position: self.position.clone(),
                                    })
                                    .unwrap_oob();
                                descend_tree = Some(&child_trees[index]);
                                break;
                            }
                            self.position.add_summary(child_summary, self.cx);
                        }
                    }
                    Node::Leaf { item_summaries, .. } => {
                        for (index, item_summary) in item_summaries.iter().enumerate() {
                            if filter_node(item_summary) {
                                self.stack
                                    .push(StackEntry {
                                        tree: subtree,
                                        index: index as u32,
                                        position: D::zero(self.cx),
                                    })
                                    .unwrap_oob();
                                return;
                            }
                            self.position.add_summary(item_summary, self.cx);
                        }
                        descend_tree = None;
                    }
                }
            }

            while let Some(entry) = self.stack.last_mut() {
                let Node::Internal {
                    child_trees,
                    child_summaries,
                    ..
                } = entry.tree.0.as_ref()
                else {
                    unreachable!();
                };
                let start = entry.index() + 1;
                for (offset, child_summary) in child_summaries[start..].iter().enumerate() {
                    if filter_node(child_summary) {
                        let index = start + offset;
                        entry.index = index as u32;
                        entry.position = self.position.clone();
                        descend_tree = Some(&child_trees[index]);
                        continue 'search;
                    }
                    self.position.add_summary(child_summary, self.cx);
                }
                self.stack.pop();
            }

            self.at_end = true;
            return;
        }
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
        let mut slice = SliceSeekAggregate {
            tree: None,
            leaf_items: ArrayVec::new(),
            leaf_item_summaries: ArrayVec::new(),
            leaf_summary: <T::Summary as Summary>::zero(self.cx),
        };
        self.seek_internal(end, bias, &mut slice);
        slice.tree.unwrap_or_else(|| SumTree::new(self.cx))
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
                    let mut index = entry.index();
                    if ascending {
                        index += 1;
                    }

                    for (child_tree, child_summary) in
                        child_trees[index..].iter().zip(&child_summaries[index..])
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
                }
                Node::Leaf {
                    ref items,
                    ref item_summaries,
                    ..
                } => {
                    let mut index = entry.index();
                    for (item, item_summary) in items[index..].iter().zip(&item_summaries[index..])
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
                            entry.index = index as u32;
                            aggregate.end_leaf(self.cx);
                            break 'outer;
                        }
                    }

                    aggregate.end_leaf(self.cx);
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
    fn end_leaf(&mut self, cx: <T::Summary as Summary>::Context<'_>);
    fn push_item(
        &mut self,
        item: &'a T,
        summary: &'a T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    );
    fn push_tree(
        &mut self,
        tree: &'a SumTree<T>,
        summary: &'a T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    );
}

struct SliceSeekAggregate<T: Item> {
    tree: Option<SumTree<T>>,
    leaf_items: ArrayVec<T, { 2 * TREE_BASE }, u8>,
    leaf_item_summaries: ArrayVec<T::Summary, { 2 * TREE_BASE }, u8>,
    leaf_summary: T::Summary,
}

struct SummarySeekAggregate<D>(D);

impl<T: Item> SeekAggregate<'_, T> for () {
    fn end_leaf(&mut self, _: <T::Summary as Summary>::Context<'_>) {}
    fn push_item(&mut self, _: &T, _: &T::Summary, _: <T::Summary as Summary>::Context<'_>) {}
    fn push_tree(
        &mut self,
        _: &SumTree<T>,
        _: &T::Summary,
        _: <T::Summary as Summary>::Context<'_>,
    ) {
    }
}

impl<T: Item> SeekAggregate<'_, T> for SliceSeekAggregate<T> {
    fn end_leaf(&mut self, cx: <T::Summary as Summary>::Context<'_>) {
        if self.leaf_items.is_empty() {
            return;
        }
        let leaf = SumTree(Arc::new(Node::Leaf {
            summary: mem::replace(&mut self.leaf_summary, <T::Summary as Summary>::zero(cx)),
            items: mem::take(&mut self.leaf_items),
            item_summaries: mem::take(&mut self.leaf_item_summaries),
        }));
        match &mut self.tree {
            Some(tree) => tree.append(leaf, cx),
            None => self.tree = Some(leaf),
        }
    }
    fn push_item(
        &mut self,
        item: &T,
        summary: &T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        self.leaf_items.push(item.clone()).unwrap_oob();
        self.leaf_item_summaries.push(summary.clone()).unwrap_oob();
        Summary::add_summary(&mut self.leaf_summary, summary, cx);
    }
    fn push_tree(
        &mut self,
        tree: &SumTree<T>,
        _: &T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        match &mut self.tree {
            Some(existing) => existing.append(tree.clone(), cx),
            None => self.tree = Some(tree.clone()),
        }
    }
}

impl<'a, T: Item, D> SeekAggregate<'a, T> for SummarySeekAggregate<D>
where
    D: Dimension<'a, T::Summary>,
{
    fn end_leaf(&mut self, _: <T::Summary as Summary>::Context<'_>) {}
    fn push_item(
        &mut self,
        _: &T,
        summary: &'a T::Summary,
        cx: <T::Summary as Summary>::Context<'_>,
    ) {
        self.0.add_summary(summary, cx);
    }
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

    #[test]
    fn test_search_forward_position_and_backtracking() {
        let empty = SumTree::<WeightedItem>::default();
        let mut empty_cursor = empty.cursor::<WeightedSummary>(());
        let mut empty_calls = 0usize;
        empty_cursor.search_forward(|summary| {
            empty_calls += 1;
            summary.has_marked
        });
        assert_eq!(empty_calls, 0);
        assert!(empty_cursor.did_seek());
        assert_eq!(empty_cursor.item(), None);

        let items: Vec<WeightedItem> = (0..40)
            .map(|id| WeightedItem {
                id,
                weight: 11.13 + ((id * 19 + 7) % 37) as f32 * 0.29,
                marked: matches!(id, 2 | 3 | 23 | 39),
            })
            .collect();
        let tree = SumTree::from_iter(items.iter().cloned(), ());
        assert!(tree.0.height() >= 2);

        let mut cursor = tree.cursor::<WeightedSummary>(());
        let mut prev_id = None;
        for expected_id in [2usize, 3, 23, 39] {
            cursor.search_forward(|summary| summary.has_marked);
            assert_eq!(cursor.item().map(|item| item.id), Some(expected_id));
            assert_eq!(cursor.start().count, expected_id);

            let mut backward = cursor.clone();
            backward.search_backward(|summary| summary.has_marked);
            assert_eq!(backward.item().map(|item| item.id), prev_id);
            prev_id = Some(expected_id);
        }

        cursor.search_forward(|summary| summary.has_marked);
        assert_eq!(cursor.item(), None);
        assert_eq!(cursor.start().count, items.len());
        let mut repeat_calls = 0usize;
        cursor.search_forward(|summary| {
            repeat_calls += 1;
            summary.has_marked
        });
        assert_eq!(repeat_calls, 0);

        let mut accepted_unmarked = false;
        let mut cursor = tree.cursor::<WeightedSummary>(());
        cursor.seek(&ItemIndex(4), Bias::Right);
        cursor.search_forward(|summary| {
            if summary.has_marked {
                true
            } else if summary.count > 1 && !accepted_unmarked {
                accepted_unmarked = true;
                true
            } else {
                false
            }
        });
        assert!(accepted_unmarked);
        assert_eq!(cursor.item().map(|item| item.id), Some(23));
        assert_eq!(cursor.start().count, 23);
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
