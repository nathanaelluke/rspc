//! GX adds known and new songs to the queue.
//! It builds a similarity map locally from the library and listening history.
//! It queries Spotify for search terms, recommendations and metadata.
mod criteria;
mod demo;
mod explore;
mod galaxy;
mod history;
mod links;
mod picker;
mod regions;
mod session;
mod space;
mod tags;
mod vibe;
mod vibe_text;

use super::{catalog::Catalog, engine::Engine, protocol::clean};
use crate::{config::GxSettings, model::TrackInfo};
use anyhow::{Context, Result, ensure};
use criteria::{Criteria, Inputs};
use futures::FutureExt;
use galaxy::{Collection, Galaxy, Store};
pub(super) use history::key as song_key;
use history::{History, Play};
use parking_lot::{Mutex, MutexGuard};
use picker::{Pick, PickHistory};
use regions::View;
use serde::{Deserialize, Serialize};
use serde_json::json;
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
use tokio::sync::Notify;

/// Only clients that explicitly subscribe receive GX events.
pub const EVENT: &str = "rspc_gx";
const DAY: i64 = 24 * 60 * 60;
const EXPLORE_AFTER: i64 = 20 * 60 * 60;
/// How often to check whether the map is out of date for an endless queue.
const CHECK_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Redraw the map after this many plays.
const PLAYS_PER_REDRAW: u32 = 8;
/// Start a new search below this many matching unplayed songs.
const MIN_UNPLAYED: usize = 40;
/// Coalesce successive edits before rebuilding the map.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// Minimum and maximum backoff after a failed initial map build.
const RETRY_DELAYS: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(60));
const REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);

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

#[derive(Serialize)]
struct Shown<'a> {
    #[serde(flatten)]
    song: &'a Planned,
    /// Index into the map version returned with this snapshot.
    star: Option<usize>,
}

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
    asked: u64,
    added: HashSet<String>,
    artists: Vec<String>,
    rounds: u32,
    /// Last map used for a partial batch. Wait for a new one before picking again.
    drawn: Option<u64>,
    /// Whether this search has yielded any picks.
    useful: bool,
    /// Seed song shared across batches.
    center: Option<String>,
}

#[derive(Default)]
struct State {
    config: GxSettings,
    saved: Saved,
    /// Read when GX is first used.
    history: Option<Arc<History>>,
    galaxy: Option<Arc<Galaxy>>,
    /// Last exploration time and per-query search times.
    looked: Option<(i64, HashMap<String, i64>)>,
    /// Cached wire representation, keyed by map version.
    shown: Option<(u64, Arc<str>)>,
    /// Incremented by a history import, which makes a running map build obsolete.
    reloads: u64,
    /// Discard in-flight picks if the user clears the queue.
    cleared: u64,
    /// Songs played since the map was built.
    plays: u32,
    /// Incremented when clients need to fetch the map again.
    version: u64,
    maps: u64,
    working: bool,
    problem: Option<String>,
    failed_at: Option<Instant>,
    orders: Vec<Order>,
    /// Latest requested and completed search revisions.
    asked: u64,
    answered: u64,
    searching: bool,
    unknown: Option<(Inputs, String)>,
    replan: bool,
    /// Resume playback as soon as the queue has another song.
    dry: bool,
    failed: Option<u32>,
    failures: u32,
    /// Queue ID and position in milliseconds at interruption.
    interrupted: Option<(u32, u64)>,
    /// Retry an interrupted song only once.
    resumed: Option<u32>,
}
impl State {
    /// Finish outstanding orders before searching for the current filters.
    fn question(&self) -> (u64, Inputs) {
        let waiting = self.orders.iter().find(|order| order.asked > self.answered);
        waiting.map_or_else(
            || (self.asked, self.saved.inputs.clone()),
            |order| (order.asked, order.inputs.clone()),
        )
    }
    fn songs(&self, inputs: &Inputs) -> usize {
        criteria::songs(inputs, self.config.songs).0
    }
    fn has_planned(&self, id: u32) -> bool {
        self.saved.planned.iter().any(|song| song.id == id)
    }
    fn forget(&mut self, queue: &[u32]) {
        let live: HashSet<u32> = queue.iter().copied().collect();
        self.saved.planned.retain(|song| live.contains(&song.id));
    }
}

