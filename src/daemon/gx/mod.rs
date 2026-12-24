//! GX: endless music from songs you know and songs you have never heard,
//! chosen on a map of how they sound. Everything is worked out on this
//! computer; Spotify is only asked about songs and artists.
mod demo;
mod explore;
mod galaxy;
mod history;
mod links;
mod picker;
mod session;
mod space;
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
/// How often to check whether the map is out of date while GX plays.
const CHECK: Duration = Duration::from_secs(10 * 60);
/// This many songs change what the user likes enough for another map.
const NEW_PLAYS: u32 = 8;
/// Fewer new songs than this for the typed wishes start another search.
const THIN: usize = 40;

/// A song that GX put into the queue.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Planned {
    /// Its queue ID.
    id: u32,
    batch: u32,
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
    on: bool,
    /// The previous queue is set aside and GX plays.
    begun: bool,
    batch: u32,
    planned: Vec<Planned>,
    /// The last song of a finished session, removed once it is over.
    leftover: Option<u32>,
    memory: Memory,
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
    /// Drop what was planned and choose again.
    replan: bool,
    /// Play the next choice at once.
    jump: bool,
    /// Playback ended because no more songs fit. It goes on with the next one.
    dry: bool,
    /// The song that could not be played, and how many failed in a row.
    failed: Option<u32>,
    failures: u32,
    /// The song that played when the player died, and where it was.
    interrupted: Option<(u32, u64)>,
    /// The last song that went on after that. It gets no third chance.
    resumed: Option<u32>,
    /// The previous queue, also kept in a file.
    aside: Option<session::Aside>,
}

struct Files {
    saved: PathBuf,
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
        let (_, problems) = wishes::read(&saved.inputs, chrono::Utc::now());
        let (heard, new) = state.galaxy.as_ref().map_or((0, 0), |galaxy| {
            let new = galaxy.unheard();
            (galaxy.stars.len() - new, new)
        });
        let picks: Vec<_> = saved
            .planned
            .iter()
            .map(|song| {
                let star = state.galaxy.as_ref().and_then(|galaxy| {
                    let uri = Some(song.pick.uri.as_str());
                    galaxy
                        .stars
                        .iter()
                        .position(|star| star.track.uri.as_deref() == uri)
                });
                Shown { song, star }
            })
            .collect();
        json!({
            "on": saved.on,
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
    /// wishes, and its rank along the other dimensions of the space.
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
            return json!({"version": version, "labels": [], "stars": []});
        };
        let wishes = Self::wishes(&inputs);
        let filter = picker::Filter::new(&wishes);
        let stars = &galaxy.stars;
        let years = || stars.iter().map(|star| star.year.map(i64::from));
        let counts = |count: fn(&galaxy::Star) -> Option<u64>| {
            stars.iter().map(move |star| count(star).map(|n| n as i64))
        };
        let last = || {
            stars
                .iter()
                .map(|star| star.heard.as_ref().and_then(|heard| heard.last()))
        };
        let (released, years) = ranks(years());
        let (plays, play_counts) = ranks(counts(|star| star.plays));
        let (listeners, listener_counts) = ranks(counts(|star| star.listeners));
        let (listened, times) = ranks(last());
        let (tempo, tempos) = ranks(stars.iter().map(|star| Some(star.tempo?.round() as i64)));
        let feels = [0, 1, 2].map(|feel| {
            // Fine enough to keep their order.
            let fine = |star: &galaxy::Star| Some((star.feels[feel]? * 1e6) as i64);
            ranks(stars.iter().map(fine)).0
        });
        let small = |v: f32| (v * 1000.0).round() as i32;
        let stars: Vec<_> = stars
            .iter()
            .enumerate()
            .map(|(i, star)| {
                [
                    small(star.at[0]),
                    small(star.at[1]),
                    i32::from(star.heard.is_some()),
                    i32::from(filter.allows(star)),
                    released[i],
                    plays[i],
                    listeners[i],
                    listened[i],
                    tempo[i],
                    feels[0][i],
                    feels[1][i],
                    feels[2][i],
                ]
            })
            .collect();
        let labels: Vec<_> = galaxy
            .labels
            .iter()
            .map(|label| json!([label.name, small(label.at[0]), small(label.at[1])]))
            .collect();
        json!({
            "version": version,
            "labels": labels,
            "stars": stars,
            "scales": {
                "released": years,
                "plays": play_counts,
                "listeners": listener_counts,
                "listened": times,
                "tempo": tempos,
            },
        })
    }
}

