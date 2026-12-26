//! Spotify's answers in memory. They stay in their JSON form, because parsed
//! values take about eight times as much memory and are as slow to copy as the
//! text is to read again.
use super::*;
use serde_json::value::{RawValue, to_raw_value};
use std::collections::VecDeque;

pub(super) const MAX_PAGES: usize = 2048;
const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Songs from these answers live on in `Catalog::tracks`, so nobody reads them
/// twice. The latest ones only serve requests made at the same time.
const MAX_BATCHES: usize = 8;

#[derive(Serialize, Deserialize)]
pub(super) struct Cached {
    pub(super) fetched: u64,
    value: Box<RawValue>,
    #[serde(skip)]
    used: AtomicU64,
}

impl Cached {
    pub(super) fn new(value: &Value) -> Result<Self> {
        Ok(Self {
            fetched: now(),
            value: to_raw_value(value)?,
            used: Default::default(),
        })
    }
    pub(super) fn value(&self) -> Result<Value> {
        Ok(serde_json::from_str(self.value.get())?)
    }
    /// Values are always written in the same way, so equal ones have equal text.
    pub(super) fn same_value(&self, other: &Self) -> bool {
        self.value.get() == other.value.get()
    }
    /// The same answer, but old enough to be requested again.
    fn expired(&self) -> Self {
        Self {
            fetched: 0,
            value: self.value.clone(),
            used: self.used.load(Ordering::Relaxed).into(),
        }
    }
    fn size(&self) -> usize {
        self.value.get().len()
    }
}

#[derive(Default)]
pub(super) struct Pages {
    entries: HashMap<String, Arc<Cached>>,
    /// Keys of song batches, oldest first.
    batches: VecDeque<String>,
    bytes: usize,
    clock: u64,
}

impl Pages {
    pub(super) fn get(&self, key: &str) -> Option<&Arc<Cached>> {
        self.entries.get(key)
    }

    pub(super) fn insert(&mut self, key: String, entry: Arc<Cached>) {
        if entry.size() > MAX_BYTES {
            self.remove(&key);
            self.batches.retain(|batch| *batch != key);
            return;
        }
        self.clock += 1;
        entry.used.store(self.clock, Ordering::Relaxed);
        let known = self.remove(&key);
        if key.starts_with("tracks|") {
            if known {
                self.batches.retain(|batch| *batch != key);
            }
            self.batches.push_back(key.clone());
            if self.batches.len() > MAX_BATCHES
                && let Some(oldest) = self.batches.pop_front()
            {
                self.remove(&oldest);
            }
        }
        if self.entries.len() >= MAX_PAGES || self.bytes + entry.size() > MAX_BYTES {
            self.evict(entry.size());
        }
        self.bytes += entry.size();
        self.entries.insert(key, entry);
    }

    /// Make room in batches so a large library does not sort the cache on every insertion.
    fn evict(&mut self, needed: usize) {
        let mut oldest: Vec<_> = self
            .entries
            .iter()
            .map(|(key, entry)| (entry.used.load(Ordering::Relaxed), key.clone()))
            .collect();
        oldest.sort_unstable();
        for (_, key) in oldest {
            if self.entries.len() <= MAX_PAGES / 8 * 7 && self.bytes + needed <= MAX_BYTES / 8 * 7 {
                break;
            }
            self.remove(&key);
        }
        self.batches.retain(|key| self.entries.contains_key(key));
    }

