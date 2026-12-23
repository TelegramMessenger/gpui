use crate::collections::FxHashMap;
use std::{hash::Hash, sync::Arc};

/// Bounded storage for native text backends that must copy font bytes.
pub struct FontDataCache<K> {
    files: FxHashMap<K, Arc<Vec<u8>>>,
    remaining: usize,
}

impl<K> Default for FontDataCache<K> {
    fn default() -> Self {
        Self {
            files: FxHashMap::default(),
            remaining: 64 * 1024 * 1024,
        }
    }
}

impl<K: Eq + Hash> FontDataCache<K> {
    /// Looks up a previously copied file by its native identity.
    pub fn get(&self, key: &K) -> Option<Arc<Vec<u8>>> {
        self.files.get(key).cloned()
    }

    /// Publishes a file loaded outside the backend lock. Reuse a concurrent
    /// load if it won the race, and return oversized files without caching them.
    pub fn insert(&mut self, key: K, bytes: Vec<u8>) -> Arc<Vec<u8>> {
        if bytes.len() > self.remaining {
            return self.get(&key).unwrap_or_else(|| Arc::new(bytes));
        }
        let load = || {
            self.remaining -= bytes.len();
            Arc::new(bytes)
        };
        if self.files.is_empty() {
            let bytes = load();
            self.files.insert(key, bytes.clone());
            return bytes;
        }
        self.files.entry(key).or_insert_with(load).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_a_file_hashes_its_key_once_when_capacity_is_available() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static HASHES: AtomicUsize = AtomicUsize::new(0);

        #[derive(PartialEq, Eq)]
        struct Key(u32);

        impl Hash for Key {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
                HASHES.fetch_add(1, Ordering::Relaxed);
                self.0.hash(state);
            }
        }

        let mut cache = FontDataCache::default();
        cache.insert(Key(1), vec![1]);
        cache.files.reserve(1);
        HASHES.store(0, Ordering::Relaxed);
        let second = cache.insert(Key(2), vec![2]);
        assert_eq!(HASHES.load(Ordering::Relaxed), 1);
        assert!(Arc::ptr_eq(&second, &cache.get(&Key(2)).unwrap()));
    }

    #[test]
    fn a_racing_insert_reuses_the_winner_without_spending_the_budget_twice() {
        let mut cache = FontDataCache {
            remaining: 4,
            ..Default::default()
        };
        let first = cache.insert(1, vec![1; 2]);
        let racing = cache.insert(1, vec![1; 2]);
        assert!(Arc::ptr_eq(&first, &racing));
        assert_eq!(*cache.insert(2, vec![2; 3]), [2; 3]);
        assert!(cache.get(&2).is_none());
        let exact = cache.insert(3, vec![3; 2]);
        assert!(Arc::ptr_eq(&exact, &cache.get(&3).unwrap()));
        assert!(Arc::ptr_eq(&first, &cache.insert(1, vec![9; 3])));
        assert!(Arc::ptr_eq(&first, &cache.get(&1).unwrap()));
    }
}