struct Files {
    saved: PathBuf,
    plays: PathBuf,
    store: PathBuf,
}

pub struct Gx {
    /// Disabled in demo mode.
    files: Option<Files>,
    state: Mutex<State>,
    feed: Notify,
    prepare: Notify,
    /// Wake the mapper so it can cancel an obsolete query.
    typed: Notify,
    dirty: AtomicBool,
}

/// Start background work without blocking the player.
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

fn read_json<T: for<'a> Deserialize<'a> + Default>(path: &Path) -> T {
    let read = match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(anyhow::Error::from),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(error) => Err(error.into()),
    };
    read.unwrap_or_else(|error| {
        log::warn!("ignoring unreadable {}: {error}", path.display());
        T::default()
    })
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
    pub fn new(demo: bool, queue: &Path) -> Self {
        // Tests with a real catalog must not write to the user's files.
        let files = (!demo && !cfg!(test)).then(|| Files {
            saved: queue.with_extension("gx.json"),
            plays: plays_file(),
            store: crate::paths::cache().join("gx.json"),
        });
        let saved = files
            .as_ref()
            .map(|files| read_json::<Saved>(&files.saved))
            .unwrap_or_default();
        Self {
            files,
            state: Mutex::new(State {
                saved,
                ..Default::default()
            }),
            feed: Notify::new(),
            prepare: Notify::new(),
            typed: Notify::new(),
            dirty: AtomicBool::new(false),
        }
    }
    pub fn configure(&self, config: GxSettings) {
        self.state().config = config;
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }
    /// Mark the session for the next queue flush.
    fn save(&self) {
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
    fn fresh(&self, galaxy: &Galaxy, criteria: &Criteria) -> usize {
        self.count_new_from(galaxy, criteria, 0.0)
    }
    fn count_new_from(&self, galaxy: &Galaxy, criteria: &Criteria, least: f32) -> usize {
        // Release the session lock before calling the player.
        let (history, memory) = {
            let state = self.state();
            (
                state.history.clone().unwrap_or_default(),
                state.saved.memory.clone(),
            )
        };
        busy(|| picker::fresh(galaxy, criteria, &history, &memory, least))
    }
    /// Songs that can be picked before the search completes.
    fn choice(&self, galaxy: &Galaxy, criteria: &Criteria, count: usize) -> usize {
        let known = |term: &String| galaxy.about.contains_key(term);
        // Unless the text is a genre, its meaning is still unknown.
        let genre = |term: &String| galaxy.words.names().contains(term);
        let clear = criteria.vibes.iter().all(|term| known(term) || genre(term));
        // Partial matches are worse than what the search will find.
        let searched = criteria.vibes.iter().all(known);
        let fresh = self.count_new_from(
            galaxy,
            criteria,
            if searched { 0.0 } else { picker::CLEAR_GENRE },
        );
        if picker::has_enough(fresh, count) {
            count
        } else if clear {
            picker::choice(fresh).min(count)
        } else {
            0
        }
    }
    fn criteria(inputs: &Inputs) -> Criteria {
        criteria::read(inputs, chrono::Utc::now()).0
    }

    pub fn listened(&self, track: &TrackInfo, ms: u64, skipped: bool) {
        if ms < 1000 && !skipped || track.name.is_empty() {
            return;
        }
        let play = Play::new(track, ms, skipped);
        let mut state = self.state();
        state.failures = 0;
        if !state.config.listening_history {
            return;
        }
        state.plays += 1;
        let result = match (&mut state.history, &self.files) {
            (Some(history), _) => Arc::make_mut(history).add(play),
            (None, Some(files)) => History::write(&files.plays, &play),
            (None, None) => Ok(()),
        };
        if let Err(error) = result {
            log::warn!("{error:#}");
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> serde_json::Value {
        serde_json::from_str(&self.session_json()).unwrap()
    }

    pub fn session_json(&self) -> String {
        #[derive(Serialize)]
        struct Session<'a> {
            endless: bool,
            ready: bool,
            busy: bool,
            problem: Option<String>,
            inputs: Inputs,
            problems: std::collections::BTreeMap<&'static str, String>,
            version: u64,
            heard: usize,
            new: usize,
            picks: Vec<Shown<'a>>,
        }

        // Take one consistent snapshot. Playback can update history while a
        // client is resolving the picks and encoding a long queue.
        let state = self.state();
        let galaxy = state.galaxy.clone();
        let planned = state.saved.planned.clone();
        let inputs = state.saved.inputs.clone();
        let usual = state.config.songs;
        let unknown = state
            .unknown
            .as_ref()
            .filter(|(asked, _)| asked.sound == inputs.sound)
            .map(|(_, term)| term.clone());
        let mut session = Session {
            endless: state.saved.endless,
            ready: galaxy.is_some(),
            busy: state.working,
            problem: state.problem.clone(),
            inputs,
            problems: Default::default(),
            version: state.version,
            heard: 0,
            new: 0,
            picks: Vec::new(),
        };
        drop(state);
        session.problems = criteria::read(&session.inputs, chrono::Utc::now()).1;
        session.problems.extend(
            criteria::songs(&session.inputs, usual)
                .1
                .map(|text| ("songs", text)),
        );
        if let Some(term) = unknown {
            session
                .problems
                .insert("sound", format!("Nothing was found for \"{term}\""));
        }
        if let Some(galaxy) = &galaxy {
            session.new = galaxy.unheard();
            session.heard = galaxy.stars.len() - session.new;
        }
        session.picks = planned
            .iter()
            .map(|song| Shown {
                song,
                star: galaxy
                    .as_ref()
                    .and_then(|galaxy| galaxy.location(&song.pick.uri)),
            })
            .collect();
        serde_json::to_string(&session).expect("GX session is valid JSON")
    }

    /// Omit song titles and the typed vibe, which may name a person.
    pub fn diagnostics(&self) -> String {
        let (galaxy, inputs, mut lines) = {
            let state = self.state();
            let saved = &state.saved;
            let waiting: usize = state.orders.iter().map(|order| order.count).sum();
            let lines = format!(
                "gx_endless: {}\ngx_working: {}\ngx_searching: {}\ngx_waiting: {waiting}\ngx_planned: {}\ngx_vibe: {}\ngx_vibe_unknown: {}\ngx_problem: {}\n",
                u8::from(saved.endless),
                u8::from(state.working),
                u8::from(state.searching),
                saved.planned.len(),
                u8::from(!saved.inputs.sound.is_empty()),
                u8::from(state.unknown.is_some()),
                clean(state.problem.as_deref().unwrap_or_default()),
            );
            (state.galaxy.clone(), saved.inputs.clone(), lines)
        };
        for (name, text) in [
            ("released", &inputs.released),
            ("plays", &inputs.plays),
            ("listeners", &inputs.listeners),
            ("heard", &inputs.heard),
            ("known", &inputs.known),
            ("songs", &inputs.songs),
        ] {
            lines += &format!("gx_{name}: {}\n", clean(text));
        }
        let (songs, new, fit) = galaxy.map_or((0, 0, 0), |galaxy| {
            let fit = self.fresh(&galaxy, &Self::criteria(&inputs));
            (galaxy.stars.len(), galaxy.unheard(), fit)
        });
        format!("{lines}gx_map: {songs}\ngx_map_new: {new}\ngx_new_that_fit: {fit}\n")
    }

    /// Each star encodes x, y, heard, matches, then one region index per view.
    pub fn stars(&self) -> Arc<str> {
        let (galaxy, inputs, version) = {
            let state = self.state();
            // Every client asks for the same.
            if let Some((version, shown)) = &state.shown
                && *version == state.version
            {
                return Arc::clone(shown);
            }
            (
                state.galaxy.clone(),
                state.saved.inputs.clone(),
                state.version,
            )
        };
        let Some(galaxy) = galaxy else {
            let empty = json!({"version": version, "regions": {}, "stars": []});
            return empty.to_string().into();
        };
        let shown: Arc<str> = busy(|| Self::draw(&galaxy, &inputs, version)).into();
        let mut state = self.state();
        if state.version == version {
            state.shown = Some((version, Arc::clone(&shown)));
        }
        shown
    }
    fn draw(galaxy: &Galaxy, inputs: &Inputs, version: u64) -> String {
        #[derive(Serialize)]
        struct Stars<'a> {
            version: u64,
            regions: HashMap<&'a str, &'a [regions::Region]>,
            stars: Vec<[i32; 8]>,
        }
        let criteria = Self::criteria(inputs);
        let filter = picker::Filter::new(galaxy, &criteria);
        let views = View::ALL.map(|view| galaxy.division(view));
        let small = |v: f32| (v * 1000.0).round() as i32;
        let stars: Vec<_> = galaxy
            .stars
            .iter()
            .enumerate()
            .map(|(i, star)| {
                let region = |view: usize| views[view].1[i].map_or(-1, |region| region as i32);
                [
                    small(star.at[0]),
                    small(star.at[1]),
                    i32::from(star.heard.is_some()),
                    i32::from(filter.allows(star) && picker::wanted(&criteria, star)),
                    region(0),
                    region(1),
                    region(2),
                    region(3),
                ]
            })
            .collect();
        let regions = views.iter().map(|(regions, _)| regions.as_slice());
        let names = View::ALL.map(View::name);
        let shown = Stars {
            version,
            regions: names.into_iter().zip(regions).collect(),
            stars,
        };
        serde_json::to_string(&shown).expect("numbers and names are valid JSON")
    }
}

