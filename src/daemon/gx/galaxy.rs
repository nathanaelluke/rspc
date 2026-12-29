//! The map of known and new songs that GX picks from.
mod build;

use super::{
    history::{History, Listening, key, month},
    space::{Label, Point, Position, Vocabulary},
    vibe::VibeResult,
};
use crate::{
    daemon::catalog::{GxLibrary, Played},
    model::TrackInfo,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    sync::{Arc, OnceLock},
};

/// How a new song was found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Origin {
    /// By an artist the user listens to.
    Artist,
    /// Recommended for a known song, directly or over several steps.
    Near { title: String, steps: u8 },
    /// By a related artist, directly or over several steps.
    Related { artist: String, steps: u8 },
    /// Found by searching for a Vibe text.
    Search { term: String },
}

/// Genres and moods with weights.
pub type Tags = Arc<Vec<(String, f32)>>;

/// Stored song metadata.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Metadata {
    /// Shared with the map to save memory.
    #[serde(with = "shared")]
    pub track: Arc<TrackInfo>,
    pub plays: Option<u64>,
    #[serde(with = "shared")]
    pub tags: Tags,
    pub at: Option<Point>,
    /// When the metadata was requested, in Unix time.
    pub checked: i64,
}

/// Serialize the shared track like an owned one.
mod shared {
    use super::Arc;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(
        value: &Arc<T>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().serialize(to)
    }
    pub fn deserialize<'a, T: Deserialize<'a>, D: Deserializer<'a>>(
        from: D,
    ) -> Result<Arc<T>, D::Error> {
        T::deserialize(from).map(Arc::new)
    }
}

/// Increase this when stored positions or metadata become incompatible.
const STORE_VERSION: u32 = 3;
/// Recommendation responses to keep.
pub(super) const MAX_RECOMMENDATIONS: usize = 400;

/// Persistent GX data. Keeps the map stable between runs.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    layout: u32,
    pub songs: HashMap<String, Metadata>,
    /// Monthly listeners by artist.
    pub listeners: HashMap<String, Option<u64>>,
    /// When the listener counts were requested.
    #[serde(alias = "met")]
    pub listeners_checked: HashMap<String, i64>,
    /// Related artists by artist.
    pub related: HashMap<String, Vec<String>>,
    /// Song groups from recommendation responses, newest last.
    pub lists: VecDeque<Vec<String>>,
    pub found: HashMap<String, Origin>,
    /// Songs and artists that the user hid on Spotify.
    pub banned: HashSet<String>,
    /// When the last search for new songs ran, in Unix time.
    pub explored: i64,
    /// When each Vibe text was searched for.
    pub searched: HashMap<String, i64>,
    /// The result of each Vibe text.
    pub about: HashMap<String, VibeResult>,
}

