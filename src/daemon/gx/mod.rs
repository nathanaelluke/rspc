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
use galaxy::{Collection, Galaxy, Store};
pub(super) use history::key as song_key;
use history::{History, Play};
use picker::{Memory, Pick};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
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
    rounds: u32,
    /// The song that all the others are similar to.
    center: Option<String>,
}

#[derive(Default)]
struct State {
    saved: Saved,
    /// Read when GX is first used.
    history: Option<History>,
    galaxy: Option<Arc<Galaxy>>,
    /// Songs that were played since the map was drawn.
    plays: u32,
    /// Changes whenever clients need to load the map again.
    version: u64,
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
    /// How many new songs there still are for these wishes.
    fn fresh(&self, galaxy: &Galaxy, wishes: &Wishes) -> usize {
        let empty = History::default();
        let history = self.history.as_ref().unwrap_or(&empty);
        picker::fresh(galaxy, wishes, history, &self.saved.memory)
    }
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
        }
    }
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }
    /// Write the session down. It is small; the set-aside queue has its own
    /// file.
    fn save(&self) {
        let Some(files) = &self.files else { return };
        let saved = self.state().saved.clone();
        let result = serde_json::to_vec(&saved)
            .map_err(Into::into)
            .and_then(|bytes| crate::paths::write_private_file_atomic(&files.saved, &bytes));
        if let Err(error) = result {
            log::warn!("saving GX: {error:#}");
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
            (Some(history), _) => history.add(play),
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

    /// The map in small numbers: place, whether the song is known and fits the
    /// wishes, and then its region in every view.
    pub fn stars(&self) -> serde_json::Value {
        let (galaxy, inputs, version) = {
            let state = self.state();
            (
                state.galaxy.clone(),
                state.saved.inputs.clone(),
                state.version,
            )
        };
        let Some(galaxy) = galaxy else {
            return json!({"version": version, "regions": {}, "stars": []});
        };
        let wishes = Self::wishes(&inputs);
        let filter = picker::Filter::new(&galaxy, &wishes);
        let views = regions::VIEWS.map(|view| regions::divide(&galaxy, view));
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
                    i32::from(
                        filter.allows(star) && wishes::wants(wishes.heard, star.heard.is_some()),
                    ),
                    region(0),
                    region(1),
                    region(2),
                    region(3),
                ]
            })
            .collect();
        let regions: HashMap<_, _> = regions::VIEWS
            .into_iter()
            .zip(views.iter().map(|(regions, _)| regions))
            .collect();
        json!({
            "version": version,
            "regions": regions,
            "stars": stars,
        })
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
        self.gx.feed.notify_one();
        self.gx.prepare.notify_one();
        Ok(())
    }
    pub fn gx_reload(&self) {
        let mut state = self.gx.state();
        state.history = None;
        state.galaxy = None;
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
        loop {
            let endless = self.gx.state().saved.endless;
            tokio::select! {
                () = self.gx.prepare.notified() => {}
                () = tokio::time::sleep(CHECK), if endless => {}
            }
            // Typing in several boxes should start one search.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (asked, inputs) = self.gx.state().question();
            let wishes = Gx::wishes(&inputs);
            let result = self.gx_prepare(wishes.clone()).await;
            let failed = result.is_err();
            let galaxy = self.gx.state().galaxy.clone();
            let unknown = galaxy.filter(|_| !failed).and_then(|galaxy| {
                let filter = picker::Filter::new(&galaxy, &wishes);
                filter.unknown(&galaxy).map(str::to_owned)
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
            // Drawing a map needs several times what is kept of it.
            self.catalog.trim_memory().await;
            if failed {
                // Do not hammer a server that is out of reach.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }

    fn gx_working(&self, text: impl Into<String>) {
        self.gx.state().working = Some(text.into());
        self.gx_changed();
    }
    fn gx_publish(&self, galaxy: impl Into<Arc<Galaxy>>) {
        let mut state = self.gx.state();
        state.galaxy = Some(galaxy.into());
        state.version += 1;
        state.problem = None;
        drop(state);
        self.gx_changed();
        self.gx.feed.notify_one();
    }

    async fn gx_prepare(&self, wishes: Wishes) -> Result<()> {
        let current = self.gx.state().galaxy.clone();
        let catalog: &Arc<Catalog> = &self.catalog;
        if self.catalog.demo {
            if current.is_none() {
                self.gx_working("Drawing the map");
                let (galaxy, history) = tokio::task::spawn_blocking(demo::galaxy).await?;
                self.gx.state().history = Some(history);
                self.gx_publish(galaxy);
            }
            return Ok(());
        }
        let due = |store: &Store, galaxy: &Galaxy| {
            if now() - store.explored > EXPLORE_AFTER {
                return true;
            }
            let typed = (wishes.vibes.iter()).any(|term| !explore::is_known(store, term, now()));
            // Wait a day if there was nothing left to find.
            let barren = store
                .searched
                .get(&format!("{wishes:?}"))
                .is_some_and(|at| now() - at < explore::DAY);
            let thin = || self.gx.state().fresh(galaxy, &wishes) < THIN;
            !barren && wishes::wants(wishes.heard, false) && (typed || thin())
        };
        let store_file = self.gx.files.as_ref().map(|files| files.store.clone());
        if let Some(galaxy) = &current {
            let store = Self::gx_store(store_file.clone()).await?;
            if self.gx.state().plays < NEW_PLAYS && !due(&store, galaxy) {
                return Ok(());
            }
        } else {
            self.gx_working("Reading your library");
        }
        let library = catalog.gx_library().await?;
        let plays = self.gx.files.as_ref().map(|files| files.plays.clone());
        let history = tokio::task::spawn_blocking(move || History::load(plays)).await?;
        let mut store = Self::gx_store(store_file.clone()).await?;
        let collection = Collection::new(library, history);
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
        self.gx.state().history = Some(collection.history.clone());
        let explore = due(&store, &galaxy);
        if explore {
            self.gx.state().searching = true;
            self.gx_working("Looking for songs you have never heard");
            // The songs that are known already can be seen until then.
            let galaxy = Arc::new(galaxy);
            if current.is_none() {
                self.gx_publish(Arc::clone(&galaxy));
            }
            let before = self.gx.state().fresh(&galaxy, &wishes);
            let known = store.found.len();
            let typed = explore::look_up(catalog, &wishes, &mut store, now()).await;
            let playlists = typed.unwrap_or_else(|error| {
                log::warn!("GX: nothing was found for what is typed: {error:#}");
                Vec::new()
            });
            let mut galaxy = galaxy;
            if store.found.len() > known {
                // The first songs can play while the search goes on.
                let (first, same) = draw(store).await?;
                store = same;
                galaxy = Arc::new(first);
                self.gx_publish(Arc::clone(&galaxy));
            }
            let found =
                explore::explore(catalog, &galaxy, &wishes, playlists, &mut store, now()).await;
            match &found {
                Ok(count) => {
                    log::info!("GX: found {count} new songs");
                    if now() - store.explored > EXPLORE_AFTER {
                        store.explored = now();
                    }
                }
                Err(error) => log::warn!("GX: no new songs: {error:#}"),
            }
            // Known songs can play while new ones are out of reach.
            let (mut galaxy, mut store) = draw(store).await?;
            if found.is_ok() {
                if self.gx.state().fresh(&galaxy, &wishes) <= before {
                    store.searched.insert(format!("{wishes:?}"), now());
                }
                store.searched.retain(|_, at| now() - *at < explore::WEEK);
                let searched = &store.searched;
                store.about.retain(|term, _| searched.contains_key(term));
            }
            explore::trim(&mut galaxy, &wishes, &mut store);
            self.gx_publish(galaxy);
            explore::forget(&mut store, &collection);
            Self::gx_write(store_file, store).await?;
            return found.map(|_| ());
        }
        self.gx_publish(galaxy);
        explore::forget(&mut store, &collection);
        Self::gx_write(store_file, store).await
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