/// Positions from 0 to 1000 in the order of the values, -1 without a value, and
/// the values at every quarter of the way.
fn ranks(values: impl Iterator<Item = Option<i64>>) -> (Vec<i32>, Vec<i64>) {
    let values: Vec<_> = values.collect();
    let mut sorted: Vec<_> = values.iter().flatten().copied().collect();
    sorted.sort_unstable();
    let quarters = (0..=4)
        .filter_map(|quarter| sorted.get(sorted.len().saturating_sub(1) * quarter / 4))
        .copied()
        .collect();
    let ranks = values
        .into_iter()
        .map(|value| match value {
            None => -1,
            Some(value) => {
                // Equal values share the middle of their positions.
                let first = sorted.partition_point(|other| *other < value);
                let last = sorted.partition_point(|other| *other <= value);
                ((first + last) * 500 / sorted.len().max(1)) as i32
            }
        })
        .collect();
    (ranks, quarters)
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
            let changed = Gx::wishes(&before) != Gx::wishes(&state.saved.inputs);
            state.version += 1;
            state.replan |= changed && state.saved.on;
            if changed {
                state.problem = None;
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
        if self.gx.state().saved.on {
            self.gx.prepare.notify_one();
        }
        loop {
            let playing = self.gx.state().saved.on;
            tokio::select! {
                () = self.gx.prepare.notified() => {}
                () = tokio::time::sleep(CHECK), if playing => {}
            }
            // Typing in several boxes should start one search.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let result = self.gx_prepare().await;
            let failed = result.is_err();
            {
                let mut state = self.gx.state();
                state.working = None;
                state.failed_at = failed.then(Instant::now);
                if let Err(error) = result {
                    log::warn!("GX: {error:#}");
                    if state.galaxy.is_none() {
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
    fn gx_publish(&self, galaxy: Galaxy) {
        let mut state = self.gx.state();
        state.galaxy = Some(Arc::new(galaxy));
        state.version += 1;
        state.problem = None;
        drop(state);
        self.gx_changed();
        self.gx.feed.notify_one();
    }

    async fn gx_prepare(&self) -> Result<()> {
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
        let wishes = Gx::wishes(&self.gx.state().saved.inputs);
        let due = |store: &Store, galaxy: &Galaxy| {
            if now() - store.explored > EXPLORE_AFTER {
                return true;
            }
            let filter = picker::Filter::new(&wishes);
            let new = |star: &&galaxy::Star| star.heard.is_none() && filter.allows(star);
            let typed = wishes
                .artists
                .iter()
                .chain(&wishes.sounds)
                .any(|term| !store.searched.contains_key(term));
            // Search once a day for the same wishes, however few songs exist.
            let same = format!("{wishes:?}");
            let recent = store
                .searched
                .get(&same)
                .is_some_and(|at| now() - at < explore::DAY);
            let wants_new = wishes.heard.is_none_or(|share| share < 1.0);
            !recent && wants_new && (typed || galaxy.stars.iter().filter(new).count() < THIN)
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
            self.gx_working("Looking for songs you have never heard");
            let found = explore::explore(catalog, &galaxy, &wishes, &mut store, now()).await;
            match &found {
                Ok(count) => {
                    log::info!("GX: found {count} new songs");
                    if now() - store.explored > EXPLORE_AFTER {
                        store.explored = now();
                    }
                    store.searched.insert(format!("{wishes:?}"), now());
                    store
                        .searched
                        .retain(|_, at| now() - *at < 7 * explore::DAY);
                }
                Err(error) => log::warn!("GX: no new songs: {error:#}"),
            }
            // Known songs can play while new ones are out of reach.
            let (galaxy, mut store) = draw(store).await?;
            explore::trim(&galaxy, &wishes, &mut store);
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
