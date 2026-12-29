//! Single-flight async value cache.
use super::{background, bounded::Bounded};
use anyhow::Result;
use futures::future::BoxFuture;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, watch};

const MAX_GATES: usize = 2048;

pub(super) struct Limits {
    pub(super) entries: usize,
    /// For all values together.
    pub(super) size: usize,
    pub(super) fresh_for: Duration,
}

struct Prepared<V> {
    value: V,
    at: Instant,
}

pub(super) struct Cache<K, V> {
    entries: Mutex<Bounded<K, Prepared<V>>>,
    fresh_for: Duration,
    size_of: fn(&V) -> usize,
    /// Counts removals. A value whose preparation began before one is not kept.
    removals: AtomicU64,
    gates: Gates<K>,
}

impl<K: Clone + Eq + Hash, V: Clone> Cache<K, V> {
    pub(super) fn new(limits: Limits, size_of: fn(&V) -> usize) -> Self {
        Self {
            entries: Mutex::new(Bounded::new(limits.entries, limits.size)),
            fresh_for: limits.fresh_for,
            size_of,
            removals: AtomicU64::new(0),
            gates: Gates::default(),
        }
    }

    /// The value, and whether it is fresh.
    pub(super) async fn get(&self, key: &K) -> Option<(V, bool)> {
        let mut entries = self.entries.lock().await;
        let entry = entries.get(key)?;
        Some((entry.value.clone(), entry.at.elapsed() < self.fresh_for))
    }
    pub(super) async fn fresh(&self, key: &K) -> Option<V> {
        let (value, fresh) = self.get(key).await?;
        fresh.then_some(value)
    }
    pub(super) async fn is_preparing(&self, key: &K) -> bool {
        self.gates.is_active(key).await
    }
    /// The fresh value. If there is none, one caller prepares it for everyone.
    /// `prepare` is boxed, because these are nested and would make each other
    /// large.
    pub(super) async fn get_or_prepare(
        &self,
        key: &K,
        prepare: BoxFuture<'_, Result<V>>,
    ) -> Result<V> {
        if let Some(value) = self.fresh(key).await {
            return Ok(value);
        }
        let gate = self.gates.get(key).await;
        gate.run(async {
            let _guard = gate.access.lock().await;
            if let Some(value) = self.fresh(key).await {
                return Ok(value);
            }
            self.prepare(key, prepare).await
        })
        .await
    }
    pub(super) async fn prepare(&self, key: &K, prepare: BoxFuture<'_, Result<V>>) -> Result<V> {
        let removals = self.removals();
        let value = prepare.await?;
        let mut entries = self.entries.lock().await;
        if removals == self.removals() {
            let entry = Prepared {
                value: value.clone(),
                at: background::prepared_at(),
            };
            entries.insert(key.clone(), entry, (self.size_of)(&value));
        }
        Ok(value)
    }
    pub(super) fn removals(&self) -> u64 {
        self.removals.load(Ordering::Relaxed)
    }

    pub(super) async fn remove(&self, key: &K) {
        self.removals.fetch_add(1, Ordering::Relaxed);
        self.entries.lock().await.remove(key);
    }
    pub(super) async fn retain(&self, keep: impl Fn(&V) -> bool) {
        self.removals.fetch_add(1, Ordering::Relaxed);
        self.entries.lock().await.retain(|entry| keep(&entry.value));
    }
    pub(super) async fn clear(&self) {
        self.removals.fetch_add(1, Ordering::Relaxed);
        self.entries.lock().await.clear();
    }
    pub(super) async fn drop_outdated(&self) {
        let mut entries = self.entries.lock().await;
        entries.retain(|entry| entry.at.elapsed() < self.fresh_for);
    }
    pub(super) async fn entries(&self) -> Vec<(K, V)> {
        let entries = self.entries.lock().await;
        let entries = entries.iter();
        entries
            .map(|(key, entry)| (key.clone(), entry.value.clone()))
            .collect()
    }
}

tokio::task_local! {
    /// The innermost preparation or request that this task is working on.
    static PRIORITY: watch::Receiver<usize>;
}

/// Wait for an interactive reader to join this work, including through a parent view.
pub(super) async fn promoted() {
    let Ok(mut priority) = PRIORITY.try_with(Clone::clone) else {
        return std::future::pending().await;
    };
    let _ = priority.wait_for(|readers| *readers > 0).await;
}

