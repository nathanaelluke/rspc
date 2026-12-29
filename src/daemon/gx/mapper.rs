//! Builds the map, searches for new songs and keeps both current.
use super::{
    DAY, Gx, MAX_RETRY_DELAY, MIN_UNPLAYED, busy,
    criteria::{self, Criteria, Inputs},
    demo, explore,
    galaxy::{Collection, Galaxy, Store},
    history::History,
    now, picker,
};
use crate::{
    daemon::{catalog::Catalog, engine::Engine},
    paths::read_json_or_default,
    spotify::discover,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

/// Look for new songs about once a day, in seconds.
const EXPLORE_AFTER: i64 = 20 * 60 * 60;
/// How often to check whether the map is out of date for an endless queue.
const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Redraw the map after this many plays.
const PLAYS_PER_REDRAW: u32 = 8;
/// Coalesce successive edits before rebuilding the map.
const DEBOUNCE: Duration = Duration::from_millis(50);
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(5);
const REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);
const MAP_CACHE_VERSION: u32 = 1;

/// Disk-cached built GX galaxy for instant cold-start availability across restarts.
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedMap {
    layout: u32,
    explored: i64,
    searched: HashMap<String, i64>,
    galaxy: Galaxy,
}

/// Keeps the map current. Runs for the life of the daemon.
pub async fn keep_map_current(engine: Arc<Engine>) {
    let gx = &engine.gx;
    if gx.state().saved.endless {
        gx.map_wake.notify_one();
    }
    let mut refreshed: Option<Instant> = None;
    let mut retry = FIRST_RETRY_DELAY;
    loop {
        let (endless, missing) = {
            let state = gx.state();
            let missing = state.search.failed_at.is_some() && state.map.galaxy.is_none();
            (state.saved.endless, missing)
        };
        // Whoever waits for the first map should not have to ask again.
        let missing = missing && *engine.clients.borrow() > 0;
        tokio::select! {
            () = gx.map_wake.notified() => {}
            () = tokio::time::sleep(CHECK_INTERVAL), if endless => {}
            () = tokio::time::sleep(retry), if missing => {
                retry = (2 * retry).min(MAX_RETRY_DELAY);
            }
        }
        tokio::time::sleep(DEBOUNCE).await;
        let mapper = Mapper::new(&engine);
        let (search, inputs) = gx.state().next_search();
        let updated = Box::pin(mapper.update(search, inputs)).await;
        if updated.is_ok() && refreshed.is_none_or(|at| at.elapsed() > REFRESH_AFTER) {
            match mapper.refresh(search).await {
                Ok(true) => refreshed = Some(Instant::now()),
                // Someone waits for songs, so the rest has to.
                Ok(false) => {}
                Err(error) => {
                    log::debug!("GX: old numbers stay: {error:#}");
                    refreshed = Some(Instant::now());
                }
            }
        }
        // Drawing a map needs several times what is kept of it.
        if !matches!(updated, Ok(false)) {
            mapper.catalog.trim_memory().await;
        }
        if updated.is_ok() {
            retry = FIRST_RETRY_DELAY;
        } else if !missing {
            // Do not hammer a server that is out of reach.
            tokio::time::sleep(FIRST_RETRY_DELAY).await;
        }
        gx.map_passes.send_modify(|n| *n += 1);
    }
}

/// How a search ended.
enum Outcome {
    Finished,
    Failed(anyhow::Error),
    /// The filters changed before it was over.
    Replaced,
}

enum UpdateOutcome {
    Idle,
    Built,
    Replaced,
}

pub(super) struct Mapper<'a> {
    gx: &'a Gx,
    /// History generation captured once per map pass.
    imports: u64,
    catalog: &'a Arc<Catalog>,
}

impl<'a> Mapper<'a> {
    pub fn new(engine: &'a Engine) -> Self {
        Self {
            gx: &engine.gx,
            imports: engine.gx.state().map.imports,
            catalog: &engine.catalog,
        }
    }

