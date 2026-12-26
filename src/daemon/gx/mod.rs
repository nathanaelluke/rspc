//! GX: adds songs you know and songs you have never heard to the queue, chosen
//! on a map of how they sound. Everything is worked out on this
//! computer; Spotify is only asked about songs and artists.
mod demo;
mod explore;
mod galaxy;
mod history;
mod links;
mod picker;
mod regions;
mod sentence;
mod session;
mod space;
mod vibe;
mod wishes;
mod zip;

use super::{catalog::Catalog, engine::Engine};
use crate::model::TrackInfo;
use anyhow::{Context, Result, ensure};
use futures::FutureExt;
use galaxy::{Collection, Galaxy, Store};
pub(super) use history::key as song_key;
use history::{History, Play};
use picker::{Memory, Pick};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use wishes::{Inputs, Wishes};

/// Told to clients that ask for it by name.
pub const EVENT: &str = "rspc_gx";
/// New songs are looked for once a day while GX is in use.
const EXPLORE_AFTER: i64 = 20 * 60 * 60;
/// How often to check whether the map is out of date for an endless queue.
const CHECK: Duration = Duration::from_secs(10 * 60);
/// This many songs change what the user likes enough for another map.
const NEW_PLAYS: u32 = 8;
/// Fewer songs than this that are left for the wishes start another search.
const THIN: usize = 40;
/// Several boxes may change at once.
const TOGETHER: Duration = Duration::from_millis(50);
/// How long to wait before the next try to draw the first map, at least and at
/// most.
const RETRY: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(60));
/// How often to look for numbers that are out of date.
const REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);

/// A song that GX put into the queue.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Planned {
    /// Its queue ID.
    id: u32,
    batch: u32,
    /// Added so that the queue does not end.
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
    /// Its position in the list of stars, for the same version of the map.
    star: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Saved {
    inputs: Inputs,
    /// Add songs whenever the queue is about to end.
    endless: bool,
    batch: u32,
    /// Songs from GX that are in the queue.
    planned: Vec<Planned>,
    memory: Memory,
}

/// Songs to add as soon as the map has what was typed.
struct Order {
    count: usize,
    /// The boxes at that time. They may say something else by now.
    inputs: Inputs,
    asked: u64,
    /// What was added already, in how many rounds.
    added: HashSet<String>,
    artists: Vec<String>,
    rounds: u32,
    /// The map that it took its share of songs from while others are on their
    /// way.
    drawn: Option<u64>,
    /// The search has been of use so far.
    useful: bool,
    /// The song that all the others are similar to.
    center: Option<String>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    /// Read when GX is first used.
    history: Option<Arc<History>>,
    galaxy: Option<Arc<Galaxy>>,
    /// When new songs were last looked for, and for what.
    looked: Option<(i64, HashMap<String, i64>)>,
    /// The map as clients get it, and its version.
    shown: Option<(u64, Arc<str>)>,
    /// Counts how often the history changed outside of the player.
    reloads: u64,
    /// Counts how often the user cleared the queue.
    cleared: u64,
    /// Songs that were played since the map was drawn.
    plays: u32,
    /// Changes whenever clients need to load the map again.
    version: u64,
    /// Counts the maps that were drawn.
    maps: u64,
    working: Option<String>,
    problem: Option<String>,
    /// When the map could not be drawn.
    failed_at: Option<Instant>,
    orders: Vec<Order>,
    /// Counts what was typed, and how much of that the map knows about.
    asked: u64,
    answered: u64,
    /// New songs are on their way.
    searching: bool,
    /// What was typed but could not be found.
    unknown: Option<(Inputs, String)>,
    /// Drop what an endless queue planned and choose again.
    replan: bool,
    /// Nothing plays. It goes on with the next song that is added.
    dry: bool,
    /// The song that could not be played, and how many failed in a row.
    failed: Option<u32>,
    failures: u32,
    /// The song that played when the player died, and where it was.
    interrupted: Option<(u32, u64)>,
    /// The last song that went on after that. It gets no third chance.
    resumed: Option<u32>,
}
impl State {
    /// What to look for next: the oldest order that waits, or what is typed now.
    fn question(&self) -> (u64, Inputs) {
        let waiting = self.orders.iter().find(|order| order.asked > self.answered);
        waiting.map_or_else(
            || (self.asked, self.saved.inputs.clone()),
            |order| (order.asked, order.inputs.clone()),
        )
    }
    fn has_planned(&self, id: u32) -> bool {
        self.saved.planned.iter().any(|song| song.id == id)
    }
    /// Forget songs that are not in the queue anymore.
    fn forget(&mut self, queue: &[u32]) {
        let live: HashSet<u32> = queue.iter().copied().collect();
        self.saved.planned.retain(|song| live.contains(&song.id));
    }
}