    fn remove(&mut self, key: &str) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.bytes -= entry.size();
        true
    }

    /// Forget every page of a path.
    pub(super) fn forget(&mut self, path: &str) {
        let prefix = format!("{path}|");
        self.entries.retain(|key, _| !key.starts_with(&prefix));
        self.batches.retain(|key| !key.starts_with(&prefix));
        self.bytes = self.entries.values().map(|entry| entry.size()).sum();
    }

    /// Request every page of a path again, but show the old one until then.
    pub(super) fn expire(&mut self, path: &str) {
        let prefix = format!("{path}|");
        for (key, entry) in &mut self.entries {
            if key.starts_with(&prefix) {
                *entry = Arc::new(entry.expired());
            }
        }
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(value: Value) -> Arc<Cached> {
        Arc::new(Cached::new(&value).unwrap())
    }

    fn assert_consistent(pages: &Pages) {
        assert_eq!(
            pages.bytes,
            pages
                .entries
                .values()
                .map(|entry| entry.size())
                .sum::<usize>()
        );
        assert!(pages.bytes <= MAX_BYTES);
        assert!(pages.entries.len() <= MAX_PAGES);
        assert!(pages.batches.len() <= MAX_BATCHES);
        assert!(
            pages
                .batches
                .iter()
                .all(|key| pages.entries.contains_key(key))
        );
    }

    #[test]
    fn eviction_keeps_hot_pages_instead_of_emptying_the_cache() {
        let mut pages = Pages::default();
        for index in 0..MAX_PAGES {
            pages.insert(index.to_string(), page(json!(index)));
        }
        let hot = Arc::clone(pages.get("0").unwrap());
        pages.insert("0".into(), hot);
        pages.insert("new".into(), page(json!("new")));
        assert!(pages.entries.len() > MAX_PAGES / 2);
        assert!(pages.get("0").is_some());
        assert!(pages.get("new").is_some());
        assert!(pages.get("1").is_none());
        assert_consistent(&pages);
    }

    #[test]
    fn large_pages_count_by_size() {
        let mut pages = Pages::default();
        let text = "x".repeat(MAX_BYTES / 20);
        for index in 0..100 {
            pages.insert(index.to_string(), page(json!(text)));
            assert_consistent(&pages);
        }
        assert!(pages.entries.len() >= 16);
        assert!(pages.get("99").is_some());
        assert!(pages.get("0").is_none());
    }

    #[test]
    fn an_oversized_replacement_only_evicts_the_old_value() {
        let mut pages = Pages::default();
        pages.insert("tracks|0".into(), page(json!("old")));
        pages.insert("tracks|1".into(), page(json!("other")));
        let value = RawValue::from_string(format!("\"{}\"", "x".repeat(MAX_BYTES))).unwrap();
        pages.insert(
            "tracks|0".into(),
            Arc::new(Cached {
                value,
                fetched: now(),
                used: Default::default(),
            }),
        );
        assert!(pages.get("tracks|0").is_none());
        assert!(pages.get("tracks|1").is_some());
        assert_consistent(&pages);
    }

    #[test]
    fn song_batches_do_not_pile_up_or_displace_other_pages() {
        let mut pages = Pages::default();
        pages.insert("me/tracks|0".into(), page(json!("liked")));
        for index in 0..MAX_PAGES * 2 {
            pages.insert(format!("tracks|{index}"), page(json!(index)));
        }
        assert_eq!(pages.entries.len(), MAX_BATCHES + 1);
        assert!(pages.get("me/tracks|0").is_some());
        // Reading a batch again keeps it, without counting it twice.
        let first = pages.batches[0].clone();
        let entry = Arc::clone(pages.get(&first).unwrap());
        pages.insert(first.clone(), entry);
        pages.insert("tracks|new".into(), page(json!("new")));
        assert!(pages.get(&first).is_some());
        assert_consistent(&pages);
    }

    #[test]
    fn forgetting_a_path_leaves_the_others() {
        let mut pages = Pages::default();
        for key in ["me/tracks|0", "me/tracks|100", "tracks|a", "me/albums|0"] {
            pages.insert(key.into(), page(json!(key)));
        }
        pages.forget("me/tracks");
        assert!(pages.get("me/tracks|100").is_none());
        assert!(pages.get("me/albums|0").is_some());
        pages.forget("tracks");
        assert!(pages.get("tracks|a").is_none());
        assert_consistent(&pages);
        pages.clear();
        assert_consistent(&pages);
    }

    #[test]
    fn pages_read_back_exactly_and_compare_by_content() {
        let value = json!({"b":[1,null,"ü\n"],"a":{"z":1.5,"y":true}});
        let cached = Cached::new(&value).unwrap();
        let bytes = serde_json::to_vec(&cached).unwrap();
        // The files stay readable for older and newer versions.
        let plain: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(plain["value"], value);
        assert_eq!(plain["fetched"], cached.fetched);
        let read: Cached = serde_json::from_slice(&serde_json::to_vec(&plain).unwrap()).unwrap();
        assert_eq!(read.value().unwrap(), value);
        assert!(read.same_value(&cached));
        assert!(!read.same_value(&Cached::new(&json!({"b":1})).unwrap()));
    }
}