    /// Prepare the map for these filters and record the outcome. Returns whether
    /// there was anything to do.
    async fn update(&self, search: u64, inputs: Inputs) -> Result<bool> {
        let criteria = Gx::criteria(&inputs);
        let result = Box::pin(self.prepare(&criteria, search)).await;
        let galaxy = self.gx.state().map.galaxy.clone();
        let no_match = galaxy
            .filter(|_| matches!(result, Ok(UpdateOutcome::Built)))
            .and_then(|galaxy| {
                busy(|| {
                    let filter = picker::Filter::new(&galaxy, &criteria);
                    filter.unknown(&galaxy).map(str::to_owned)
                })
            });
        {
            let mut state = self.gx.state();
            state.working = false;
            state.search.running = false;
            if state.map.imports != self.imports {
                // The reload already invalidated the map and requested another pass.
                return Ok(false);
            }
            if !matches!(result, Ok(UpdateOutcome::Replaced)) {
                for order in &mut state.orders {
                    if order.search == search {
                        order.searched = true;
                    }
                }
                if let Some(active) = &mut state.active_order
                    && active.search == search
                {
                    active.searched = true;
                }
                if search == state.search.requested || !state.has_unsearched_order() {
                    state.search.finished = state.search.finished.max(search);
                }
                state.search.no_match = no_match.map(|term| (inputs, term));
            }
            if state.search.requested > state.search.finished || state.has_unsearched_order() {
                self.gx.map_wake.notify_one();
            }
            state.search.failed_at = result.is_err().then(Instant::now);
            if let Err(error) = &result {
                log::warn!("GX: {error:#}");
                if state.map.galaxy.as_ref().is_some_and(|map| map.partial) {
                    state.map.invalidate();
                }
                if state.map.galaxy.is_none() {
                    // Songs must not arrive when nobody expects them.
                    state.orders.clear();
                    state.problem = Some(format!("{error:#}"));
                }
            }
        }
        self.gx.notify();
        self.gx.queue_wake.notify_one();
        result.map(|outcome| !matches!(outcome, UpdateOutcome::Idle))
    }

    async fn prepare(&self, criteria: &Criteria, search: u64) -> Result<UpdateOutcome> {
        if self.catalog.account.is_demo() {
            self.show_demo().await?;
            return Ok(UpdateOutcome::Idle);
        }
        let (current, plays, last_search, retry) = {
            let state = self.gx.state();
            // An order that is still short of songs asked for this search.
            let retry = (state.orders.iter())
                .any(|order| order.search == search && order.extra_searches > 0);
            (
                state.map.galaxy.clone(),
                state.map.plays,
                state.search.last.clone(),
                retry,
            )
        };
        if let Some(galaxy) = &current {
            let due = last_search.is_none_or(|(explored, searched)| {
                self.needs_search((explored, &searched), galaxy, criteria, retry)
            });
            if plays < PLAYS_PER_REDRAW && !due {
                return Ok(UpdateOutcome::Idle);
            }
        } else {
            self.gx.set_working();
            if let Some(saved) = self.read_cached_map().await
                && saved.layout == MAP_CACHE_VERSION
                && !saved.galaxy.partial
                && !saved.galaxy.stars.is_empty()
                && now() - saved.explored <= EXPLORE_AFTER
            {
                let needs = self.needs_search(
                    (saved.explored, &saved.searched),
                    &saved.galaxy,
                    criteria,
                    retry,
                );
                {
                    let mut state = self.gx.state();
                    if state.map.imports == self.imports {
                        state.search.last = Some((saved.explored, saved.searched));
                    }
                }
                self.gx.publish_if_current(saved.galaxy, self.imports);
                if !needs {
                    return Ok(UpdateOutcome::Built);
                }
            }
        }
        let (collection, mut store) = self.load().await?;
        self.gx.set_working();
        // Songs that ended since then are not on this map.
        {
            let mut state = self.gx.state();
            state.map.plays = state.map.plays.saturating_sub(plays);
        }
        let galaxy = draw(&collection, &mut store).await?;
        let last_search = (store.explored, &store.searched);
        let result = if self.needs_search(last_search, &galaxy, criteria, retry) {
            self.gx.state().search.running = true;
            self.gx.set_working();
            let galaxy = Arc::new(galaxy);
            // The songs that are known already can be seen until then.
            if current.is_none() || plays >= PLAYS_PER_REDRAW {
                self.gx
                    .publish_if_current(Arc::clone(&galaxy), self.imports);
            }
            Box::pin(self.search(&collection, &mut store, galaxy, criteria, search)).await
        } else {
            self.gx.publish_if_current(galaxy, self.imports);
            Ok(UpdateOutcome::Built)
        };
        let built_galaxy = self
            .gx
            .state()
            .map
            .galaxy
            .clone()
            .filter(|g| !g.partial && !g.stars.is_empty());
        let explored = store.explored;
        let searched = store.searched.clone();
        // What was found before an error is worth saving.
        self.save_store(store, &collection).await?;
        if let Some(galaxy) = built_galaxy
            && let Err(error) = self.write_cached_map(explored, searched, galaxy).await
        {
            log::debug!("GX: could not cache map snapshot: {error:#}");
        }
        result
    }

