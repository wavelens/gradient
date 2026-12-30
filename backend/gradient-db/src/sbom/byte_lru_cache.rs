/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::time::Instant;

struct CacheEntry<V> {
    value: V,
    bytes: usize,
    last_use: u64,
    expires: Option<Instant>,
}

pub(super) struct ByteLruCache<K, V> {
    entries: HashMap<K, CacheEntry<V>>,
    keys_by_last_use: BTreeMap<u64, K>,
    uses: u64,
    bytes: usize,
    max_bytes: usize,
}

impl<K: Clone + Eq + Hash, V: Clone> ByteLruCache<K, V> {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            keys_by_last_use: BTreeMap::new(),
            uses: 0,
            bytes: 0,
            max_bytes,
        }
    }

    pub(super) fn get(&mut self, key: &K) -> Option<V> {
        let expires = self.entries.get(key)?.expires;
        if expires.is_some_and(|expires| expires <= Instant::now()) {
            return None;
        }
        self.get_ignoring_expiry(key)
    }

    pub(super) fn get_ignoring_expiry(&mut self, key: &K) -> Option<V> {
        let entry = self.entries.get_mut(key)?;
        self.uses += 1;
        self.keys_by_last_use.remove(&entry.last_use);
        self.keys_by_last_use.insert(self.uses, key.clone());
        entry.last_use = self.uses;
        Some(entry.value.clone())
    }

    pub(super) fn insert(&mut self, key: K, value: V, bytes: usize, expires: Option<Instant>) {
        self.remove(&key);
        if bytes > self.max_bytes {
            return;
        }
        while self.bytes + bytes > self.max_bytes {
            let Some((_, oldest)) = self.keys_by_last_use.pop_first() else {
                break;
            };
            self.remove(&oldest);
        }
        self.uses += 1;
        self.bytes += bytes;
        self.keys_by_last_use.insert(self.uses, key.clone());
        let entry = CacheEntry {
            value,
            bytes,
            last_use: self.uses,
            expires,
        };
        self.entries.insert(key, entry);
    }

    #[cfg(test)]
    pub(super) fn get_expires_at(&self, key: &K) -> Option<Instant> {
        self.entries.get(key)?.expires
    }

    pub(super) fn remove(&mut self, key: &K) {
        if let Some(entry) = self.entries.remove(key) {
            self.keys_by_last_use.remove(&entry.last_use);
            self.bytes -= entry.bytes;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn the_entry_that_was_not_used_for_the_longest_time_is_removed_first() {
        let mut cache = ByteLruCache::new(20);
        cache.insert("a", 1, 10, None);
        cache.insert("b", 2, 10, None);
        assert_eq!(cache.get(&"a"), Some(1));

        cache.insert("c", 3, 10, None);

        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(1));
        assert_eq!(cache.get(&"c"), Some(3));
        assert_eq!(cache.bytes, 20);
        assert_eq!(cache.keys_by_last_use.len(), 2);
    }

    #[test]
    fn a_value_ends_with_its_time() {
        let mut cache = ByteLruCache::new(10);
        let now = Instant::now();
        cache.insert("ended", 1, 5, Some(now));
        cache.insert("kept", 2, 5, Some(now + Duration::from_secs(3600)));

        assert_eq!(cache.get(&"ended"), None);
        assert_eq!(cache.get(&"kept"), Some(2));
        assert_eq!(cache.get_ignoring_expiry(&"ended"), Some(1));
        assert_eq!(cache.bytes, 10);
        assert_eq!(cache.keys_by_last_use.len(), 2);
    }

    #[test]
    fn a_value_above_the_limit_is_not_kept() {
        let mut cache = ByteLruCache::new(10);
        cache.insert("a", 1, 10, None);
        cache.insert("b", 2, 11, None);

        assert_eq!(cache.get(&"a"), Some(1));
        assert_eq!(cache.get(&"b"), None);

        cache.insert("a", 3, 11, None);
        assert_eq!(cache.get(&"a"), None, "the old value is removed");
        assert_eq!((cache.bytes, cache.keys_by_last_use.len()), (0, 0));
    }

    #[test]
    fn a_new_value_for_a_key_replaces_the_size_of_the_old_one() {
        let mut cache = ByteLruCache::new(10);
        cache.insert("a", 1, 8, None);
        cache.insert("a", 2, 4, None);

        assert_eq!(cache.get(&"a"), Some(2));
        assert_eq!(cache.bytes, 4);
        assert_eq!(cache.keys_by_last_use.len(), 1);
    }
}
