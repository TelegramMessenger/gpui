use std::{cmp::Ordering, collections::BTreeMap, fmt::Debug, sync::Arc};

use crate::{
    Bias, ContextLessSummary, Dimension, Edit, Item, KeyedItem, Node, SeekTarget, SumTree,
};

/// A cheaply-cloneable ordered map based on a [SumTree](crate::SumTree).
#[derive(Clone, PartialEq, Eq)]
pub struct TreeMap<K, V>(SumTree<MapEntry<K, V>>)
where
    K: Clone + Ord,
    V: Clone;

#[derive(Clone, Debug, PartialEq, Eq)]
struct MapEntry<K, V> {
    key: K,
    value: V,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MapKey<K>(Option<K>);

impl<K> Default for MapKey<K> {
    fn default() -> Self {
        Self(None)
    }
}

#[derive(Clone, Debug)]
struct MapKeyRef<'a, K>(Option<&'a K>);

impl<K> Default for MapKeyRef<'_, K> {
    fn default() -> Self {
        Self(None)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeSet<K>(TreeMap<K, ()>)
where
    K: Clone + Ord;

impl<K: Clone + Ord, V: Clone> TreeMap<K, V> {
    pub fn from_ordered_entries(entries: impl IntoIterator<Item = (K, V)>) -> Self {
        let tree = SumTree::from_iter(
            entries
                .into_iter()
                .map(|(key, value)| MapEntry { key, value }),
            (),
        );
        Self(tree)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.get(key).is_some()
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        let (.., item) = self
            .0
            .find::<MapKeyRef<'_, K>, _>((), &MapKeyRef(Some(key)), Bias::Left);
        if let Some(item) = item {
            if &item.key == key {
                Some(&item.value)
            } else {
                None
            }
        } else {
            None
        }
    }

    pub fn insert(&mut self, key: K, value: V) {
        self.0.insert_or_replace(MapEntry { key, value }, ());
    }

    pub fn insert_or_replace(&mut self, key: K, value: V) -> Option<V> {
        self.0
            .insert_or_replace(MapEntry { key, value }, ())
            .map(|it| it.value)
    }

    pub fn extend(&mut self, iter: impl IntoIterator<Item = (K, V)>) {
        // `SumTree::edit` keeps every item it is given, so drop repeated keys first.
        let entries: BTreeMap<K, V> = iter.into_iter().collect();
        let edits: Vec<_> = entries
            .into_iter()
            .map(|(key, value)| Edit::Insert(MapEntry { key, value }))
            .collect();
        self.0.edit(edits, ());
    }

    pub fn clear(&mut self) {
        self.0 = SumTree::default();
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        fn remove_entry<K: Clone + Ord, V: Clone>(
            tree: &mut SumTree<MapEntry<K, V>>,
            key: &K,
        ) -> V {
            match Arc::make_mut(&mut tree.0) {
                Node::Leaf {
                    summary,
                    items,
                    item_summaries,
                } => {
                    let index = items.iter().position(|item| item.key == *key).unwrap();
                    item_summaries.remove(index);
                    *summary = item_summaries.last().cloned().unwrap_or_default();
                    items.remove(index).value
                }
                Node::Internal {
                    summary,
                    child_summaries,
                    child_trees,
                    ..
                } => {
                    let index = child_summaries
                        .iter()
                        .position(|last| last.0.as_ref() >= Some(key))
                        .unwrap();
                    let value = remove_entry(&mut child_trees[index], key);
                    if child_trees[index].is_empty() {
                        child_trees.remove(index);
                        child_summaries.remove(index);
                    } else if child_trees[index].0.is_underflowing() && child_trees.len() > 1 {
                        let left = index.min(child_trees.len() - 2);
                        let right = child_trees[left + 1].clone();
                        if let Some(split) = child_trees[left].push_tree_recursive(right, ()) {
                            child_summaries[left + 1] = split.summary().clone();
                            child_trees[left + 1] = split;
                        } else {
                            child_trees.remove(left + 1);
                            child_summaries.remove(left + 1);
                        }
                        child_summaries[left] = child_trees[left].summary().clone();
                    } else {
                        child_summaries[index] = child_trees[index].summary().clone();
                    }
                    if let Some(last) = child_summaries.last() {
                        *summary = last.clone();
                    } else {
                        *tree = SumTree::default();
                    }
                    value
                }
            }
        }

        self.get(key)?;
        let value = remove_entry(&mut self.0, key);
        while let Node::Internal { child_trees, .. } = self.0.0.as_ref() {
            if child_trees.len() != 1 {
                break;
            }
            self.0 = child_trees[0].clone();
        }
        Some(value)
    }

    pub fn remove_range(&mut self, start: &impl MapSeekTarget<K>, end: &impl MapSeekTarget<K>) {
        let start = MapSeekTargetAdaptor(start);
        let mut cursor = self.0.cursor::<MapKeyRef<'_, K>>(());
        let mut new_tree = cursor.slice(&start, Bias::Left);
        let Some(first) = cursor.item() else {
            return;
        };
        if end.cmp_cursor(&first.key).is_le() {
            return;
        }
        cursor.seek_forward(&MapSeekTargetAdaptor(end), Bias::Left);
        new_tree.append(cursor.suffix(), ());
        drop(cursor);
        self.0 = new_tree;
    }

    /// Returns the key-value pair with the greatest key less than or equal to the given key.
    pub fn closest(&self, key: &K) -> Option<(&K, &V)> {
        let mut cursor = self.0.cursor::<MapKeyRef<'_, K>>(());
        let key = MapKeyRef(Some(key));
        cursor.seek(&key, Bias::Right);
        cursor.prev();
        cursor.item().map(|item| (&item.key, &item.value))
    }

    pub fn iter_from<'a>(&'a self, from: &K) -> impl Iterator<Item = (&'a K, &'a V)> + 'a {
        let mut cursor = self.0.cursor::<MapKeyRef<'_, K>>(());
        let from_key = MapKeyRef(Some(from));
        cursor.seek(&from_key, Bias::Left);

        cursor.map(|map_entry| (&map_entry.key, &map_entry.value))
    }

    pub fn update<F, T>(&mut self, key: &K, f: F) -> Option<T>
    where
        F: FnOnce(&mut V) -> T,
    {
        let (.., entry) = self
            .0
            .find::<MapKeyRef<'_, K>, _>((), &MapKeyRef(Some(key)), Bias::Left);
        // Return early so that a missing key doesn't clone nodes shared with other trees.
        if entry?.key != *key {
            return None;
        }
        let mut tree = &mut self.0;
        loop {
            match Arc::make_mut(&mut tree.0) {
                Node::Internal {
                    child_summaries,
                    child_trees,
                    ..
                } => {
                    let index = child_summaries
                        .iter()
                        .position(|last_key| last_key.0.as_ref() >= Some(key))?;
                    tree = &mut child_trees[index];
                }
                // Summaries only contain keys, so they stay as they are.
                Node::Leaf { items, .. } => {
                    let entry = items.iter_mut().find(|entry| entry.key == *key)?;
                    return Some(f(&mut entry.value));
                }
            }
        }
    }

    pub fn retain<F: FnMut(&K, &V) -> bool>(&mut self, mut predicate: F) {
        if !self.is_empty() {
            self.0 = SumTree::from_iter(
                self.0
                    .iter()
                    .filter(|item| predicate(&item.key, &item.value))
                    .cloned(),
                (),
            );
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> + '_ {
        self.0.iter().map(|entry| (&entry.key, &entry.value))
    }

    pub fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.0.iter().map(|entry| &entry.value)
    }

    pub fn first(&self) -> Option<(&K, &V)> {
        self.0.first().map(|entry| (&entry.key, &entry.value))
    }

    pub fn last(&self) -> Option<(&K, &V)> {
        self.0.last().map(|entry| (&entry.key, &entry.value))
    }

    pub fn insert_tree(&mut self, mut other: TreeMap<K, V>) {
        if self.is_empty() {
            *self = other;
            return;
        }
        if other.is_empty() {
            return;
        }

        // Disjoint key ranges can be joined without cloning and sorting every entry.
        if self
            .last()
            .zip(other.first())
            .is_some_and(|((last, _), (first, _))| last < first)
        {
            self.0.append(other.0, ());
            return;
        }
        if other
            .last()
            .zip(self.first())
            .is_some_and(|((last, _), (first, _))| last < first)
        {
            other.0.append(self.0.clone(), ());
            *self = other;
            return;
        }

        let edits = other
            .iter()
            .map(|(key, value)| {
                Edit::Insert(MapEntry {
                    key: key.to_owned(),
                    value: value.to_owned(),
                })
            })
            .collect();

        self.0.edit(edits, ());
    }
}