    async fn show_demo(&self) -> Result<()> {
        if self.gx.state().map.galaxy.is_none() {
            self.gx.set_working();
            let (galaxy, history) = tokio::task::spawn_blocking(demo::galaxy).await?;
            let mut state = self.gx.state();
            if state.map.imports != self.imports {
                return Ok(());
            }
            state.history = Some(Arc::new(parking_lot::RwLock::new(history)));
            drop(state);
            self.gx.publish_if_current(galaxy, self.imports);
        }
        Ok(())
    }

    /// Whether to look for new songs. `retry` ignores that the same search found
    /// nothing before.
    pub(super) fn needs_search(
        &self,
        (explored, searched): (i64, &HashMap<String, i64>),
        galaxy: &Galaxy,
        criteria: &Criteria,
        retry: bool,
    ) -> bool {
        let now = now();
        if now - explored > EXPLORE_AFTER {
            return true;
        }
        let known = |term: &String| explore::is_known(&galaxy.about, searched, term, now);
        // Back off automatic searches for a day. An unfilled Add can retry.
        let found_nothing = searched
            .get(&criteria.key())
            .is_some_and(|at| now - at < DAY);
        (!found_nothing || retry)
            && criteria::wants(criteria.heard, false)
            && (!criteria.vibes.iter().all(known)
                || self.gx.count_new(galaxy, criteria) < MIN_UNPLAYED)
    }

    /// Load the library, the listening history and the metadata of their songs.
    async fn load(&self) -> Result<(Arc<Collection>, Store)> {
        let (mut store, history) = tokio::try_join!(self.read_store(), self.history())?;
        let library = self
            .catalog
            .gx_library(|library| {
                if self.gx.state().map.galaxy.is_none() {
                    let history = history.read().clone();
                    let initial = busy(|| Galaxy::initial(library, &history, &store, now()));
                    if !initial.stars.is_empty() {
                        self.gx.publish_if_current(initial, self.imports);
                    }
                }
            })
            .await?;
        let collection = busy(|| Collection::new(library, history.read().clone()));
        ensure!(
            !collection.heard.is_empty(),
            "GX needs songs to start from. Like or save some music first."
        );
        let songs = collection.heard.values();
        let uris = songs
            .filter_map(|(track, heard)| heard.spotify_uri.clone().or_else(|| track.uri.clone()));
        if let Err(error) = explore::load_metadata(self.catalog, &mut store, uris).await {
            log::warn!("GX: some songs are missing details: {error:#}");
        }
        match Box::pin(self.catalog.discover(discover::banned())).await {
            Ok(banned) => store.banned = banned.into_iter().collect(),
            Err(error) => log::debug!("GX: keeping the last list of hidden songs: {error:#}"),
        }
        Ok((Arc::new(collection), store))
    }

