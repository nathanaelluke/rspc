//! GX adds known and new songs to the queue.
//! It builds a similarity map locally from the library and listening history.
//! It queries Spotify for search terms, recommendations and metadata.
mod criteria;
mod demo;
mod explore;
mod galaxy;
mod history;
mod links;
mod mapper;
mod picker;
mod regions;
mod report;
mod session;
mod space;
mod tags;
mod tsne;
mod vibe;
mod vibe_text;

use super::{Subsystem, engine::Engine};
use crate::{config::GxSettings, model::TrackInfo, paths::read_json_or_default};
use anyhow::{Context, Result, ensure};
use criteria::{Criteria, Inputs};
use futures::FutureExt;
use galaxy::Galaxy;
pub(super) use history::key as song_key;
use history::{History, Play};
pub use mapper::keep_map_current;
use parking_lot::{Mutex, MutexGuard};
use picker::{Pick, PickHistory};
use serde::{Deserialize, Serialize};
pub use session::{Session, keep_queue_filled};
use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, watch};

/// Only clients that explicitly subscribe receive GX events.
const DAY: i64 = 24 * 60 * 60;
/// Start a new search below this many matching unplayed songs.
const MIN_UNPLAYED: usize = 40;
/// Longest wait before a failed map build is tried again.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);
/// How long clients cannot trigger another attempt after a failed one.
const FAILURE_PAUSE: Duration = Duration::from_secs(30);

/// A song that GX added to the queue.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Planned {
    id: u32,
    batch: u32,
    /// Automatically queued by endless mode.
    #[serde(default)]
    endless: bool,
    name: String,
    title: String,
    artist: String,
    #[serde(flatten)]
    pick: Pick,
}

/// The part of the state that survives a restart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    inputs: Inputs,
    /// Add songs whenever the queue is about to end.
    endless: bool,
    batch: u32,
    planned: Vec<Planned>,
    memory: PickHistory,
}

/// A pending request to queue similar songs.
struct Order {
    count: usize,
    /// The criteria at the time of the order.
    inputs: Inputs,
    /// The search that this order waits for.
    search: u64,
    /// Whether this order's search has completed.
    searched: bool,
    /// Searches made for this order alone.
    extra_searches: u32,
    added: HashSet<String>,
    artists: Vec<String>,
    /// Last map used for a partial batch. Wait for a new one before picking again.
    picked_from: Option<u64>,
    /// Whether the current search has yielded any picks.
    search_helped: bool,
    /// Seed song shared across batches.
    center: Option<String>,
}

#[derive(Default)]
struct MapState {
    galaxy: Option<Arc<Galaxy>>,
    /// Number of maps built so far, which identifies the current one.
    built: u64,
    /// Incremented when clients need to fetch the map again, for example after
    /// a filter change.
    version: u64,
    /// The last map sent to a client.
    sent: Option<report::SentMap>,
    /// Cached `gx_new_that_fit` count: `(version, plays, rev, computed_at, fit)`.
    fit_cache: Option<(u64, u32, u64, Instant, usize)>,
    /// Songs played since the map was built.
    plays: u32,
    /// Incremented by a history import, which makes a running build obsolete.
    imports: u64,
}

#[derive(Default)]
struct SearchState {
    /// Number of the latest search that was requested, and of the last one that
    /// ended.
    requested: u64,
    finished: u64,
    running: bool,
    /// Time of the last exploration, and of the last search by query.
    last: Option<(i64, HashMap<String, i64>)>,
    /// The filters of the last search, and their Vibe text without any match.
    no_match: Option<(Inputs, String)>,
    failed_at: Option<Instant>,
}
impl SearchState {
    fn pending(&self) -> bool {
        self.running || self.requested > self.finished
    }
}

/// What to do about a song that failed.
#[derive(Default)]
struct Recovery {
    failed: Option<u32>,
    /// Consecutive failures.
    failures: u32,
    /// Queue ID and position in milliseconds at interruption.
    interrupted: Option<(u32, u64)>,
    /// Retry an interrupted song only once.
    retried: Option<u32>,
}

struct ActiveOrder {
    search: u64,
    searched: bool,
    inputs: Inputs,
    count: usize,
}