impl Store {
    /// Returns an empty store if the version differs.
    pub fn current(self) -> Self {
        if self.layout == STORE_VERSION {
            return self;
        }
        Self {
            layout: STORE_VERSION,
            ..Default::default()
        }
    }
    /// Monthly listeners of the song's best-known artist, or nothing if one is unknown.
    pub fn listeners(&self, track: &TrackInfo) -> Option<u64> {
        let mut best = None;
        for artist in &track.artist_refs {
            let uri = format!("spotify:artist:{}", artist.id.as_ref()?);
            let count = self.listeners.get(&uri).copied().flatten()?;
            best = Some(best.map_or(count, |prev: u64| prev.max(count)));
        }
        best
    }
    pub fn add_list(&mut self, songs: Vec<String>) {
        self.lists.push_back(songs);
        while self.lists.len() > MAX_RECOMMENDATIONS {
            self.lists.pop_front();
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KnownSong {
    pub liked: bool,
    /// When it was added to the library.
    pub added: Option<i64>,
    pub listening: Listening,
    /// Years in which the song was in the user's top songs.
    pub best: BTreeSet<i32>,
    /// Matched Spotify track URI when a local copy is preferred for playback.
    pub spotify_uri: Option<String>,
}
impl KnownSong {
    /// The last time the user is known to have listened to it.
    pub fn last(&self) -> Option<i64> {
        let best = self.best.last().map(|year| middle(*year));
        self.listening.last.max(self.added).max(best)
    }
    /// How much the user likes the song, from plays, likes and top songs. Skips are
    /// ignored. Recent activity counts more.
    pub fn taste(&self, now: i64) -> f32 {
        const HALF_LIFE_MONTHS: f32 = 6.0;
        let faded = |months: f32| 0.5_f32.powf(months.max(0.0) / HALF_LIFE_MONTHS);
        let recent: f32 = self
            .listening
            .months
            .iter()
            .map(|(at, plays)| *plays as f32 * faded((month(now) - at) as f32))
            .sum();
        let joined = self
            .added
            .map_or(0.0, |at| faded((month(now) - month(at)) as f32));
        // A yearly playlist counts from the end of its year, or from today.
        let best = |year: &i32| 0.4 + faded((month(now) - (year * 12 + 11)) as f32);
        1.0 + f32::from(u8::from(self.liked))
            + 0.5 * (self.listening.plays as f32).ln_1p()
            + recent.ln_1p()
            + 0.5 * joined
            + self.best.iter().map(best).sum::<f32>().ln_1p()
    }
}

/// The middle of a year in Unix time.
pub fn middle(year: i32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(year, 7, 1)
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .map_or(0, |time| time.and_utc().timestamp())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Star {
    #[serde(with = "shared")]
    pub track: Arc<TrackInfo>,
    pub key: String,
    /// The first artist, normalized for comparisons.
    pub artist: String,
    /// All artist names, normalized like Vibe texts.
    pub names: Vec<String>,
    #[serde(with = "shared")]
    pub tags: Tags,
    pub spot: Position,
    pub at: Point,
    pub year: Option<i32>,
    pub plays: Option<u64>,
    pub listeners: Option<u64>,
    /// Set for songs the user knows.
    pub heard: Option<KnownSong>,
    /// The user has heard something by one of its artists.
    pub known_artist: bool,
    pub origin: Option<Origin>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Galaxy {
    /// Only familiar songs have loaded. Keep this flag with the queue's snapshot.
    pub partial: bool,
    pub stars: Vec<Star>,
    pub labels: Vec<Label>,
    pub words: Vocabulary,
    /// How much the user listens to each artist.
    pub artist_taste: HashMap<String, f32>,
    /// Search data shared by all filters on this map.
    #[serde(skip)]
    locations: OnceLock<HashMap<String, usize>>,
    #[serde(skip)]
    divisions: [OnceLock<super::regions::Division>; 4],
    #[serde(skip)]
    unseen: OnceLock<usize>,
    /// Resolved Vibe texts.
    pub about: HashMap<String, VibeResult>,
}

/// The user's library and listening history.
#[derive(Default)]
pub struct Collection {
    /// Known songs by key.
    pub heard: HashMap<String, (TrackInfo, KnownSong)>,
    /// Songs from other people's playlists, which are not offered as new.
    pub seen: HashSet<String>,
    /// Song keys per playlist.
    pub playlists: Vec<(String, Vec<String>)>,
    pub history: Arc<History>,
}
impl Collection {
    pub fn new(library: GxLibrary, history: impl Into<Arc<History>>) -> Self {
        let history = history.into();
        Self {
            heard: heard_songs(&library, &history),
            seen: library
                .followed
                .iter()
                .filter_map(|track| Some(key(&track.name, track.artists.first()?)))
                .collect(),
            playlists: library.playlists,
            history,
        }
    }
}

/// Merge the library and the listening history.
fn heard_songs(library: &GxLibrary, history: &History) -> HashMap<String, (TrackInfo, KnownSong)> {
    let mut songs: HashMap<String, (TrackInfo, KnownSong)> = HashMap::new();
    for (track, liked) in (library.liked.iter().map(|track| (track, true)))
        .chain(library.saved.iter().map(|track| (track, false)))
    {
        let Some(artist) = track.artists.first() else {
            continue;
        };
        let added = track.added_at.map(|at| at.timestamp());
        let entry = songs
            .entry(key(&track.name, artist))
            .or_insert_with(|| (track.clone(), KnownSong::default()));
        if let Some(uri) = &track.uri
            && uri.starts_with("spotify:track:")
        {
            entry.1.spotify_uri.get_or_insert_with(|| uri.clone());
        }
        entry.1.liked |= liked;
        entry.1.added = match (entry.1.added, added) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Local files are preferred, because they play without a connection.
        if is_local(track) && !is_local(&entry.0) {
            entry.0 = track.clone();
        }
    }
    for (track, played) in &library.played {
        let Some(artist) = track.artists.first() else {
            continue;
        };
        let entry = songs
            .entry(key(&track.name, artist))
            .or_insert_with(|| (track.clone(), KnownSong::default()));
        if let Some(uri) = &track.uri
            && uri.starts_with("spotify:track:")
        {
            entry.1.spotify_uri.get_or_insert_with(|| uri.clone());
        }
        if let Played::In(year) = played {
            entry.1.best.insert(*year);
        }
    }
    for (key, listening) in history.songs() {
        if let Some((_, heard)) = songs.get_mut(key) {
            heard.listening = listening.clone();
            if let Some(uri) = &listening.uri
                && uri.starts_with("spotify:track:")
            {
                heard.spotify_uri.get_or_insert_with(|| uri.clone());
            }
        } else if let Some(uri) = &listening.uri
            && listening.plays > 0
            && uri.starts_with("spotify:track:")
        {
            let track = TrackInfo {
                uri: Some(uri.clone()),
                name: listening.title.clone(),
                artists: vec![listening.artist.clone()],
                ..Default::default()
            };
            let heard = KnownSong {
                listening: listening.clone(),
                ..Default::default()
            };
            songs.insert(key.clone(), (track, heard));
        }
    }
    songs
}

pub fn is_local(track: &TrackInfo) -> bool {
    track
        .uri
        .as_ref()
        .is_some_and(|uri| uri.starts_with("mpd:"))
}
/// The main artist.
pub fn artist_uri(track: &TrackInfo) -> Option<String> {
    let id = track.artist_refs.first()?.id.as_ref()?;
    Some(format!("spotify:artist:{id}"))
}
pub fn artist_uris(track: &TrackInfo) -> impl Iterator<Item = String> {
    let ids = track.artist_refs.iter().filter_map(|a| a.id.as_ref());
    ids.map(|id| format!("spotify:artist:{id}"))
}
fn year(track: &TrackInfo) -> Option<i32> {
    track
        .release_date
        .as_ref()?
        .get(..4)?
        .parse()
        .ok()
        .filter(|year| *year > 1000)
}

impl Galaxy {
    pub fn location(&self, uri: &str) -> Option<usize> {
        self.locations
            .get_or_init(|| {
                self.stars
                    .iter()
                    .enumerate()
                    .filter_map(|(index, star)| Some((star.track.uri.clone()?, index)))
                    .collect()
            })
            .get(uri)
            .copied()
    }

    pub fn division(&self, view: super::regions::View) -> &super::regions::Division {
        self.divisions[view as usize].get_or_init(|| super::regions::divide(self, view))
    }

    /// Indices are only valid for the order of the stars in this map.
    pub fn retain(&mut self, keep: impl FnMut(&Star) -> bool) {
        self.stars.retain(keep);
        self.locations.take();
        self.unseen.take();
        self.divisions = Default::default();
    }

    /// Known songs most similar to this one, one per artist. Leaves out poor matches.
    pub fn similar_known_songs(
        &self,
        lead: &Star,
        count: usize,
        wanted: impl Fn(&Star) -> bool,
    ) -> Vec<&Star> {
        const MIN_SIMILARITY: f32 = 0.3;
        let mut near: Vec<(f32, &Star)> = self
            .stars
            .iter()
            .filter(|star| star.heard.is_some() && star.artist != lead.artist && wanted(star))
            .map(|star| (star.spot.similarity(&lead.spot), star))
            .filter(|(similarity, _)| *similarity > MIN_SIMILARITY)
            .collect();
        near.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let mut artists = HashSet::new();
        near.into_iter()
            .map(|(_, star)| star)
            .filter(|star| artists.insert(&star.artist))
            .take(count)
            .collect()
    }
    /// Update play and listener counts.
    pub fn recount(&mut self, store: &Store) {
        use super::regions::View;
        for view in [View::Plays, View::Listeners] {
            self.divisions[view as usize].take();
        }
        for star in &mut self.stars {
            let known = star.track.uri.as_ref().and_then(|uri| store.songs.get(uri));
            if let Some(known) = known {
                star.plays = known.plays;
                star.listeners = store.listeners(&known.track);
            }
        }
    }
    pub fn unheard(&self) -> usize {
        *self.unseen.get_or_init(|| {
            self.stars
                .iter()
                .filter(|star| star.heard.is_none())
                .count()
        })
    }
}

#[cfg(test)]
pub mod tests;