struct Files {
    saved: PathBuf,
    /// Where the first beta kept the queue while GX played.
    queue: PathBuf,
    plays: PathBuf,
    store: PathBuf,
}

pub struct Gx {
    /// Absent in demo mode, which leaves no traces.
    files: Option<Files>,
    state: Mutex<State>,
    /// The queue may need more songs.
    feed: Notify,
    /// The map may be out of date.
    prepare: Notify,
    /// What to look for may be something else now.
    typed: Notify,
    /// There is something to write down.
    dirty: AtomicBool,
}

/// Work that takes a while must not keep the player waiting.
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
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            log::warn!("ignoring unreadable {}: {error}", path.display());
            T::default()
        }),
        Err(_) => T::default(),
    }
}
fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Where the listening history is kept.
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
            queue: queue.with_extension("gx-queue.json"),
            plays: plays_file(),
            store: crate::paths::cache().join("gx.json"),
        });
        let mut saved = files
            .as_ref()
            .map(|files| read_json::<Saved>(&files.saved))
            .unwrap_or_default();
        saved.inputs.join_ends(chrono::Utc::now());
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
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
    /// The session is written down together with the queue.
    fn save(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }
    /// Write the session down if it changed. Only one at a time may do this, so
    /// that the latest one stays.
    pub async fn flush(&self) {
        let Some(files) = &self.files else { return };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let saved = self.state().saved.clone();
        let path = files.saved.clone();
        let written = tokio::task::spawn_blocking(move || {
            crate::paths::write_private_file_atomic(&path, &serde_json::to_vec(&saved)?)
        });
        if let Err(error) = written.await.map_err(Into::into).and_then(|result| result) {
            log::warn!("saving GX: {error:#}");
        }
    }
    /// How many new songs there still are for these wishes.
    fn fresh(&self, galaxy: &Galaxy, wishes: &Wishes) -> usize {
        self.fresh_from(galaxy, wishes, 0.0)
    }
    fn fresh_from(&self, galaxy: &Galaxy, wishes: &Wishes, least: f32) -> usize {
        // The player needs the state as well.
        let (history, memory) = {
            let state = self.state();
            (
                state.history.clone().unwrap_or_default(),
                state.saved.memory.clone(),
            )
        };
        busy(|| picker::fresh(galaxy, wishes, &history, &memory, least))
    }
    /// How many songs for these wishes can be chosen well before the search is
    /// over.
    fn choice(&self, galaxy: &Galaxy, wishes: &Wishes, count: usize) -> usize {
        let known = |term: &String| galaxy.about.contains_key(term);
        // Something else may be meant by what is typed, unless it is a genre.
        let genre = |term: &String| galaxy.words.names().contains(term);
        let clear = (wishes.vibes.iter()).all(|term| known(term) || genre(term));
        // The search brings better ones than those that have a little of it.
        let searched = wishes.vibes.iter().all(known);
        let fresh = self.fresh_from(galaxy, wishes, if searched { 0.0 } else { picker::SURE });
        if picker::stocked(fresh, count) {
            count
        } else if clear {
            picker::choice(fresh).min(count)
        } else {
            0
        }
    }
    fn wishes(inputs: &Inputs) -> Wishes {
        wishes::read(inputs, chrono::Utc::now()).0
    }

    /// Note how long a song played. This is what makes new songs known.
    pub fn listened(&self, track: &TrackInfo, ms: u64, skipped: bool) {
        if ms < 1000 && !skipped || track.name.is_empty() {
            return;
        }
        let play = Play::new(track, ms, skipped);
        let mut state = self.state();
        state.failures = 0;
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

    pub fn snapshot(&self) -> serde_json::Value {
        let state = self.state();
        let saved = &state.saved;
        let (_, mut problems) = wishes::read(&saved.inputs, chrono::Utc::now());
        problems.extend(wishes::songs(&saved.inputs).1.map(|text| ("songs", text)));
        if let Some((inputs, term)) = &state.unknown
            && inputs.sound == saved.inputs.sound
        {
            problems.insert("sound", format!("Nothing was found for \"{term}\""));
        }
        let (heard, new) = state.galaxy.as_ref().map_or((0, 0), |galaxy| {
            let new = galaxy.unheard();
            (galaxy.stars.len() - new, new)
        });
        let wanted: HashSet<&str> = (saved.planned.iter())
            .map(|song| song.pick.uri.as_str())
            .collect();
        let stars = state.galaxy.iter().flat_map(|galaxy| galaxy.stars.iter());
        let places: HashMap<&str, usize> = stars
            .enumerate()
            .filter_map(|(place, star)| Some((star.track.uri.as_deref()?, place)))
            .filter(|(uri, _)| wanted.contains(uri))
            .collect();
        let picks: Vec<_> = saved
            .planned
            .iter()
            .map(|song| Shown {
                song,
                star: places.get(song.pick.uri.as_str()).copied(),
            })
            .collect();
        json!({
            "endless": saved.endless,
            "ready": state.galaxy.is_some(),
            "working": state.working,
            "problem": state.problem,
            "inputs": saved.inputs,
            "problems": problems,
            "version": state.version,
            "heard": heard,
            "new": new,
            "picks": picks,
        })
    }

    /// For reports about problems. They say neither which songs nor which vibe,
    /// since that may name a person.
    pub fn diagnostics(&self) -> String {
        let (galaxy, inputs, mut lines) = {
            let state = self.state();
            let saved = &state.saved;
            let waiting: usize = state.orders.iter().map(|order| order.count).sum();
            let flag = u8::from;
            let lines = format!(
                "gx_endless: {}\ngx_working: {}\ngx_searching: {}\ngx_waiting: {waiting}\ngx_planned: {}\ngx_vibe: {}\ngx_vibe_unknown: {}\n",
                flag(saved.endless),
                flag(state.working.is_some()),
                flag(state.searching),
                saved.planned.len(),
                flag(!saved.inputs.sound.is_empty()),
                flag(state.unknown.is_some()),
            );
            let problem = state.problem.as_deref().unwrap_or_default();
            let lines = format!("{lines}gx_problem: {problem}\n");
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
            lines += &format!("gx_{name}: {}\n", crate::daemon::protocol::clean(text));
        }
        let (songs, new, fit) = galaxy.map_or((0, 0, 0), |galaxy| {
            let fit = self.fresh(&galaxy, &Self::wishes(&inputs));
            (galaxy.stars.len(), galaxy.unheard(), fit)
        });
        format!("{lines}gx_map: {songs}\ngx_map_new: {new}\ngx_new_that_fit: {fit}\n")
    }

    /// The map in small numbers: place, whether the song is known and fits the
    /// wishes, and then its region in every view.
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
        let wishes = Self::wishes(inputs);
        let filter = picker::Filter::new(galaxy, &wishes);
        let views = regions::VIEWS.map(|view| regions::divide(galaxy, view));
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
                    i32::from(filter.allows(star) && picker::wanted(&wishes, star)),
                    region(0),
                    region(1),
                    region(2),
                    region(3),
                ]
            })
            .collect();
        let regions = views.iter().map(|(regions, _)| regions.as_slice());
        let shown = Stars {
            version,
            regions: regions::VIEWS.into_iter().zip(regions).collect(),
            stars,
        };
        serde_json::to_string(&shown).unwrap_or_default()
    }
}