#[derive(Default)]
struct State {
    config: GxSettings,
    saved: Saved,
    /// Read when GX is first used.
    history: Option<Arc<parking_lot::RwLock<History>>>,
    map: MapState,
    search: SearchState,
    recovery: Recovery,
    orders: Vec<Order>,
    /// Order currently being filled by `Session::fill_order`.
    active_order: Option<ActiveOrder>,
    /// Counts cleared queues. Songs chosen before the last one are discarded.
    clears: u64,
    /// A map is being built or a search runs.
    working: bool,
    problem: Option<String>,
    /// The filters changed, so choose the upcoming endless songs again.
    replan: bool,
    /// Playback ended for lack of songs. Resume it as soon as there are some.
    out_of_songs: bool,
}
impl State {
    /// The next search and its filters. Outstanding orders come first.
    fn next_search(&self) -> (u64, Inputs) {
        if let Some(order) = &self.active_order
            && !order.searched
        {
            return (order.search, order.inputs.clone());
        }
        let mut orders = self.orders.iter();
        let waiting = orders.find(|order| !order.searched);
        waiting.map_or_else(
            || (self.search.requested, self.saved.inputs.clone()),
            |order| (order.search, order.inputs.clone()),
        )
    }
    fn has_unsearched_order(&self) -> bool {
        self.active_order
            .as_ref()
            .is_some_and(|order| !order.searched)
            || self.orders.iter().any(|order| !order.searched)
    }
    fn waiting_count(&self) -> usize {
        self.orders.iter().map(|order| order.count).sum::<usize>()
            + self.active_order.as_ref().map_or(0, |order| order.count)
    }
    fn songs(&self, inputs: &Inputs) -> usize {
        criteria::songs(inputs, self.config.songs).0
    }
    fn has_planned(&self, id: u32) -> bool {
        self.saved.planned.iter().any(|song| song.id == id)
    }
    /// Forget planned songs that are not in this queue.
    fn keep_planned(&mut self, queue: &[u32]) {
        let live: HashSet<u32> = queue.iter().copied().collect();
        self.saved.planned.retain(|song| live.contains(&song.id));
    }
}

pub struct Files {
    saved: PathBuf,
    plays: PathBuf,
    store: PathBuf,
}
impl Files {
    pub fn next_to(queue: &Path) -> Self {
        Self {
            saved: queue.with_extension("gx.json"),
            plays: plays_file(),
            store: crate::paths::cache().join("gx.json"),
        }
    }
}

/// The state shared by the player, the clients and the two GX tasks.
pub struct Gx {
    /// Disabled in demo mode.
    files: Option<Files>,
    state: Mutex<State>,
    plays_write: Arc<std::sync::Mutex<()>>,
    last_play_write: Mutex<Option<tokio::task::JoinHandle<()>>>,
    events: watch::Sender<HashMap<Subsystem, u64>>,
    /// Wakes the task that fills the queue.
    queue_wake: Notify,
    /// Counts finished queue passes.
    queue_passes: watch::Sender<u64>,
    /// Wakes the task that builds the map.
    map_wake: Notify,
    /// Counts finished map passes.
    map_passes: watch::Sender<u64>,
    /// Signals that a running search may be obsolete.
    search_changed: Notify,
    dirty: AtomicBool,
    /// Monotonic counter bumped whenever saved session data changes.
    saved_rev: std::sync::atomic::AtomicU64,
}