    /// Search for new songs and show them on the map.
    async fn search(
        &self,
        collection: &Arc<Collection>,
        store: &mut Store,
        galaxy: Arc<Galaxy>,
        criteria: &Criteria,
        search: u64,
    ) -> Result<UpdateOutcome> {
        let matching_before = busy(|| picker::count_matching(&galaxy, criteria));
        let found_before = store.found.len();
        let outcome = Box::pin(self.explore(collection, store, galaxy, criteria, search)).await;
        match &outcome {
            Outcome::Finished => {
                let count = store.found.len().saturating_sub(found_before);
                log::info!("GX: found {count} new songs");
                if now() - store.explored > EXPLORE_AFTER {
                    store.explored = now();
                }
            }
            Outcome::Failed(error) => log::warn!("GX: no new songs: {error:#}"),
            // The next search shows what this one found.
            Outcome::Replaced if store.found.len() <= explore::MAX_FOUND => {
                return Ok(UpdateOutcome::Replaced);
            }
            Outcome::Replaced => {}
        }
        // Known songs can play while new ones are out of reach.
        let mut galaxy = draw(collection, store).await?;
        if matches!(outcome, Outcome::Finished) {
            // Some may be in the queue by now, so count all songs that match.
            if busy(|| picker::count_matching(&galaxy, criteria)) <= matching_before {
                store.searched.insert(criteria.key(), now());
            }
            store.searched.retain(|_, at| now() - *at < explore::WEEK);
            let searched = &store.searched;
            store.about.retain(|term, _| searched.contains_key(term));
        }
        busy(|| explore::trim(&mut galaxy, criteria, store));
        self.gx.publish_if_current(galaxy, self.imports);
        match outcome {
            Outcome::Failed(error) => Err(error),
            Outcome::Finished => Ok(UpdateOutcome::Built),
            Outcome::Replaced => Ok(UpdateOutcome::Replaced),
        }
    }

    /// Run the steps of a search. The map is updated after each one, so that the
    /// first songs can play while the search goes on.
    async fn explore(
        &self,
        collection: &Arc<Collection>,
        store: &mut Store,
        mut galaxy: Arc<Galaxy>,
        criteria: &Criteria,
        search: u64,
    ) -> Outcome {
        let found_before = store.found.len();
        let (playlists, lookup_error) = tokio::select! {
            result = Box::pin(crate::daemon::catalog::in_background(
                explore::look_up(self.catalog, criteria, store, now())
            )) => result,
            () = self.search_replaced(search) => return Outcome::Replaced,
        };
        if store.about != galaxy.about || store.found.len() > found_before {
            match draw(collection, store).await {
                Ok(drawn) => {
                    galaxy = Arc::new(drawn);
                    self.gx
                        .publish_if_current(Arc::clone(&galaxy), self.imports);
                }
                Err(error) => return Outcome::Failed(error),
            }
        }
        let mut steps = busy(|| {
            explore::Search::new(self.catalog, &galaxy, criteria, &playlists, store, now())
        });
        loop {
            let step = tokio::select! {
                step = Box::pin(steps.step(store, now())) => step,
                () = self.search_replaced(search) => return Outcome::Replaced,
            };
            match step {
                Ok(true) => match draw(collection, store).await {
                    Ok(drawn) => self.gx.publish_if_current(drawn, self.imports),
                    Err(error) => return Outcome::Failed(error),
                },
                // Without an answer to the lookup, the text is still unknown.
                Ok(false) => return lookup_error.map_or(Outcome::Finished, Outcome::Failed),
                Err(error) => return Outcome::Failed(error),
            }
        }
    }

