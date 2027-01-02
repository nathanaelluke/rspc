//! Requests to Spotify, which are cached and spread out.
use super::{
    Catalog,
    store::{Change, Key},
};
use crate::spotify::{
    ApiError,
    reads::{PAGE_SIZE, Resource},
    records::Page,
};
use anyhow::{Context, Result, ensure};
use futures::{StreamExt, TryStreamExt, stream};
use serde::de::DeserializeOwned;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit, watch};

const TIMEOUT: Duration = Duration::from_secs(12);
/// The time between two requests that nobody waits for.
const BACKGROUND_INTERVAL: Duration = Duration::from_millis(200);
/// More items than this are a broken reply, not a library.
pub(super) const MAX_ITEMS: usize = 100_000;
/// Age in seconds at which a reply is refreshed.
const FRESH_FOR: u64 = 300;
pub(super) const DAY: u64 = 24 * 60 * 60;

tokio::task_local! {
    /// Set for work that lets the user's requests go first.
    static BACKGROUND: Background;
}
#[derive(Clone, Copy)]
struct Background {
    /// How old its replies may be, in seconds.
    max_age: u64,
    /// Nobody waits for it, so its requests are spread out.
    spaced: bool,
}
pub(super) fn is_background() -> bool {
    BACKGROUND.try_with(|_| ()).is_ok()
}
/// Do something that lets the user's requests go first.
pub(super) async fn in_background<T>(work: impl Future<Output = T>) -> T {
    let background = Background {
        max_age: FRESH_FOR,
        spaced: true,
    };
    BACKGROUND.scope(background, work).await
}
/// Prepare what the user may need. The first visit refreshes it anyway.
pub(super) async fn in_advance<T>(max_age: u64, work: impl Future<Output = T>) -> T {
    let background = Background {
        max_age,
        spaced: true,
    };
    BACKGROUND.scope(background, work).await
}
/// Read what GX needs for its map. The user may be waiting for songs, so this does
/// not queue up behind the covers and albums that are prepared in advance.
pub(crate) async fn for_gx<T>(work: impl Future<Output = T>) -> T {
    let background = Background {
        max_age: DAY,
        spaced: false,
    };
    BACKGROUND.scope(background, work).await
}
fn max_age(resource: &Resource) -> u64 {
    // The lists of the library show what is new, and they are only a few pages.
    if resource.is_library() {
        return FRESH_FOR;
    }
    BACKGROUND
        .try_with(|background| background.max_age)
        .unwrap_or(FRESH_FOR)
}

/// Spreads requests out and lets those go first that the user waits for.
pub(super) struct Pace {
    slots: Semaphore,
    /// Fewer, so that one slot is left for the user.
    background: Semaphore,
    /// For GX, which makes many small requests in the background.
    discovery: Semaphore,
    /// How many requests the user waits for.
    foreground: watch::Sender<usize>,
    pub(super) next_background: Mutex<Instant>,
    paused_until: parking_lot::Mutex<Instant>,
}
impl Default for Pace {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(4),
            background: Semaphore::new(3),
            discovery: Semaphore::new(8),
            foreground: Default::default(),
            next_background: Mutex::new(Instant::now()),
            paused_until: parking_lot::Mutex::new(Instant::now()),
        }
    }
}

/// While this exists, requests in the background wait.
struct Foreground<'a>(&'a Pace);
impl Drop for Foreground<'_> {
    fn drop(&mut self) {
        self.0.foreground.send_modify(|count| *count -= 1);
    }
}
pub(super) struct Permit<'a> {
    _slot: SemaphorePermit<'a>,
    _background: Option<SemaphorePermit<'a>>,
    _foreground: Option<Foreground<'a>>,
}

impl Pace {
    /// How long Spotify wants no requests.
    pub(super) fn pause_left(&self) -> Duration {
        self.paused_until
            .lock()
            .saturating_duration_since(Instant::now())
    }
    pub(super) fn pause(&self, time: Duration) {
        *self.paused_until.lock() = Instant::now() + time;
    }
    fn check(&self) -> Result<()> {
        let left = self.pause_left();
        ensure!(
            left.is_zero(),
            "Spotify is limiting requests; try again in {} seconds",
            left.as_secs() + 1
        );
        Ok(())
    }
    async fn wait_for_foreground(&self) {
        let _ = self
            .foreground
            .subscribe()
            .wait_for(|count| *count == 0)
            .await;
    }

