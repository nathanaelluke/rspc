//! A map with a size limit, which drops what was not used for the longest time.
use std::{collections::HashMap, hash::Hash};

pub(super) struct Bounded<K, V> {
    entries: HashMap<K, Entry<V>>,
    size: usize,
    max_entries: usize,
    max_size: usize,
    clock: u64,
}
struct Entry<V> {
    value: V,
    size: usize,
    used: u64,
}

impl<K: Clone + Eq + Hash, V> Bounded<K, V> {
    pub(super) fn new(max_entries: usize, max_size: usize) -> Self {
        Self {
            entries: HashMap::new(),
            size: 0,
            max_entries,
            max_size,
            clock: 0,
        }
    }
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }
    pub(super) fn get(&mut self, key: &K) -> Option<&mut V> {
        let used = self.tick();
        let entry = self.entries.get_mut(key)?;
        entry.used = used;
        Some(&mut entry.value)
    }
    /// A value that is larger than the whole map is not kept.
    pub(super) fn insert(&mut self, key: K, value: V, size: usize) {
        self.remove(&key);
        if size > self.max_size {
            return;
        }
        if self.entries.len() >= self.max_entries || self.size + size > self.max_size {
            self.evict_for(size);
        }
        self.size += size;
        let used = self.tick();
        self.entries.insert(key, Entry { value, size, used });
    }
    fn evict_for(&mut self, needed: usize) {
        // Common case: evicting the single oldest entry makes enough room without allocating.
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            self.remove(&oldest);
        }
        if self.entries.len() < self.max_entries && self.size + needed <= self.max_size {
            return;
        }
        let mut order: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.used, key.clone()))
            .collect();
        order.sort_unstable_by_key(|&(used, _)| used);
        for (_, key) in order {
            if self.entries.len() < self.max_entries && self.size + needed <= self.max_size {
                break;
            }
            self.remove(&key);
        }
    }
    pub(super) fn remove(&mut self, key: &K) {
        if let Some(entry) = self.entries.remove(key) {
            self.size -= entry.size;
        }
    }
    pub(super) fn retain(&mut self, keep: impl Fn(&V) -> bool) {
        self.entries.retain(|_, entry| keep(&entry.value));
        self.size = self.entries.values().map(|entry| entry.size).sum();
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(key, entry)| (key, &entry.value))
    }
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.size = 0;
    }
}

#[cfg(test)]
impl<K: Clone + Eq + Hash, V> Bounded<K, V> {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub(super) fn contains(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::Bounded;

    #[test]
    fn the_longest_unused_values_are_dropped_first() {
        let mut map = Bounded::new(10, 8);
        map.insert("first", 1, 4);
        map.insert("second", 2, 4);
        assert_eq!(map.get(&"first"), Some(&mut 1));
        map.insert("third", 3, 4);
        assert!(!map.contains(&"second"));
        assert!(map.contains(&"first") && map.contains(&"third"));
        assert_eq!(map.size, 8);
    }

    #[test]
    fn the_number_of_values_is_limited_too() {
        let mut map = Bounded::new(2, 100);
        for key in 0..5 {
            map.insert(key, (), 0);
        }
        assert_eq!(map.len(), 2);
        assert!(map.contains(&3) && map.contains(&4));
    }

    #[test]
    fn a_value_that_grew_too_large_replaces_nothing() {
        let mut map = Bounded::new(10, 8);
        map.insert("large", 1, 2);
        map.insert("other", 2, 2);
        map.insert("large", 3, 9);
        assert!(!map.contains(&"large"));
        assert!(map.contains(&"other"));
        map.retain(|value| *value != 2);
        assert_eq!((map.len(), map.size), (0, 0));
    }
}
