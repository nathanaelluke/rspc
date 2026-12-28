//! Reading from Spotify: from the cache if possible, and never too much at once.
use super::{
    Catalog, background,
    replies::{Change, Key, Reply, is_outdated},
};
use crate::spotify::{
    ApiError,
    reads::{List, PAGE_SIZE, PageOf, Read, Resource, SongList},
    records::Page,
};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};

const TIMEOUT: Duration = Duration::from_secs(12);
/// How long to send nothing after Spotify refused a request as one too many.
const PAUSE: Duration = Duration::from_secs(30);
/// The time between two requests that nobody waits for.
const BACKGROUND_INTERVAL: Duration = Duration::from_millis(500);
/// More items than this are a broken reply, not a library.
const MAX_ITEMS: usize = 100_000;

/// Spreads requests out and lets those go first that the user waits for.
pub(super) struct Pace {
    pub(super) slots: Semaphore,
    slots_freed: Notify,
    /// For GX, which makes many small requests in the background.
    discovery: Semaphore,
    /// Requests that the user waits for.
    pub(super) foreground: AtomicUsize,
    foreground_done: Notify,
    pub(super) next_background: tokio::sync::Mutex<Instant>,
    paused_until: parking_lot::Mutex<Option<Instant>>,
}
impl Default for Pace {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(4),
            slots_freed: Notify::new(),
            discovery: Semaphore::new(8),
            foreground: AtomicUsize::new(0),
            foreground_done: Notify::new(),
            next_background: tokio::sync::Mutex::new(Instant::now()),
            paused_until: parking_lot::Mutex::new(None),
        }
    }
}

/// Holds one request slot and wakes waiting background work when released.
pub(super) struct Permit<'a> {
    _slot: Option<SemaphorePermit<'a>>,
    freed: &'a Notify,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self._slot.take();
        self.freed.notify_waiters();
    }
}

/// While this exists, background requests wait.
pub(super) struct ForegroundRequest<'a>(Option<&'a Pace>);
impl Drop for ForegroundRequest<'_> {
    fn drop(&mut self) {
        if let Some(pace) = self.0
            && pace.foreground.fetch_sub(1, Ordering::AcqRel) == 1
        {
            pace.foreground_done.notify_waiters();
        }
    }
}

impl Pace {
    pub(super) fn foreground(&self) -> ForegroundRequest<'_> {
        if background::is_background() {
            return ForegroundRequest(None);
        }
        self.foreground.fetch_add(1, Ordering::AcqRel);
        ForegroundRequest(Some(self))
    }
    pub(super) fn is_paused(&self) -> bool {
        self.paused_until
            .lock()
            .is_some_and(|until| until > Instant::now())
    }
    pub(super) fn pause(&self, time: Duration) {
        *self.paused_until.lock() = Some(Instant::now() + time);
    }
    fn check(&self) -> Result<()> {
        let left = self
            .paused_until
            .lock()
            .map(|until| until.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        ensure!(
            left.is_zero(),
            "Spotify is limiting requests; try again in {} seconds",
            left.as_secs() + 1
        );
        Ok(())
    }
    fn note<T>(&self, result: &Result<T>) {
        if let Err(error) = result
            && let Some(ApiError::Limited) = error.downcast_ref()
        {
            self.pause(PAUSE);
        }
    }

    async fn wait_for_foreground(&self) {
        while self.foreground.load(Ordering::Acquire) > 0 {
            let notified = self.foreground_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.foreground.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    pub(super) async fn permit(&self) -> Result<Permit<'_>> {
        if !background::is_background() {
            return Ok(Permit {
                _slot: Some(self.slots.acquire().await?),
                freed: &self.slots_freed,
            });
        }
        loop {
            ensure!(
                background::has_budget(),
                "nothing more is loaded in advance for now"
            );
            self.wait_for_foreground().await;
            let freed = self.slots_freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if self.foreground.load(Ordering::Acquire) > 0 {
                continue;
            }
            // Acquire 2 permits and release 1 immediately so 1 slot always stays
            // free for the user without queueing foreground work behind us.
            let Ok(mut pair) = self.slots.try_acquire_many(2) else {
                freed.await;
                continue;
            };
            let slot = pair.split(1).expect("acquired two permits");
            drop(pair);
            let delay = {
                let mut next = self.next_background.lock().await;
                let now = Instant::now();
                if self.foreground.load(Ordering::Acquire) > 0 {
                    drop(slot);
                    self.slots_freed.notify_waiters();
                    continue;
                }
                if *next > now {
                    Some(*next - now)
                } else {
                    *next = now + BACKGROUND_INTERVAL;
                    None
                }
            };
            if let Some(delay) = delay {
                drop(slot);
                self.slots_freed.notify_waiters();
                tokio::time::sleep(delay).await;
                continue;
            }
            background::spend_request();
            return Ok(Permit {
                _slot: Some(slot),
                freed: &self.slots_freed,
            });
        }
    }

    /// Make a request for GX when nobody waits for another one.
    pub(super) async fn discover<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        self.check()?;
        let _permit = self.discovery.acquire().await?;
        loop {
            self.wait_for_foreground().await;
            let freed = self.slots_freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if self.foreground.load(Ordering::Acquire) > 0 {
                continue;
            }
            if self.slots.available_permits() >= 2 {
                break;
            }
            freed.await;
        }
        self.check()?;
        let result = tokio::time::timeout(Duration::from_secs(20), request)
            .await
            .context("Spotify did not answer in time")?;
        self.note(&result);
        result
    }
}