impl<K, V> Debug for TreeMap<K, V>
where
    K: Clone + Debug + Ord,
    V: Clone + Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map().entries(self.iter()).finish()
    }
}

#[derive(Debug)]
struct MapSeekTargetAdaptor<'a, T>(&'a T);

impl<'a, K: Clone + Ord, T: MapSeekTarget<K>> SeekTarget<'a, MapKey<K>, MapKeyRef<'a, K>>
    for MapSeekTargetAdaptor<'_, T>
{
    fn cmp(&self, cursor_location: &MapKeyRef<K>, _: ()) -> Ordering {
        if let Some(key) = &cursor_location.0 {
            MapSeekTarget::cmp_cursor(self.0, key)
        } else {
            Ordering::Greater
        }
    }
}

pub trait MapSeekTarget<K> {
    fn cmp_cursor(&self, cursor_location: &K) -> Ordering;
}

impl<K: Ord> MapSeekTarget<K> for K {
    fn cmp_cursor(&self, cursor_location: &K) -> Ordering {
        self.cmp(cursor_location)
    }
}

impl<K, V> Default for TreeMap<K, V>
where
    K: Clone + Ord,
    V: Clone,
{
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<K, V> Item for MapEntry<K, V>
where
    K: Clone + Ord,
    V: Clone,
{
    type Summary = MapKey<K>;

    fn summary(&self, _cx: ()) -> Self::Summary {
        self.key()
    }
}

impl<K, V> KeyedItem for MapEntry<K, V>
where
    K: Clone + Ord,
    V: Clone,
{
    type Key = MapKey<K>;

    fn key(&self) -> Self::Key {
        MapKey(Some(self.key.clone()))
    }
}

impl<K> ContextLessSummary for MapKey<K>
where
    K: Clone,
{
    fn zero() -> Self {
        Default::default()
    }

    fn add_summary(&mut self, summary: &Self) {
        *self = summary.clone()
    }
}

impl<'a, K> Dimension<'a, MapKey<K>> for MapKeyRef<'a, K>
where
    K: Clone + Ord,
{
    fn zero(_cx: ()) -> Self {
        Default::default()
    }

    fn add_summary(&mut self, summary: &'a MapKey<K>, _: ()) {
        self.0 = summary.0.as_ref();
    }
}

impl<'a, K> SeekTarget<'a, MapKey<K>, MapKeyRef<'a, K>> for MapKeyRef<'_, K>
where
    K: Clone + Ord,
{
    fn cmp(&self, cursor_location: &MapKeyRef<K>, _: ()) -> Ordering {
        Ord::cmp(&self.0, &cursor_location.0)
    }
}

impl<K> Default for TreeSet<K>
where
    K: Clone + Ord,
{
    fn default() -> Self {
        Self(Default::default())
    }
}

impl<K> TreeSet<K>
where
    K: Clone + Ord,
{
    pub fn from_ordered_entries(entries: impl IntoIterator<Item = K>) -> Self {
        Self(TreeMap::from_ordered_entries(
            entries.into_iter().map(|key| (key, ())),
        ))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn insert(&mut self, key: K) {
        self.0.insert(key, ());
    }

    pub fn remove(&mut self, key: &K) -> bool {
        self.0.remove(key).is_some()
    }

    pub fn extend(&mut self, iter: impl IntoIterator<Item = K>) {
        self.0.extend(iter.into_iter().map(|key| (key, ())));
    }

    pub fn contains(&self, key: &K) -> bool {
        self.0.get(key).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = &K> + '_ {
        self.0.iter().map(|(k, _)| k)
    }

    pub fn iter_from<'a>(&'a self, key: &K) -> impl Iterator<Item = &'a K> + 'a {
        self.0.iter_from(key).map(move |(k, _)| k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, mem, rc::Rc};

    #[test]
    fn get_and_contains_key_do_not_clone_keys() {
        use std::cell::Cell;

        thread_local! {
            static CLONES: Cell<usize> = const { Cell::new(0) };
        }

        #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
        struct CountedKey(String);

        impl Clone for CountedKey {
            fn clone(&self) -> Self {
                CLONES.with(|count| count.set(count.get() + 1));
                Self(self.0.clone())
            }
        }

        let key = |i: usize| CountedKey(format!("key-{i:04}"));
        let map = TreeMap::from_ordered_entries((1..=100).map(|i| (key(i * 2), i)));
        CLONES.with(|count| count.set(0));

        assert_eq!(map.get(&key(2)), Some(&1));
        assert_eq!(map.get(&key(100)), Some(&50));
        assert_eq!(map.get(&key(200)), Some(&100));
        assert_eq!(map.get(&key(1)), None);
        assert_eq!(map.get(&key(101)), None);
        assert_eq!(map.get(&key(201)), None);
        assert!(map.contains_key(&key(80)));
        assert!(!map.contains_key(&key(81)));
        assert_eq!(CLONES.with(Cell::get), 0);
    }

    #[test]
    fn remove_across_leaves_preserves_snapshots() {
        let mut map = TreeMap::from_ordered_entries((0..97).map(|k| (k, k + 1)));
        let snapshot = map.clone();
        for i in 0..97 {
            let key = i * 37 % 97;
            assert_eq!(map.remove(&key), Some(key + 1));
            assert_eq!(map.remove(&key), None);
            assert_eq!(snapshot.get(&key), Some(&(key + 1)));
        }
        assert!(map.is_empty());
    }

    #[test]
    fn test_basic() {
        let mut map = TreeMap::default();
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![]);

        map.insert(3, "c");
        assert_eq!(map.get(&3), Some(&"c"));
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&3, &"c")]);

        map.insert(1, "a");
        assert_eq!(map.get(&1), Some(&"a"));
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&1, &"a"), (&3, &"c")]);

        map.insert(2, "b");
        assert_eq!(map.get(&2), Some(&"b"));
        assert_eq!(map.get(&1), Some(&"a"));
        assert_eq!(map.get(&3), Some(&"c"));
        assert_eq!(
            map.iter().collect::<Vec<_>>(),
            vec![(&1, &"a"), (&2, &"b"), (&3, &"c")]
        );

        assert_eq!(map.closest(&0), None);
        assert_eq!(map.closest(&1), Some((&1, &"a")));
        assert_eq!(map.closest(&10), Some((&3, &"c")));

        map.remove(&2);
        assert_eq!(map.get(&2), None);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&1, &"a"), (&3, &"c")]);

        assert_eq!(map.closest(&2), Some((&1, &"a")));

        map.remove(&3);
        assert_eq!(map.get(&3), None);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&1, &"a")]);

        map.remove(&1);
        assert_eq!(map.get(&1), None);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![]);

        map.insert(4, "d");
        map.insert(5, "e");
        map.insert(6, "f");
        map.retain(|key, _| *key % 2 == 0);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&4, &"d"), (&6, &"f")]);
    }

    #[test]
    fn update_clones_nothing_in_an_unshared_map() {
        #[derive(Debug)]
        struct Counted(u32, Rc<Cell<usize>>);

        impl Clone for Counted {
            fn clone(&self) -> Self {
                self.1.set(self.1.get() + 1);
                Self(self.0, self.1.clone())
            }
        }
        impl PartialEq for Counted {
            fn eq(&self, other: &Self) -> bool {
                self.0 == other.0
            }
        }
        impl Eq for Counted {}
        impl PartialOrd for Counted {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for Counted {
            fn cmp(&self, other: &Self) -> Ordering {
                self.0.cmp(&other.0)
            }
        }

        let clones = Rc::new(Cell::new(0));
        let counted = |value| Counted(value, clones.clone());
        let mut map = TreeMap::from_ordered_entries((0..100).map(|i| (counted(i * 2), counted(i))));
        clones.set(0);
        for i in 0..100 {
            let updated = map.update(&counted(i * 2), |value| mem::replace(&mut value.0, i + 1));
            assert_eq!(updated, Some(i));
            assert_eq!(map.update(&counted(i * 2 + 1), |_| ()), None);
        }
        assert_eq!(clones.get(), 0);
        assert!(map.values().map(|value| value.0).eq(1..=100));
    }

    #[test]
    fn update_keeps_other_entries_and_snapshots() {
        for len in [0, 1, 4, 5, 100] {
            let mut map = TreeMap::from_ordered_entries((0..len).map(|i| (i * 2, i)));
            let snapshot = map.clone();
            for key in -1..=len * 2 {
                let before = map.clone();
                let mut expected = map
                    .iter()
                    .map(|(k, v)| (*k, *v))
                    .collect::<BTreeMap<_, _>>();
                let result = expected.get_mut(&key).map(|value| {
                    *value += 1000;
                    *value
                });
                let updated = map.update(&key, |value| {
                    *value += 1000;
                    *value
                });
                assert_eq!(updated, result);
                assert!(map.iter().eq(expected.iter()));
                assert_eq!(Arc::ptr_eq(&map.0.0, &before.0.0), result.is_none());
            }
            assert_eq!(
                snapshot,
                TreeMap::from_ordered_entries((0..len).map(|i| (i * 2, i)))
            );
            map.insert(-1, 0);
            assert_eq!(map.first(), Some((&-1, &0)));
        }
    }

    #[test]
    fn retain_visits_entries_in_order_across_leaves() {
        let mut map = TreeMap::from_ordered_entries((0..100).map(|i| (i, i * 2)));
        let snapshot = map.clone();
        let mut visited = Vec::new();
        map.retain(|&key, &value| {
            visited.push((key, value));
            key % 3 == 0
        });

        assert_eq!(visited, (0..100).map(|i| (i, i * 2)).collect::<Vec<_>>());
        assert_eq!(
            map,
            TreeMap::from_ordered_entries(visited.into_iter().step_by(3))
        );
        assert_eq!(snapshot.get(&1), Some(&2));
    }

    #[test]
    fn test_iter_from() {
        let mut map = TreeMap::default();

        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("baa", 3);
        map.insert("baaab", 4);
        map.insert("c", 5);

        let result = map
            .iter_from(&"ba")
            .take_while(|(key, _)| key.starts_with("ba"))
            .collect::<Vec<_>>();

        assert_eq!(result.len(), 2);
        assert!(result.iter().any(|(k, _)| k == &&"baa"));
        assert!(result.iter().any(|(k, _)| k == &&"baaab"));

        let result = map
            .iter_from(&"c")
            .take_while(|(key, _)| key.starts_with("c"))
            .collect::<Vec<_>>();

        assert_eq!(result.len(), 1);
        assert!(result.iter().any(|(k, _)| k == &&"c"));
    }

    #[test]
    fn test_insert_tree() {
        let mut map = TreeMap::default();
        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("c", 3);

        let mut other = TreeMap::default();
        other.insert("a", 2);
        other.insert("b", 2);
        other.insert("d", 4);

        map.insert_tree(other);

        assert_eq!(map.iter().count(), 4);
        assert_eq!(map.get(&"a"), Some(&2));
        assert_eq!(map.get(&"b"), Some(&2));
        assert_eq!(map.get(&"c"), Some(&3));
        assert_eq!(map.get(&"d"), Some(&4));
    }

    #[test]
    fn insert_tree_reuses_disjoint_ranges() {
        #[derive(Debug)]
        struct CountedValue(u32, Rc<Cell<usize>>);

        impl Clone for CountedValue {
            fn clone(&self) -> Self {
                self.1.set(self.1.get() + 1);
                Self(self.0, self.1.clone())
            }
        }

        let clones = Rc::new(Cell::new(0));
        let map = |range: std::ops::Range<u32>| {
            TreeMap::from_ordered_entries(range.map(|i| (i, CountedValue(i, clones.clone()))))
        };

        for (left, right) in [
            (0..0, 0..1024),
            (0..1024, 1024..1024),
            (0..1024, 1024..2048),
            (1024..2048, 0..1024),
            (0..1, 1..1024),
            (1..1024, 0..1),
        ] {
            let mut destination = map(left.clone());
            let incoming = map(right.clone());
            let destination_snapshot = destination.clone();
            let incoming_snapshot = incoming.clone();
            let expected = left
                .clone()
                .chain(right.clone())
                .collect::<std::collections::BTreeSet<_>>();
            clones.set(0);
            destination.insert_tree(incoming);
            assert!(
                clones.get() < 64,
                "cloned {} values merging {left:?} and {right:?}",
                clones.get()
            );
            assert!(
                destination
                    .iter()
                    .map(|(&key, value)| (key, value.0))
                    .eq(expected.into_iter().map(|key| (key, key)))
            );
            assert!(destination_snapshot.values().map(|value| value.0).eq(left));
            assert!(incoming_snapshot.values().map(|value| value.0).eq(right));
        }
    }

    #[test]
    fn insert_tree_replaces_values_at_shared_boundaries() {
        for (left, right) in [(0..=4, 4..=8), (4..=8, 0..=4)] {
            let mut map = TreeMap::from_ordered_entries(left.clone().map(|key| (key, key)));
            let other = TreeMap::from_ordered_entries(right.clone().map(|key| (key, key + 10)));
            let snapshot = map.clone();
            let other_snapshot = other.clone();

            map.insert_tree(other);
            let mut expected = left
                .clone()
                .map(|key| (key, key))
                .collect::<BTreeMap<_, _>>();
            expected.extend(right.clone().map(|key| (key, key + 10)));
            assert!(map.iter().eq(expected.iter()));
            assert_eq!(map.get(&4), Some(&14));
            assert!(snapshot.values().copied().eq(left));
            assert!(
                other_snapshot
                    .values()
                    .copied()
                    .eq(right.map(|key| key + 10))
            );
        }
    }

    #[test]
    fn test_extend() {
        let mut map = TreeMap::default();
        map.insert("a", 1);
        map.insert("b", 2);
        map.insert("c", 3);
        map.extend([("a", 2), ("b", 2), ("d", 4)]);
        assert_eq!(map.iter().count(), 4);
        assert_eq!(map.get(&"a"), Some(&2));
        assert_eq!(map.get(&"b"), Some(&2));
        assert_eq!(map.get(&"c"), Some(&3));
        assert_eq!(map.get(&"d"), Some(&4));
    }

    #[test]
    fn test_extend_keeps_the_last_of_repeated_keys() {
        let mut map = TreeMap::default();
        map.extend([("a", 1), ("b", 2), ("a", 3)]);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&"a", &3), (&"b", &2)]);

        map.extend([("b", 4), ("b", 5)]);
        assert_eq!(map.iter().collect::<Vec<_>>(), vec![(&"a", &3), (&"b", &5)]);

        let mut set = TreeSet::default();
        set.extend([1, 1]);
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![&1]);
    }

    #[test]
    fn test_remove_range() {
        let mut map = TreeMap::from_ordered_entries([(1, 'a'), (3, 'b'), (5, 'c')]);
        for (start, end) in [(5, 2), (3, 3), (4, 3), (0, 1), (6, 2), (6, 8)] {
            map.remove_range(&start, &end);
            assert_eq!(
                map.iter().collect::<Vec<_>>(),
                [(&1, &'a'), (&3, &'b'), (&5, &'c')]
            );
            assert_eq!(map.get(&3), Some(&'b'));
            assert_eq!(map.closest(&4), Some((&3, &'b')));
        }

        map.remove_range(&1, &5);
        assert_eq!(map.iter().collect::<Vec<_>>(), [(&5, &'c')]);
        map.remove_range(&0, &6);
        map.remove_range(&5, &2);
        assert!(map.is_empty());

        let mut map = TreeMap::from_ordered_entries([(1, ()), (3, ()), (10, ())]);
        map.remove_range(&7, &5);
        assert_eq!(
            map.iter().collect::<Vec<_>>(),
            [(&1, &()), (&3, &()), (&10, &())]
        );
    }

    #[test]
    fn test_remove_between_and_path_successor() {
        use std::path::{Path, PathBuf};

        #[derive(Debug)]
        struct PathDescendants<'a>(&'a Path);

        impl MapSeekTarget<PathBuf> for PathDescendants<'_> {
            fn cmp_cursor(&self, key: &PathBuf) -> Ordering {
                if key.starts_with(self.0) {
                    Ordering::Greater
                } else {
                    self.0.cmp(key)
                }
            }
        }

        let mut map = TreeMap::default();

        map.insert(PathBuf::from("a"), 1);
        map.insert(PathBuf::from("a/a"), 1);
        map.insert(PathBuf::from("b"), 2);
        map.insert(PathBuf::from("b/a/a"), 3);
        map.insert(PathBuf::from("b/a/a/a/b"), 4);
        map.insert(PathBuf::from("c"), 5);
        map.insert(PathBuf::from("c/a"), 6);

        let original = map.clone();
        map.remove_range(&PathBuf::from("c"), &PathDescendants(&PathBuf::from("a")));
        assert_eq!(map, original);

        map.remove_range(
            &PathBuf::from("b/a"),
            &PathDescendants(&PathBuf::from("b/a")),
        );

        assert_eq!(map.get(&PathBuf::from("a")), Some(&1));
        assert_eq!(map.get(&PathBuf::from("a/a")), Some(&1));
        assert_eq!(map.get(&PathBuf::from("b")), Some(&2));
        assert_eq!(map.get(&PathBuf::from("b/a/a")), None);
        assert_eq!(map.get(&PathBuf::from("b/a/a/a/b")), None);
        assert_eq!(map.get(&PathBuf::from("c")), Some(&5));
        assert_eq!(map.get(&PathBuf::from("c/a")), Some(&6));

        map.remove_range(&PathBuf::from("c"), &PathDescendants(&PathBuf::from("c")));

        assert_eq!(map.get(&PathBuf::from("a")), Some(&1));
        assert_eq!(map.get(&PathBuf::from("a/a")), Some(&1));
        assert_eq!(map.get(&PathBuf::from("b")), Some(&2));
        assert_eq!(map.get(&PathBuf::from("c")), None);
        assert_eq!(map.get(&PathBuf::from("c/a")), None);

        map.remove_range(&PathBuf::from("a"), &PathDescendants(&PathBuf::from("a")));

        assert_eq!(map.get(&PathBuf::from("a")), None);
        assert_eq!(map.get(&PathBuf::from("a/a")), None);
        assert_eq!(map.get(&PathBuf::from("b")), Some(&2));

        map.remove_range(&PathBuf::from("b"), &PathDescendants(&PathBuf::from("b")));

        assert_eq!(map.get(&PathBuf::from("b")), None);
    }
}
