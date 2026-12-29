use crate::collections::FxHashMap;
use std::{hash::Hash, sync::Arc};

const DEFAULT_FONT_DATA_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Bounded storage for native text backends that must copy font bytes.
pub struct FontDataCache<K> {
    files: FxHashMap<K, Arc<Vec<u8>>>,
    remaining: usize,
}

impl<K> Default for FontDataCache<K> {
    fn default() -> Self {
        Self {
            files: FxHashMap::default(),
            remaining: DEFAULT_FONT_DATA_CACHE_BYTES,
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
        if let Some(cached) = self.get(&key) {
            return cached;
        }
        let bytes = Arc::new(bytes);
        if bytes.len() <= self.remaining {
            self.remaining -= bytes.len();
            self.files.insert(key, bytes.clone());
        }
        bytes
    }

    /// Drops all cached font files and restores the full cache budget.
    pub fn clear(&mut self) {
        self.files = FxHashMap::default();
        self.remaining = DEFAULT_FONT_DATA_CACHE_BYTES;
    }

    /// Number of currently cached font files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether no font files are currently cached.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(Arc::ptr_eq(&first, &cache.get(&1).unwrap()));
    }

    #[test]
    fn clear_drops_cached_entries_and_restores_budget() {
        let mut cache = FontDataCache {
            remaining: 4,
            ..Default::default()
        };
        let first = cache.insert(1, vec![1; 4]);
        assert_eq!(cache.len(), 1);
        assert!(Arc::ptr_eq(&first, &cache.get(&1).unwrap()));
        assert!(cache.insert(2, vec![2; 1]).len() == 1);
        assert!(cache.get(&2).is_none());

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert!(cache.get(&1).is_none());
        let after = cache.insert(2, vec![2; 16]);
        assert_eq!(cache.len(), 1);
        assert!(Arc::ptr_eq(&after, &cache.get(&2).unwrap()));
    }
}