impl Catalog {
    /// The reply to a request. An old one is returned at once and refreshed in
    /// the background.
    pub async fn read<R: Read>(self: &Arc<Self>, read: &R) -> Result<R::Reply> {
        let key = self.key(read);
        if let Some(reply) = self.replies.get(&key).await
            && let Ok(value) = reply.value()
        {
            background::used_reply(reply.age());
            if !is_outdated(&reply, &read.resource()) {
                return Ok(value);
            }
            if background::is_background() {
                // Refreshing in tasks of their own would send a whole library's
                // requests at once.
                return Ok(self.refresh(read, &key).await.unwrap_or(value));
            }
            let catalog = Arc::clone(self);
            let read = read.clone();
            tokio::spawn(background::run_unbounded(async move {
                catalog.refresh(&read, &key).await;
            }));
            return Ok(value);
        }
        let gate = self.requests.get(&key).await;
        let _guard = gate.lock().await;
        if let Some(reply) = self.replies.in_memory(&key).await {
            return reply.value();
        }
        self.fetch(read, &key).await
    }
    fn key(&self, read: &impl Read) -> Key {
        self.replies.key(read, &self.settings.lock().rules)
    }
    /// Request an outdated reply again, unless that already happens.
    async fn refresh<R: Read>(self: &Arc<Self>, read: &R, key: &Key) -> Option<R::Reply> {
        let gate = self.requests.get(key).await;
        let _guard = gate.try_lock().ok()?;
        if let Some(reply) = self.replies.in_memory(key).await
            && !is_outdated(&reply, &read.resource())
        {
            return reply.value().ok();
        }
        match self.fetch(read, key).await {
            Ok(value) => Some(value),
            Err(error) => {
                log::debug!("refreshing the catalog: {error}");
                None
            }
        }
    }
    async fn fetch<R: Read>(self: &Arc<Self>, read: &R, key: &Key) -> Result<R::Reply> {
        let generation = self.replies.generation();
        let _foreground = self.pace.foreground();
        self.pace.check()?;
        let _permit = self.pace.permit().await?;
        // Another request may have reached the limit in the meantime.
        self.pace.check()?;
        let rules = self.settings.lock().rules.clone();
        let result = tokio::time::timeout(TIMEOUT, self.account.read(read, &rules))
            .await
            .context("Spotify did not answer in time")?;
        self.pace.note(&result);
        let value = result?;
        if !background::is_background() {
            self.clear_notice();
        }
        self.keep_reply(generation, key, read, &value).await;
        Ok(value)
    }
    pub(super) async fn keep_reply<R: Read>(
        &self,
        generation: u64,
        key: &Key,
        read: &R,
        value: &R::Reply,
    ) {
        let reply = match Reply::new(value) {
            Ok(reply) => Arc::new(reply),
            Err(error) => {
                log::debug!("could not cache a Spotify reply: {error}");
                return;
            }
        };
        let Some(change) = self.replies.insert(generation, key, reply).await else {
            return;
        };
        let resource = read.resource();
        let shown = matches!(
            resource,
            Resource::Songs(SongList::Liked)
                | Resource::SavedAlbums
                | Resource::FollowedArtists
                | Resource::Playlists
        );
        if change == Change::Different || change == Change::New && shown {
            self.content_changed();
        }
        if resource.is_library() {
            self.views.tags.clear().await;
        }
        // Whoever waits for a first reply builds its view next.
        if change != Change::New {
            self.views.forget(&resource).await;
        }
    }
    pub(super) fn content_changed(&self) {
        self.content_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// All items of a list.
    pub(super) async fn all<L: List>(self: &Arc<Self>, list: L) -> Result<Vec<L::Item>> {
        let page = |offset| {
            let list = list.clone();
            async move { self.read(&PageOf { list, offset }).await }
        };
        let Page { items, total } = page(0).await?;
        ensure!(total <= MAX_ITEMS, "Spotify's list is too long for rspc");
        let rest: Vec<Page<_>> = stream::iter((PAGE_SIZE..total).step_by(PAGE_SIZE))
            .map(page)
            .buffered(4)
            .try_collect()
            .await?;
        let rest = rest.into_iter().flat_map(|page| page.items);
        Ok(items.into_iter().chain(rest).collect())
    }
}