/// Run slow work without blocking the player.
fn busy<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let shared = Handle::try_current()
        .is_ok_and(|runtime| runtime.runtime_flavor() == RuntimeFlavor::MultiThread);
    if shared {
        tokio::task::block_in_place(work)
    } else {
        work()
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn plays_file() -> PathBuf {
    crate::paths::state().join("plays.jsonl")
}
/// Add the plays from a download of Spotify's streaming history.
pub fn import_history(source: &Path) -> Result<usize> {
    history::import(source, &plays_file())
}

impl Gx {
    /// Without files, it only exists in memory.
    pub fn new(files: Option<Files>, events: watch::Sender<HashMap<Subsystem, u64>>) -> Self {
        let saved = files
            .as_ref()
            .map(|files| read_json_or_default::<Saved>(&files.saved))
            .unwrap_or_default();
        Self {
            files,
            state: Mutex::new(State {
                saved,
                ..Default::default()
            }),
            plays_write: Arc::new(std::sync::Mutex::new(())),
            last_play_write: Mutex::new(None),
            events,
            queue_wake: Notify::new(),
            queue_passes: watch::Sender::new(0),
            map_wake: Notify::new(),
            map_passes: watch::Sender::new(0),
            search_changed: Notify::new(),
            dirty: AtomicBool::new(false),
            saved_rev: std::sync::atomic::AtomicU64::new(0),
        }
    }
    pub fn configure(&self, config: GxSettings) {
        self.state().config = config;
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }
    /// Tell the clients that something changed.
    fn notify(&self) {
        self.events.send_modify(|events| {
            let count = events.entry(Subsystem::Gx).or_default();
            *count = count.wrapping_add(1);
        });
    }
    fn criteria(inputs: &Inputs) -> Criteria {
        criteria::read(inputs, chrono::Utc::now()).0
    }

    /// Mark the session for the next queue flush.
    fn save(&self) {
        self.saved_rev.fetch_add(1, Ordering::Relaxed);
        self.dirty.store(true, Ordering::Relaxed);
    }
    /// The daemon serializes session and queue writes.
    pub async fn flush(&self) -> Result<()> {
        let Some(files) = &self.files else {
            return Ok(());
        };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let saved = self.state().saved.clone();
        let path = files.saved.clone();
        let written = tokio::task::spawn_blocking(move || {
            crate::paths::write_private_file_atomic(&path, &serde_json::to_vec(&saved)?)
        });
        let written = written.await.map_err(Into::into).and_then(|result| result);
        if written.is_err() {
            self.save();
        }
        written.context("saving GX")
    }

    /// Number of new songs that match and were not picked lately.
    fn count_new(&self, galaxy: &Galaxy, criteria: &Criteria) -> usize {
        self.count_new_from(galaxy, criteria, 0.0)
    }
    fn count_new_from(&self, galaxy: &Galaxy, criteria: &Criteria, min_strength: f32) -> usize {
        // Release the session lock before counting.
        let (history, memory) = {
            let state = self.state();
            (state.history.clone(), state.saved.memory.clone())
        };
        busy(|| match history {
            Some(history) => {
                let history = history.read();
                picker::count_new(galaxy, criteria, &history, &memory, min_strength)
            }
            None => picker::count_new(galaxy, criteria, &History::default(), &memory, min_strength),
        })
    }
    /// How many of the wanted songs can be picked before the search completes.
    fn available_early(&self, galaxy: &Galaxy, criteria: &Criteria, count: usize) -> usize {
        let searched = |term: &String| galaxy.about.contains_key(term);
        // Unless the text is a genre, its meaning is still unknown.
        let genre = |term: &String| galaxy.words.names().contains(term);
        let mut vibes = criteria.vibes.iter();
        let clear = vibes.clone().all(|term| searched(term) || genre(term));
        // Partial matches are worse than what the search will find.
        let min_strength = if vibes.all(searched) {
            0.0
        } else {
            picker::CLEAR_GENRE
        };
        let new = self.count_new_from(galaxy, criteria, min_strength);
        if picker::has_enough(new, count) {
            count
        } else if clear {
            picker::usable_during_search(new).min(count)
        } else {
            0
        }
    }

    pub fn listened(&self, track: &TrackInfo, ms: u64, skipped: bool) {
        if ms < 1000 && !skipped || track.name.is_empty() {
            return;
        }
        let play = Play::new(track, ms, skipped);
        let (history, path) = {
            let mut state = self.state();
            state.recovery.failures = 0;
            if !state.config.listening_history {
                return;
            }
            state.map.plays += 1;
            (
                state.history.clone(),
                self.files.as_ref().map(|files| files.plays.clone()),
            )
        };
        if let Some(history) = history {
            history.write().record_in_memory(play.clone());
        }
        let Some(path) = path else {
            return;
        };
        let lock = Arc::clone(&self.plays_write);
        let write = move || {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(error) = History::write(&path, &play) {
                log::warn!("{error:#}");
            }
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let handle = runtime.spawn_blocking(write);
            *self.last_play_write.lock() = Some(handle);
        } else {
            write();
        }
    }

    pub async fn flush_history(&self) {
        let handle = self.last_play_write.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    /// Build the first map, now that a client wants to see it.
    pub fn request_map(&self) {
        let state = self.state();
        // Clients ask again after every change; do not try again each time.
        let failed_lately = (state.search.failed_at).is_some_and(|at| at.elapsed() < FAILURE_PAUSE);
        if state.map.galaxy.is_none() && !state.working && !failed_lately {
            drop(state);
            self.map_wake.notify_one();
        }
    }
    /// Build a new map, because the listening history was imported again.
    pub fn reload(&self) {
        let mut state = self.state();
        state.history = None;
        state.map.galaxy = None;
        state.map.version += 1;
        state.map.imports += 1;
        drop(state);
        self.map_wake.notify_one();
    }
    /// Change the text of an input box.
    pub fn set(&self, name: &str, value: &str) -> Result<()> {
        {
            let mut state = self.state();
            let before = state.saved.inputs.clone();
            ensure!(
                state.saved.inputs.set(name, value),
                "unknown GX setting: {name}"
            );
            if state.saved.inputs == before {
                return Ok(());
            }
            if Self::criteria(&before) != Self::criteria(&state.saved.inputs) {
                state.map.version += 1;
                state.search.requested += 1;
                state.replan |= state.saved.endless;
                state.problem = None;
            } else if state.songs(&before) != state.songs(&state.saved.inputs) {
                state.replan |= state.saved.endless;
            }
        }
        self.save();
        self.notify();
        self.search_changed.notify_waiters();
        self.queue_wake.notify_one();
        self.map_wake.notify_one();
        Ok(())
    }

    /// Show a new map.
    fn publish(&self, galaxy: impl Into<Arc<Galaxy>>) {
        let mut state = self.state();
        state.map.galaxy = Some(galaxy.into());
        state.map.version += 1;
        state.map.built += 1;
        state.problem = None;
        drop(state);
        self.notify();
        self.queue_wake.notify_one();
    }
    fn set_working(&self) {
        let mut state = self.state();
        if !state.working {
            state.working = true;
            drop(state);
            self.notify();
        }
    }
    fn set_problem(&self, text: &str) {
        let mut state = self.state();
        if state.problem.as_deref() != Some(text) {
            state.problem = Some(text.to_owned());
            drop(state);
            self.notify();
        }
    }

    /// The user cleared the queue. Ends endless mode and all orders.
    pub fn queue_cleared(&self) {
        {
            let mut state = self.state();
            state.orders.clear();
            state.active_order = None;
            state.clears += 1;
            state.out_of_songs = false;
            self.search_changed.notify_waiters();
            if !state.saved.endless && state.saved.planned.is_empty() {
                return;
            }
            state.saved.endless = false;
            state.saved.planned.clear();
        }
        self.save();
        self.notify();
    }
    /// Playback reached the end of the queue. An endless queue resumes it.
    pub fn queue_ended(&self) {
        let mut state = self.state();
        state.out_of_songs = state.saved.endless;
    }
    /// The user started or stopped something else, so do not interfere with it.
    pub fn playback_taken_over(&self) {
        let mut state = self.state();
        state.out_of_songs = false;
        state.recovery.failed = None;
        state.recovery.interrupted = None;
    }
    pub fn song_interrupted(&self, id: u32, position_ms: u64) {
        let mut state = self.state();
        if state.has_planned(id) {
            state.recovery.interrupted = Some((id, position_ms));
        }
    }
    pub fn clear_failed(&self, id: u32) {
        let mut state = self.state();
        if state.recovery.failed == Some(id) {
            state.recovery.failed = None;
        }
    }
    pub fn song_failed(&self, id: Option<u32>) {
        let mut state = self.state();
        if let Some(id) = id
            && state.has_planned(id)
        {
            state.recovery.failed = Some(id);
            drop(state);
            self.queue_wake.notify_one();
        }
    }
}

/// Run a GX task. If it crashes, the music goes on without GX.
pub async fn run(engine: Arc<Engine>, task: impl Future<Output = ()>) {
    if AssertUnwindSafe(task).catch_unwind().await.is_err() {
        {
            let mut state = engine.gx.state();
            state.working = false;
            state.search.running = false;
            state.problem = Some("GX crashed. Run rspc stop and open rspc again.".into());
        }
        engine.gx.notify();
    }
}

#[cfg(test)]
mod tests;