pub(super) struct Gate {
    pub(super) access: Mutex<()>,
    readers: watch::Sender<usize>,
}

/// A cancelled reader must not promote the remaining pages of a long list.
struct Interest<'a>(&'a Gate);
impl Drop for Interest<'_> {
    fn drop(&mut self) {
        self.0.readers.send_modify(|count| *count -= 1);
    }
}

impl Gate {
    fn interest(&self) -> Interest<'_> {
        self.readers.send_modify(|count| *count += 1);
        Interest(self)
    }

    /// Propagate priority before waiting for the lock. A view can depend on
    /// several nested requests, each possibly already in the background FIFO.
    pub(super) async fn run<T>(&self, work: impl Future<Output = T>) -> T {
        if !background::is_background() {
            let _interest = self.interest();
            return work.await;
        }
        let scoped = PRIORITY.scope(self.readers.subscribe(), work);
        let Ok(mut parent) = PRIORITY.try_with(Clone::clone) else {
            return scoped.await;
        };
        tokio::pin!(scoped);
        loop {
            let urgent = *parent.borrow_and_update() > 0;
            let _interest = urgent.then(|| self.interest());
            tokio::select! {
                biased;
                Ok(()) = parent.changed() => {}
                result = &mut scoped => return result,
            }
        }
    }
}

/// Locks for work that must not be done twice at the same time.
pub(super) struct Gates<K>(Mutex<HashMap<K, Weak<Gate>>>);
impl<K> Default for Gates<K> {
    fn default() -> Self {
        Self(Default::default())
    }
}
impl<K: Clone + Eq + Hash> Gates<K> {
    pub(super) async fn is_active(&self, key: &K) -> bool {
        self.0
            .lock()
            .await
            .get(key)
            .is_some_and(|lock| lock.strong_count() > 0)
    }
    pub(super) async fn get(&self, key: &K) -> Arc<Gate> {
        let mut gates = self.0.lock().await;
        if gates.len() >= MAX_GATES {
            gates.retain(|_, lock| lock.strong_count() > 0);
        }
        if let Some(lock) = gates.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Gate {
            access: Mutex::new(()),
            readers: watch::Sender::new(0),
        });
        gates.insert(key.clone(), Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
impl<K: Clone + Eq + Hash, V: Clone> Cache<K, V> {
    pub(super) async fn len(&self) -> usize {
        self.entries.lock().await.len()
    }
    pub(super) async fn outdate(&self, key: &K) {
        let old = Instant::now().checked_sub(self.fresh_for).unwrap();
        self.entries.lock().await.get(key).unwrap().at = old;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    fn cache() -> Cache<u32, u32> {
        let limits = Limits {
            entries: 4,
            size: usize::MAX,
            fresh_for: Duration::from_secs(60),
        };
        Cache::new(limits, |_| 1)
    }

    #[tokio::test]
    async fn unused_gates_are_removed() {
        let gates = Gates::default();
        let used = gates.get(&(MAX_GATES * 3)).await;
        for index in 0..MAX_GATES * 2 {
            drop(gates.get(&index).await);
        }
        assert!(Arc::ptr_eq(&used, &gates.get(&(MAX_GATES * 3)).await));
        assert!(gates.0.lock().await.len() <= MAX_GATES);
    }

    #[tokio::test]
    async fn a_value_is_prepared_once() {
        let cache = cache();
        let prepared = AtomicU64::new(0);
        let prepare = || async {
            prepared.fetch_add(1, Ordering::Relaxed);
            tokio::task::yield_now().await;
            Ok(7)
        };
        let both = tokio::join!(
            cache.get_or_prepare(&1, prepare().boxed()),
            cache.get_or_prepare(&1, prepare().boxed())
        );
        assert_eq!((both.0.unwrap(), both.1.unwrap()), (7, 7));
        assert_eq!(prepared.into_inner(), 1);
        cache.outdate(&1).await;
        assert_eq!(cache.get(&1).await, Some((7, false)));
        assert_eq!(cache.fresh(&1).await, None);
    }

    #[tokio::test]
    async fn a_value_from_before_a_removal_is_not_kept() {
        let cache = cache();
        let prepare = async {
            cache.clear().await;
            Ok(7)
        };
        assert_eq!(cache.get_or_prepare(&1, prepare.boxed()).await.unwrap(), 7);
        assert_eq!(cache.len().await, 0);
    }
}