    pub(super) async fn permit(&self) -> Result<Permit<'_>> {
        if !is_background() {
            self.foreground.send_modify(|count| *count += 1);
            let foreground = Foreground(self);
            return Ok(Permit {
                _slot: self.slots.acquire().await?,
                _background: None,
                _foreground: Some(foreground),
            });
        }
        let spaced = BACKGROUND.with(|background| background.spaced);
        // Whoever comes first keeps this lock until it is their turn.
        let mut next = if spaced {
            let next = self.next_background.lock().await;
            tokio::time::sleep_until((*next).into()).await;
            Some(next)
        } else {
            None
        };
        self.wait_for_foreground().await;
        let background = self.background.acquire().await?;
        let slot = self.slots.acquire().await?;
        if let Some(next) = &mut next {
            **next = Instant::now() + BACKGROUND_INTERVAL;
        }
        Ok(Permit {
            _slot: slot,
            _background: Some(background),
            _foreground: None,
        })
    }

    async fn send<T>(
        &self,
        timeout: Duration,
        request: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        self.check()?;
        let result = tokio::time::timeout(timeout, request).await;
        let result = result.context("Spotify did not answer in time")?;
        if let Err(error) = &result
            && let Some(ApiError::Limited(time)) = error.downcast_ref()
        {
            self.pause(*time);
        }
        result
    }
}

impl Catalog {
    /// Make a request for GX when nobody waits for another one.
    pub async fn discover<T, F>(
        &self,
        request: impl FnOnce(Arc<crate::spotify::Client>) -> F,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        self.pace.check()?;
        let _permit = self.pace.discovery.acquire().await?;
        self.pace.wait_for_foreground().await;
        let request = async { request(self.account.client().await?).await };
        self.pace.send(Duration::from_secs(20), request).await
    }

    /// The reply to a request, or to the page of it that starts at `offset`. An
    /// old one is returned at once and refreshed in the background.
    pub async fn read<T: DeserializeOwned>(
        self: &Arc<Self>,
        resource: &Resource,
        offset: usize,
    ) -> Result<T> {
        let key = Key::new(resource, offset, &self.settings.lock().rules);
        let reply = Box::pin(self.reply(resource, offset, key)).await?;
        Ok(serde_json::from_str(&reply)?)
    }
    async fn reply(
        self: &Arc<Self>,
        resource: &Resource,
        offset: usize,
        key: Key,
    ) -> Result<String> {
        let Some((reply, age)) = self.store.get(&key) else {
            return self.fetch(resource, offset, &key).await;
        };
        if age <= max_age(resource) {
            return Ok(reply);
        }
        if is_background() {
            let refreshed = self.fetch(resource, offset, &key).await;
            return refreshed.or_else(|error| {
                log::debug!("refreshing the catalog: {error:#}");
                Ok(reply)
            });
        }
        if self.refreshing.lock().insert(key.text.clone()) {
            let (catalog, resource) = (Arc::clone(self), resource.clone());
            tokio::spawn(in_background(async move {
                if let Err(error) = catalog.fetch(&resource, offset, &key).await {
                    log::debug!("refreshing the catalog: {error:#}");
                }
                catalog.refreshing.lock().remove(&key.text);
            }));
        }
        Ok(reply)
    }

    async fn fetch(&self, resource: &Resource, offset: usize, key: &Key) -> Result<String> {
        self.pace.check()?;
        // Whoever waits at the gate already has a slot, so that nobody waits for
        // someone who is still held back.
        let _permit = self.pace.permit().await?;
        let gate = self.gate(&key.text);
        let _guard = gate.lock().await;
        if let Some((reply, age)) = self.store.get(key)
            && age <= max_age(resource)
        {
            return Ok(reply);
        }
        let generation = self.store.generation();
        let rules = self.settings.lock().rules.clone();
        let request = self.account.read(resource, offset, &rules);
        let reply = self.pace.send(TIMEOUT, request).await?;
        let change = self.store.insert(generation, key, &reply);
        let background = is_background();
        if !background {
            *self.notice.lock() = None;
        }
        let new = background && change == Change::New && resource.is_library();
        if new || change == Change::Different {
            self.changes.send_modify(|count| *count += 1);
        }
        Ok(reply)
    }
    fn gate(&self, key: &str) -> Arc<Mutex<()>> {
        let mut gates = self.gates.lock();
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(key).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        let gate = Arc::default();
        gates.insert(key.to_owned(), Arc::downgrade(&gate));
        gate
    }

    /// All items of a list.
    pub(super) async fn all<T: DeserializeOwned>(
        self: &Arc<Self>,
        list: &Resource,
    ) -> Result<Vec<T>> {
        let page = |offset| self.read::<Page<T>>(list, offset);
        let first = page(0).await?;
        ensure!(
            first.total <= MAX_ITEMS,
            "Spotify's list is too long for rspc"
        );
        let rest: Vec<_> = stream::iter((PAGE_SIZE..first.total).step_by(PAGE_SIZE))
            .map(page)
            .buffered(4)
            .try_collect()
            .await?;
        let mut items = first.items;
        items.extend(rest.into_iter().flat_map(|page| page.items));
        Ok(items)
    }
}