/// Restart a failed GX task without interrupting playback.
pub async fn keep_running<F: Future<Output = ()>>(
    engine: Arc<Engine>,
    part: impl Fn(Arc<Engine>) -> F,
) {
    let mut wait = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let run = AssertUnwindSafe(part(Arc::clone(&engine))).catch_unwind();
        if run.await.is_ok() {
            return;
        }
        log::error!("GX stopped unexpectedly and starts again");
        {
            let mut state = engine.gx.state();
            state.working = false;
            state.searching = false;
            // The same search might end the same way.
            state.answered = state.asked;
            state.problem = Some("Something went wrong. Please try again.".into());
        }
        engine.gx_changed();
        if started.elapsed() > RETRY_DELAYS.1 {
            wait = Duration::from_secs(1);
        }
        tokio::time::sleep(wait).await;
        wait = (2 * wait).min(RETRY_DELAYS.1);
        engine.gx.feed.notify_one();
    }
}

impl Engine {
    fn gx_changed(&self) {
        self.changed(vec![EVENT]);
    }
    pub fn gx_wanted(&self) {
        let state = self.gx.state();
        // Clients ask again after every change; do not try again each time.
        let waiting = state
            .failed_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30));
        if state.galaxy.is_none() && !state.working && !waiting {
            drop(state);
            self.gx.prepare.notify_one();
        }
    }
    pub fn gx_set(&self, name: &str, value: &str) -> Result<()> {
        {
            let mut state = self.gx.state();
            let before = state.saved.inputs.clone();
            ensure!(
                state.saved.inputs.set(name, value),
                "unknown GX setting: {name}"
            );
            if state.saved.inputs == before {
                return Ok(());
            }
            if Gx::criteria(&before) != Gx::criteria(&state.saved.inputs) {
                state.version += 1;
                state.asked += 1;
                state.replan |= state.saved.endless;
                state.problem = None;
            } else if state.songs(&before) != state.songs(&state.saved.inputs) {
                state.replan |= state.saved.endless;
            }
        }
        self.gx.save();
        self.gx_changed();
        self.gx.typed.notify_waiters();
        self.gx.feed.notify_one();
        self.gx.prepare.notify_one();
        Ok(())
    }
    pub fn gx_reload(&self) {
        let mut state = self.gx.state();
        state.history = None;
        state.galaxy = None;
        state.version += 1;
        state.reloads += 1;
        drop(state);
        self.gx.prepare.notify_one();
    }

    /// Keeps the queue filled. Runs for the life of the daemon.
    pub async fn gx_feeder(self: Arc<Self>) {
        let mut events = self.events.subscribe();
        loop {
            if let Err(error) = self.gx_feed().await {
                log::warn!("GX: {error:#}");
                self.gx.state().problem = Some(format!("{error:#}"));
                self.gx_changed();
            }
            tokio::select! {
                changed = events.changed() => if changed.is_err() { return },
                () = self.gx.feed.notified() => {}
            }
        }
    }
    /// Keeps the map current. Runs for the life of the daemon.
    pub async fn gx_mapper(self: Arc<Self>) {
        if self.gx.state().saved.endless {
            self.gx.prepare.notify_one();
        }
        let mut refreshed: Option<Instant> = None;
        let mut retry = RETRY_DELAYS.0;
        loop {
            let (endless, missing) = {
                let state = self.gx.state();
                let missing = state.failed_at.is_some() && state.galaxy.is_none();
                (state.saved.endless, missing)
            };
            // Whoever waits for the first map should not have to ask again.
            let missing = missing && *self.clients.borrow() > 0;
            tokio::select! {
                () = self.gx.prepare.notified() => {}
                () = tokio::time::sleep(CHECK_INTERVAL), if endless => {}
                () = tokio::time::sleep(retry), if missing => {
                    retry = (2 * retry).min(RETRY_DELAYS.1);
                }
            }
            tokio::time::sleep(DEBOUNCE).await;
            let (asked, inputs, reloads) = {
                let state = self.gx.state();
                let (asked, inputs) = state.question();
                (asked, inputs, state.reloads)
            };
            let criteria = Gx::criteria(&inputs);
            let result = Box::pin(self.gx_prepare(criteria.clone(), asked)).await;
            let failed = result.is_err();
            let worked = !matches!(result, Ok(false));
            let galaxy = self.gx.state().galaxy.clone();
            let unknown = galaxy.filter(|_| !failed).and_then(|galaxy| {
                busy(|| {
                    let filter = picker::Filter::new(&galaxy, &criteria);
                    filter.unknown(&galaxy).map(str::to_owned)
                })
            });
            {
                let mut state = self.gx.state();
                state.working = false;
                state.searching = false;
                state.answered = asked;
                state.unknown = unknown.map(|term| (inputs, term));
                if state.asked > asked {
                    self.gx.prepare.notify_one();
                }
                state.failed_at = failed.then(Instant::now);
                if state.reloads != reloads {
                    // This map does not know about the new history.
                    state.history = None;
                    state.galaxy = None;
                    self.gx.prepare.notify_one();
                }
                if let Err(error) = result {
                    log::warn!("GX: {error:#}");
                    if state.galaxy.is_none() {
                        // Songs must not arrive when nobody expects them.
                        state.orders.clear();
                        state.problem = Some(format!("{error:#}"));
                    }
                }
            }
            self.gx_changed();
            self.gx.feed.notify_one();
            if !failed && refreshed.is_none_or(|at| at.elapsed() > REFRESH_AFTER) {
                match self.gx_refresh(asked).await {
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
            if worked {
                self.catalog.trim_memory().await;
            }
            if !failed {
                retry = RETRY_DELAYS.0;
            } else if !missing {
                // Do not hammer a server that is out of reach.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }

    /// Wait until the active search is obsolete.
    async fn gx_moved_on(&self, asked: u64) {
        loop {
            let typed = self.gx.typed.notified();
            tokio::pin!(typed);
            typed.as_mut().enable();
            if self.gx.state().question().0 != asked {
                return;
            }
            typed.await;
        }
    }
    fn gx_due(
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
        let barren = searched
            .get(&format!("{criteria:?}"))
            .is_some_and(|at| now - at < DAY);
        (!barren || retry)
            && criteria::wants(criteria.heard, false)
            && (!criteria.vibes.iter().all(known) || self.gx.fresh(galaxy, criteria) < MIN_UNPLAYED)
    }

    fn gx_working(&self) {
        self.gx.state().working = true;
        self.gx_changed();
    }
    fn gx_publish(&self, galaxy: impl Into<Arc<Galaxy>>) {
        let mut state = self.gx.state();
        state.galaxy = Some(galaxy.into());
        state.version += 1;
        state.maps += 1;
        state.problem = None;
        drop(state);
        self.gx_changed();
        self.gx.feed.notify_one();
    }

    /// Refresh stale metadata. A new query interrupts the refresh.
    async fn gx_refresh(&self, asked: u64) -> Result<bool> {
        let Some(files) = &self.gx.files else {
            return Ok(true);
        };
        let mut store = Self::gx_store(Some(files.store.clone())).await?;
        let (mut changed, mut done) = (false, false);
        let result = loop {
            if self.gx.state().asked > asked {
                break Ok(());
            }
            match explore::refresh(&self.catalog, &mut store, now()).await {
                Ok(true) => changed = true,
                Ok(false) => {
                    done = true;
                    break Ok(());
                }
                Err(error) => break Err(error),
            }
        };
        if changed {
            let galaxy = self.gx.state().galaxy.clone();
            if let Some(mut galaxy) = galaxy {
                busy(|| Arc::make_mut(&mut galaxy).recount(&store));
                {
                    let mut state = self.gx.state();
                    // An import in the meantime needs a new map, not this one.
                    if state.galaxy.is_some() {
                        state.galaxy = Some(galaxy);
                        state.version += 1;
                    }
                }
                self.gx_changed();
            }
            Self::gx_write(Some(files.store.clone()), store).await?;
        }
        result.map(|()| done)
    }

    /// Return whether map preparation ran for this search revision.
    async fn gx_prepare(&self, criteria: Criteria, asked: u64) -> Result<bool> {
        let current = self.gx.state().galaxy.clone();
        let catalog: &Arc<Catalog> = &self.catalog;
        if self.catalog.demo {
            if current.is_none() {
                self.gx_working();
                let (galaxy, history) = tokio::task::spawn_blocking(demo::galaxy).await?;
                self.gx.state().history = Some(Arc::new(history));
                self.gx_publish(galaxy);
            }
            return Ok(false);
        }
        let store_file = self.gx.files.as_ref().map(|files| files.store.clone());
        let (plays, looked, retry) = {
            let state = self.gx.state();
            let retry = state
                .orders
                .iter()
                .any(|order| order.asked == asked && order.rounds > 0);
            (state.plays, state.looked.clone(), retry)
        };
        if let Some(galaxy) = &current {
            let due = looked.is_none_or(|(explored, searched)| {
                self.gx_due((explored, &searched), galaxy, &criteria, retry)
            });
            if plays < PLAYS_PER_REDRAW && !due {
                return Ok(false);
            }
        } else {
            self.gx_working();
        }
        let (library, store, history) = tokio::join!(
            catalog.gx_library(),
            Self::gx_store(store_file.clone()),
            self.gx_history(),
        );
        let (library, mut store, history) = (library?, store?, history?);
        let collection = busy(|| Collection::new(library, history));
        ensure!(
            !collection.heard.is_empty(),
            "GX needs songs to start from. Like or save some music first."
        );
        let songs = collection.heard.values();
        let uris = songs.filter_map(|(track, _)| track.uri.clone());
        let learned = explore::load_metadata(catalog, &mut store, uris).await;
        if let Err(error) = &learned {
            log::warn!("GX: some songs are missing details: {error:#}");
        }
        match Box::pin(catalog.discover(crate::spotify::discover::banned())).await {
            Ok(banned) => store.banned = banned.into_iter().collect(),
            Err(error) => log::debug!("GX: the unwanted songs of before stay: {error:#}"),
        }
        self.gx_working();
        // Songs that ended since then are not on this map.
        self.gx.state().plays -= plays;
        let collection = Arc::new(collection);
        let draw = |store: Store| {
            let collection = Arc::clone(&collection);
            tokio::task::spawn_blocking(move || {
                let mut store = store;
                let galaxy = Galaxy::assemble(&collection, &mut store, now());
                (galaxy, store)
            })
        };
        let (galaxy, mut store) = draw(store).await?;
        let explore = self.gx_due((store.explored, &store.searched), &galaxy, &criteria, retry);
        if explore {
            self.gx.state().searching = true;
            self.gx_working();
            // The songs that are known already can be seen until then.
            let galaxy = Arc::new(galaxy);
            if current.is_none() || plays >= PLAYS_PER_REDRAW {
                self.gx_publish(Arc::clone(&galaxy));
            }
            let before = busy(|| picker::count_matching(&galaxy, &criteria));
            let known = store.found.len();
            // Nothing if the user wants something else before it is over.
            let mut found = None;
            'search: {
                let (playlists, unanswered) = tokio::select! {
                    typed = explore::look_up(catalog, &criteria, &mut store, now()) => typed,
                    () = self.gx_moved_on(asked) => break 'search,
                };
                // The first songs can play while the search goes on.
                let mut galaxy = galaxy;
                if store.about != galaxy.about || store.found.len() > known {
                    let (first, same) = draw(store).await?;
                    store = same;
                    galaxy = Arc::new(first);
                    self.gx_publish(Arc::clone(&galaxy));
                }
                let mut search = busy(|| {
                    explore::Search::new(catalog, &galaxy, &criteria, &playlists, &store, now())
                });
                found = loop {
                    let step = tokio::select! {
                        step = search.step(&mut store, now()) => step,
                        () = self.gx_moved_on(asked) => break None,
                    };
                    match step {
                        Ok(true) => {
                            let (next, same) = draw(store).await?;
                            store = same;
                            self.gx_publish(next);
                        }
                        // Nobody knows what was typed without an answer.
                        Ok(false) => break Some(unanswered.map_or(Ok(()), Err)),
                        Err(error) => break Some(Err(error)),
                    }
                };
            }
            match &found {
                Some(Ok(())) => {
                    let count = store.found.len().saturating_sub(known);
                    log::info!("GX: found {count} new songs");
                    if now() - store.explored > EXPLORE_AFTER {
                        store.explored = now();
                    }
                }
                Some(Err(error)) => log::warn!("GX: no new songs: {error:#}"),
                None if store.found.len() <= explore::MAX_FOUND => {
                    // The next search shows what this one found.
                    self.gx_put_away(store_file, store, &collection).await?;
                    return Ok(true);
                }
                None => {}
            }
            // Known songs can play while new ones are out of reach.
            let (mut galaxy, mut store) = draw(store).await?;
            if let Some(Ok(())) = found {
                // Some may be in the queue by now, so what is left says nothing.
                if busy(|| picker::count_matching(&galaxy, &criteria)) <= before {
                    store.searched.insert(format!("{criteria:?}"), now());
                }
                store.searched.retain(|_, at| now() - *at < explore::WEEK);
                let searched = &store.searched;
                store.about.retain(|term, _| searched.contains_key(term));
            }
            busy(|| explore::trim(&mut galaxy, &criteria, &mut store));
            self.gx_publish(galaxy);
            self.gx_put_away(store_file, store, &collection).await?;
            return found.unwrap_or(Ok(())).map(|()| true);
        }
        self.gx_publish(galaxy);
        self.gx_put_away(store_file, store, &collection).await?;
        Ok(true)
    }
    async fn gx_history(&self) -> Result<Arc<History>> {
        if let Some(history) = &self.gx.state().history {
            return Ok(Arc::clone(history));
        }
        loop {
            let plays = self.gx.files.as_ref().map(|files| files.plays.clone());
            let before = self.gx.state().plays;
            let history = tokio::task::spawn_blocking(move || History::load(plays)).await?;
            let mut state = self.gx.state();
            // A song that ended just now may be missing.
            if state.plays == before {
                let history = Arc::new(history);
                state.history = Some(Arc::clone(&history));
                return Ok(history);
            }
        }
    }
    async fn gx_put_away(
        &self,
        path: Option<PathBuf>,
        mut store: Store,
        collection: &Collection,
    ) -> Result<()> {
        busy(|| explore::drop_unused_metadata(&mut store, collection));
        self.gx.state().looked = Some((store.explored, store.searched.clone()));
        Self::gx_write(path, store).await
    }
    async fn gx_store(path: Option<PathBuf>) -> Result<Store> {
        let Some(path) = path else {
            return Ok(Store::default().current());
        };
        Ok(tokio::task::spawn_blocking(move || read_json::<Store>(&path).current()).await?)
    }
    async fn gx_write(path: Option<PathBuf>, store: Store) -> Result<()> {
        let Some(path) = path else { return Ok(()) };
        tokio::task::spawn_blocking(move || {
            crate::paths::write_private_file_atomic(&path, &serde_json::to_vec(&store)?)
        })
        .await?
        .context("save the map")
    }
}

#[cfg(test)]
mod tests;