/// Run a part of GX for the life of the daemon. If something in it goes wrong,
/// the music goes on and the part starts again.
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
            state.working = None;
            state.searching = false;
            // The same search might end the same way.
            state.answered = state.asked;
            state.problem = Some("Something went wrong. Please try again.".into());
        }
        engine.gx_changed();
        if started.elapsed() > RETRY.1 {
            wait = Duration::from_secs(1);
        }
        tokio::time::sleep(wait).await;
        wait = (2 * wait).min(RETRY.1);
        engine.gx.feed.notify_one();
    }
}

impl Engine {
    fn gx_changed(&self) {
        self.changed(vec![EVENT]);
    }
    /// Someone looks at GX: get the map ready.
    pub fn gx_wanted(&self) {
        let state = self.gx.state();
        // Clients ask again after every change; do not try again each time.
        let waiting = state
            .failed_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(30));
        if state.galaxy.is_none() && state.working.is_none() && !waiting {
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
            if Gx::wishes(&before) != Gx::wishes(&state.saved.inputs) {
                state.version += 1;
                state.asked += 1;
                state.replan |= state.saved.endless;
                state.problem = None;
            } else if wishes::songs(&before) != wishes::songs(&state.saved.inputs) {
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
        self.gx_reunite().await;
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
        let mut retry = RETRY.0;
        loop {
            let (endless, missing, reloads) = {
                let state = self.gx.state();
                let missing = state.failed_at.is_some() && state.galaxy.is_none();
                (state.saved.endless, missing, state.reloads)
            };
            // Whoever waits for the first map should not have to ask again.
            let missing = missing && *self.clients.borrow() > 0;
            tokio::select! {
                () = self.gx.prepare.notified() => {}
                () = tokio::time::sleep(CHECK), if endless => {}
                () = tokio::time::sleep(retry), if missing => {
                    retry = (2 * retry).min(RETRY.1);
                }
            }
            tokio::time::sleep(TOGETHER).await;
            let (asked, inputs) = self.gx.state().question();
            let wishes = Gx::wishes(&inputs);
            let result = self.gx_prepare(wishes.clone(), asked).await;
            let failed = result.is_err();
            let worked = *result.as_ref().unwrap_or(&true);
            let galaxy = self.gx.state().galaxy.clone();
            let unknown = galaxy.filter(|_| !failed).and_then(|galaxy| {
                busy(|| {
                    let filter = picker::Filter::new(&galaxy, &wishes);
                    filter.unknown(&galaxy).map(str::to_owned)
                })
            });
            {
                let mut state = self.gx.state();
                state.working = None;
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
                retry = RETRY.0;
            } else if !missing {
                // Do not hammer a server that is out of reach.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }

    /// Ends when there is something else to look for.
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
    /// Whether to look for new songs.
    fn gx_due(
        &self,
        (explored, searched): (i64, &HashMap<String, i64>),
        galaxy: &Galaxy,
        wishes: &Wishes,
    ) -> bool {
        let now = now();
        if now - explored > EXPLORE_AFTER {
            return true;
        }
        let known = |term: &String| explore::is_known(&galaxy.about, searched, term, now);
        // Wait a day if there was nothing left to find.
        let barren = searched
            .get(&format!("{wishes:?}"))
            .is_some_and(|at| now - at < explore::DAY);
        !barren
            && wishes::wants(wishes.heard, false)
            && (!wishes.vibes.iter().all(known) || self.gx.fresh(galaxy, wishes) < THIN)
    }

    fn gx_working(&self, text: impl Into<String>) {
        self.gx.state().working = Some(text.into());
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

    /// Ask for the numbers that are out of date. Returns whether all are done.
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
                let mut state = self.gx.state();
                state.galaxy = Some(galaxy);
                state.version += 1;
                drop(state);
                self.gx_changed();
            }
            Self::gx_write(Some(files.store.clone()), store).await?;
        }
        result.map(|()| done)
    }

    /// Get the map ready for these wishes. Stops looking for songs when the
    /// user wants something else. Returns whether there was anything to do.
    async fn gx_prepare(&self, wishes: Wishes, asked: u64) -> Result<bool> {
        let current = self.gx.state().galaxy.clone();
        let catalog: &Arc<Catalog> = &self.catalog;
        if self.catalog.demo {
            if current.is_none() {
                self.gx_working("Drawing the map");
                let (galaxy, history) = tokio::task::spawn_blocking(demo::galaxy).await?;
                self.gx.state().history = Some(Arc::new(history));
                self.gx_publish(galaxy);
            }
            return Ok(false);
        }
        let store_file = self.gx.files.as_ref().map(|files| files.store.clone());
        let (plays, looked) = {
            let state = self.gx.state();
            (state.plays, state.looked.clone())
        };
        if let Some(galaxy) = &current {
            let due = looked.is_none_or(|(explored, searched)| {
                self.gx_due((explored, &searched), galaxy, &wishes)
            });
            if plays < NEW_PLAYS && !due {
                return Ok(false);
            }
        } else {
            self.gx_working("Reading your library");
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
        let learned = explore::learn(catalog, &mut store, uris, |done, total| {
            self.gx_working(format!(
                "Listening to your library: {done} of {total} songs"
            ));
        })
        .await;
        if let Err(error) = &learned {
            log::warn!("GX: some songs are missing details: {error:#}");
        }
        if let Ok(banned) = catalog.discover(crate::spotify::discover::banned()).await {
            store.banned = banned.into_iter().collect();
        }
        self.gx_working("Drawing the map");
        self.gx.state().plays = 0;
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
        let explore = self.gx_due((store.explored, &store.searched), &galaxy, &wishes);
        if explore {
            self.gx.state().searching = true;
            self.gx_working("Looking for songs you have never heard");
            // The songs that are known already can be seen until then.
            let galaxy = Arc::new(galaxy);
            if current.is_none() || plays >= NEW_PLAYS {
                self.gx_publish(Arc::clone(&galaxy));
            }
            let before = busy(|| picker::fitting(&galaxy, &wishes));
            let known = store.found.len();
            // Nothing if the user wants something else before it is over.
            let mut found = None;
            'search: {
                let typed = tokio::select! {
                    typed = explore::look_up(catalog, &wishes, &mut store, now()) => typed,
                    () = self.gx_moved_on(asked) => break 'search,
                };
                let (playlists, unanswered) = match typed {
                    Ok(playlists) => (playlists, None),
                    Err(error) => (Vec::new(), Some(error)),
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
                    explore::Search::new(catalog, &galaxy, &wishes, &playlists, &store, now())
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
                    busy(|| explore::forget(&mut store, &collection));
                    self.gx_put_away(store_file, store).await?;
                    return Ok(true);
                }
                None => {}
            }
            // Known songs can play while new ones are out of reach.
            let (mut galaxy, mut store) = draw(store).await?;
            if let Some(Ok(())) = found {
                // Some may be in the queue by now, so what is left says nothing.
                if busy(|| picker::fitting(&galaxy, &wishes)) <= before {
                    store.searched.insert(format!("{wishes:?}"), now());
                }
                store.searched.retain(|_, at| now() - *at < explore::WEEK);
                let searched = &store.searched;
                store.about.retain(|term, _| searched.contains_key(term));
            }
            busy(|| explore::trim(&mut galaxy, &wishes, &mut store));
            self.gx_publish(galaxy);
            busy(|| explore::forget(&mut store, &collection));
            self.gx_put_away(store_file, store).await?;
            return found.unwrap_or(Ok(())).map(|()| true);
        }
        self.gx_publish(galaxy);
        busy(|| explore::forget(&mut store, &collection));
        self.gx_put_away(store_file, store).await?;
        Ok(true)
    }
    /// What was played, from memory or else from its file.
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
    /// Keep what was found for the next time.
    async fn gx_put_away(&self, path: Option<PathBuf>, store: Store) -> Result<()> {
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