    /// Wait until another search is more important than this one.
    pub(super) async fn search_replaced(&self, search: u64) {
        loop {
            let changed = self.gx.search_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let state = self.gx.state();
                if state.map.imports != self.imports || state.next_search().0 != search {
                    return;
                }
            }
            changed.await;
        }
    }

    /// Refresh stale metadata. A new search interrupts it. Returns whether
    /// everything is up to date.
    async fn refresh(&self, search: u64) -> Result<bool> {
        if self.gx.files.is_none() {
            return Ok(true);
        }
        let mut store = self.read_store().await?;
        let mut changed = false;
        let result = loop {
            {
                let state = self.gx.state();
                if state.search.requested > search
                    || state.map.galaxy.is_none()
                    || !state.orders.is_empty()
                {
                    break Ok(false);
                }
            }
            match explore::refresh(self.catalog, &mut store, now()).await {
                Ok(true) => changed = true,
                Ok(false) => break Ok(true),
                Err(error) => break Err(error),
            }
        };
        if changed {
            let galaxy = self.gx.state().map.galaxy.clone();
            if let Some(mut galaxy) = galaxy {
                busy(|| Arc::make_mut(&mut galaxy).recount(&store));
                {
                    let map = &mut self.gx.state().map;
                    // An import in the meantime needs a new map, not this one.
                    if map.imports == self.imports && map.galaxy.is_some() {
                        map.galaxy = Some(galaxy);
                        map.version += 1;
                    }
                }
                self.gx.notify();
            }
            self.write_store(store).await?;
        }
        result
    }

    async fn history(&self) -> Result<Arc<parking_lot::RwLock<History>>> {
        if let Some(history) = &self.gx.state().history {
            return Ok(Arc::clone(history));
        }
        loop {
            let file = self.gx.files.as_ref().map(|files| files.plays.clone());
            let lock = Arc::clone(&self.gx.plays_write);
            let before = self.gx.state().map.plays;
            let history = tokio::task::spawn_blocking(move || {
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                History::load(file)
            })
            .await?;
            let mut state = self.gx.state();
            // A song that ended just now may be missing.
            if state.map.plays == before {
                let history = Arc::new(parking_lot::RwLock::new(history));
                if state.map.imports == self.imports {
                    state.history = Some(Arc::clone(&history));
                }
                return Ok(history);
            }
        }
    }

    async fn save_store(&self, mut store: Store, collection: &Collection) -> Result<()> {
        busy(|| explore::drop_unused_metadata(&mut store, collection));
        self.gx.state().search.last = Some((store.explored, store.searched.clone()));
        self.write_store(store).await
    }
    async fn read_store(&self) -> Result<Store> {
        let Some(files) = &self.gx.files else {
            return Ok(Store::default().current());
        };
        let path = files.store.clone();
        Ok(
            tokio::task::spawn_blocking(move || read_json_or_default::<Store>(&path).current())
                .await?,
        )
    }
    async fn write_store(&self, store: Store) -> Result<()> {
        let Some(files) = &self.gx.files else {
            return Ok(());
        };
        let path = files.store.clone();
        tokio::task::spawn_blocking(move || {
            crate::paths::write_private_file_atomic(&path, &serde_json::to_vec(&store)?)
        })
        .await?
        .context("save the map")
    }
    async fn read_cached_map(&self) -> Option<SavedMap> {
        let path = self.gx.files.as_ref()?.map.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&path).ok()?;
            serde_json::from_slice::<SavedMap>(&bytes).ok()
        })
        .await
        .ok()
        .flatten()
    }
    async fn write_cached_map(
        &self,
        explored: i64,
        searched: HashMap<String, i64>,
        galaxy: Arc<Galaxy>,
    ) -> Result<()> {
        let Some(files) = &self.gx.files else {
            return Ok(());
        };
        let path = files.map.clone();
        tokio::task::spawn_blocking(move || {
            let snapshot = SavedMap {
                layout: MAP_CACHE_VERSION,
                explored,
                searched,
                galaxy: (*galaxy).clone(),
            };
            crate::paths::write_private_file_atomic(&path, &serde_json::to_vec(&snapshot)?)
        })
        .await?
        .context("save cached GX map")
    }
}

/// Arrange all songs on a new map. The store keeps their positions.
async fn draw(collection: &Arc<Collection>, store: &mut Store) -> Result<Galaxy> {
    let collection = Arc::clone(collection);
    let mut taken = std::mem::take(store);
    let drawn = tokio::task::spawn_blocking(move || {
        let galaxy = Galaxy::assemble(&collection, &mut taken, now());
        (galaxy, taken)
    });
    let (galaxy, taken) = drawn.await.context("drawing the GX map failed")?;
    *store = taken;
    Ok(galaxy)
}
