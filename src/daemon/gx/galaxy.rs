//! The map of known and new songs that GX picks from.
use super::{
    history::{History, Listening, folded, key, month},
    links::{self, Direction, LinkSet},
    space::{self, Label, Point, Position, Vocabulary},
    vibe::{VibeResult, plain},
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
const STORE_VERSION: u32 = 2;
/// Recommendation responses to keep.
pub(super) const MAX_RECOMMENDATIONS: usize = 400;
/// Weight of related artists compared to the song's own artists.
const RELATED_WEIGHT: f32 = 0.35;
/// Weights of the link types. Tuned by hiding parts of playlists and measuring
/// how many of the songs were found again.
const GENRE_WEIGHT: f32 = 1.0;
const ARTIST_WEIGHT: f32 = 0.5;
const RECOMMENDATION_WEIGHT: f32 = 1.5;
const PLAYLIST_WEIGHT: f32 = 0.7;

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

#[derive(Clone, Debug, Default)]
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

#[derive(Clone, Debug)]
pub struct Star {
    pub track: Arc<TrackInfo>,
    pub key: String,
    /// The first artist, normalized for comparisons.
    pub artist: String,
    /// All artist names, normalized like Vibe texts.
    pub names: Vec<String>,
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

#[derive(Clone, Debug, Default)]
pub struct Galaxy {
    pub stars: Vec<Star>,
    pub labels: Vec<Label>,
    pub words: Vocabulary,
    /// How much the user listens to each artist.
    pub artist_taste: HashMap<String, f32>,
    /// Search data shared by all filters on this map.
    locations: OnceLock<HashMap<String, usize>>,
    divisions: [OnceLock<super::regions::Division>; 4],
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
    /// Build the map. Positions are saved in the store.
    pub fn assemble(collection: &Collection, store: &mut Store, now: i64) -> Self {
        let builder = StarBuilder::new(collection, store);
        let mut stars = builder.known_songs();
        let new = builder.new_songs(&stars);
        stars.extend(new);
        // Sort, so that the same library always gives the same map.
        stars.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        let words = Vocabulary::new(stars.iter().map(|star| star.tags.as_slice()));
        locate(&mut stars, &words, &collection.playlists, store);
        let sounds: Vec<_> = stars
            .iter()
            .map(|star| (&star.spot.sound, star.at))
            .collect();
        let labels = space::labels(&words, &sounds);
        let mut artist_taste: HashMap<String, f32> = HashMap::new();
        for star in &stars {
            if let Some(heard) = &star.heard {
                *artist_taste.entry(star.artist.clone()).or_default() += heard.taste(now);
            }
        }
        Self {
            stars,
            labels,
            words,
            artist_taste,
            about: store.about.clone(),
            ..Default::default()
        }
    }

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

/// Turns songs into stars that have no place on the map yet.
struct StarBuilder<'a> {
    collection: &'a Collection,
    store: &'a Store,
    /// Normalized names of all artists of known songs.
    known_artists: HashSet<String>,
    /// Artists with at least one song that has a genre.
    artists_with_genres: HashSet<String>,
}
impl<'a> StarBuilder<'a> {
    fn new(collection: &'a Collection, store: &'a Store) -> Self {
        Self {
            collection,
            store,
            known_artists: (collection.heard.values())
                .flat_map(|(track, _)| &track.artists)
                .map(|artist| folded(artist))
                .collect(),
            artists_with_genres: (store.songs.values())
                .filter(|known| !known.tags.is_empty())
                .filter_map(|known| artist_uri(&known.track))
                .collect(),
        }
    }

    fn known_songs(&self) -> Vec<Star> {
        (self.collection.heard.iter())
            .filter_map(|(key, (track, heard))| {
                let uri = heard.spotify_uri.as_deref().or(track.uri.as_deref())?;
                self.star(key.clone(), uri, Some(track), Some(heard.clone()))
            })
            .collect()
    }

    /// Songs from searches, without those that the user knows in some version.
    fn new_songs(&self, known: &[Star]) -> Vec<Star> {
        let Collection {
            heard,
            seen,
            history,
            ..
        } = self.collection;
        let mut taken: HashSet<String> = known.iter().map(|star| star.key.clone()).collect();
        let mut found: Vec<_> = self.store.found.keys().collect();
        found.sort_unstable();
        found
            .into_iter()
            .filter_map(|uri| {
                let song = self.store.songs.get(uri)?;
                let key = key(&song.track.name, song.track.artists.first()?);
                let familiar =
                    heard.contains_key(&key) || seen.contains(&key) || history.heard(&key);
                if familiar || self.is_spoken(song) || !taken.insert(key.clone()) {
                    return None;
                }
                self.star(key, uri, None, None)
            })
            .collect()
    }

    /// Whether this is an audiobook, which has no genre and no related musicians.
    fn is_spoken(&self, song: &Metadata) -> bool {
        song.checked != 0
            && song.tags.is_empty()
            && artist_uri(&song.track)
                .and_then(|artist| self.store.related.get(&artist))
                .is_some_and(|related| {
                    let mut related = related.iter();
                    !related.any(|uri| self.artists_with_genres.contains(uri))
                })
    }

    fn is_banned(&self, track: &TrackInfo) -> bool {
        let banned = &self.store.banned;
        track.uri.as_ref().is_some_and(|uri| banned.contains(uri))
            || artist_uris(track).any(|uri| banned.contains(&uri))
    }

    fn star(
        &self,
        key: String,
        uri: &str,
        own: Option<&TrackInfo>,
        heard: Option<KnownSong>,
    ) -> Option<Star> {
        let known = self.store.songs.get(uri);
        let mut track = match (known, own) {
            (_, Some(own)) if is_local(own) => Arc::new(own.clone()),
            (Some(known), _) => Arc::clone(&known.track),
            (None, own) => Arc::new(own?.clone()),
        };
        if let Some(own) = own
            && track.added_at != own.added_at
        {
            Arc::make_mut(&mut track).added_at = own.added_at;
        }
        let metadata_track = known.map_or(&track, |known| &known.track);
        if self.is_banned(&track) || self.is_banned(metadata_track) || !track.is_playable {
            return None;
        }
        let tags = match known {
            Some(known) if !known.tags.is_empty() => Arc::clone(&known.tags),
            _ => Arc::new(file_tags(&track)),
        };
        let mut names = track.artists.iter();
        Some(Star {
            key,
            artist: folded(track.artists.first().map_or("", String::as_str)),
            names: names.clone().map(|name| plain(name)).collect(),
            tags,
            spot: Position::default(),
            at: known.and_then(|known| known.at).unwrap_or(NO_PLACE),
            year: year(&track).or_else(|| year(metadata_track)),
            plays: known.and_then(|known| known.plays),
            listeners: self.store.listeners(metadata_track),
            known_artist: names.any(|name| self.known_artists.contains(&folded(name))),
            heard,
            origin: self.store.found.get(uri).cloned(),
            track,
        })
    }
}

/// The genres in the tags of a local file.
fn file_tags(track: &TrackInfo) -> Vec<(String, f32)> {
    /// Files have no weights, so use a typical one of Spotify's.
    const WEIGHT: f32 = 0.8;
    (track.genres.iter())
        .flat_map(|genres| genres.split([';', ',', '/']))
        .map(|genre| (genre.trim().to_lowercase(), WEIGHT))
        .filter(|(genre, _)| !genre.is_empty())
        .collect()
}

/// The place of a star that is not on the map yet.
const NO_PLACE: Point = [f32::NAN; 2];

/// Find the position of every star in the similarity space and on the map. Places
/// on the map are saved in the store.
fn locate(
    stars: &mut [Star],
    words: &Vocabulary,
    playlists: &[(String, Vec<String>)],
    store: &mut Store,
) {
    let directions = directions(stars, words, playlists, store);
    for (star, direction) in stars.iter_mut().zip(directions) {
        star.spot = Position::new(
            direction,
            words.sound(&star.tags),
            star.year,
            star.plays,
            star.listeners,
            star.heard.as_ref().and_then(KnownSong::last),
        );
    }
    let known: Vec<_> = stars
        .iter()
        .map(|star| Some(star.at).filter(|at| at[0].is_finite()))
        .collect();
    let spots: Vec<_> = stars.iter().map(|star| &star.spot).collect();
    let places = space::arrange(&spots, &known);
    for (star, at) in stars.iter_mut().zip(places) {
        star.at = at;
        let uri = star.track.uri.as_ref();
        if let Some(song) = uri.and_then(|uri| store.songs.get_mut(uri)) {
            song.at = Some(at);
        }
    }
}

/// Compute the direction of every song from its links.
fn directions(
    stars: &[Star],
    words: &Vocabulary,
    playlists: &[(String, Vec<String>)],
    store: &Store,
) -> Vec<Direction> {
    let count = stars.len();
    let mut genres: Vec<Vec<(usize, f32)>> = vec![Vec::new(); words.names().len()];
    // Local files name an artist without an ID.
    let mut pages: HashMap<&str, String> = HashMap::new();
    for star in stars {
        if let Some(uri) = artist_uri(&star.track) {
            pages.entry(&star.artist).or_insert(uri);
        }
    }
    let mut artists: HashMap<&str, Vec<(usize, f32)>> = HashMap::new();
    for (song, star) in stars.iter().enumerate() {
        for (tag, weight) in words.weights(&star.tags) {
            genres[tag].push((song, weight));
        }
        let page = pages.get(star.artist.as_str()).unwrap_or(&star.artist);
        artists.entry(page).or_default().push((song, 1.0));
    }
    // Link songs by the same artist to the same related artists.
    let mut own: Vec<_> = (artists.iter())
        .map(|(artist, songs)| (*artist, songs.clone()))
        .collect();
    own.sort_unstable_by_key(|(artist, _)| *artist);
    for (artist, songs) in own {
        for other in store.related.get(artist).into_iter().flatten() {
            let songs = songs.iter().map(|(song, _)| (*song, RELATED_WEIGHT));
            artists.entry(other).or_default().extend(songs);
        }
    }
    let mut by_genre = LinkSet::new(GENRE_WEIGHT, count);
    for (name, songs) in words.names().iter().zip(&genres) {
        by_genre.link(format!("genre {name}"), songs);
    }
    let mut by_artist = LinkSet::new(ARTIST_WEIGHT, count);
    let mut artists: Vec<_> = artists.into_iter().collect();
    artists.sort_unstable_by_key(|(artist, _)| *artist);
    for (artist, songs) in &artists {
        by_artist.link(format!("artist {artist}"), songs);
    }

    let by_key: HashMap<&str, usize> = (stars.iter().enumerate())
        .map(|(song, star)| (star.key.as_str(), song))
        .collect();
    let by_uri: HashMap<&str, usize> = (stars.iter().enumerate())
        .filter_map(|(song, star)| Some((star.track.uri.as_deref()?, song)))
        .collect();
    let together = |links: &mut LinkSet, name: String, mut songs: Vec<usize>| {
        songs.sort_unstable();
        songs.dedup();
        let strength = links::rarity(count, songs.len());
        let songs: Vec<_> = songs.into_iter().map(|song| (song, strength)).collect();
        links.link(name, &songs);
    };
    let mut by_playlist = LinkSet::new(PLAYLIST_WEIGHT, count);
    for (id, keys) in playlists {
        let songs = keys
            .iter()
            .filter_map(|key| by_key.get(key.as_str()).copied())
            .collect();
        together(&mut by_playlist, format!("playlist {id}"), songs);
    }
    let mut by_list = LinkSet::new(RECOMMENDATION_WEIGHT, count);
    for list in &store.lists {
        let songs = list
            .iter()
            .filter_map(|uri| {
                by_uri.get(uri.as_str()).copied().or_else(|| {
                    // Skip other releases of a song that is already on the map.
                    let track = &store.songs.get(uri)?.track;
                    let key = key(&track.name, track.artists.first()?);
                    by_key.get(key.as_str()).copied()
                })
            })
            .collect();
        let mut hasher = fnv::FnvHasher::default();
        for uri in list {
            std::hash::Hash::hash(uri, &mut hasher);
        }
        let name = format!("list {:016x}", std::hash::Hasher::finish(&hasher));
        together(&mut by_list, name, songs);
    }
    links::directions(count, vec![by_genre, by_artist, by_list, by_playlist])
}

#[cfg(test)]
pub mod tests;
