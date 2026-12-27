//! All songs the map can choose from: those the user knows and new ones.
use super::{
    history::{History, Listening, folded, key, month},
    links::{self, Direction, Ties},
    space::{self, Label, Point, Spot, Vocabulary},
    vibe::{About, plain},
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

/// Why a new song is on the map.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Origin {
    /// By an artist the user listens to.
    Artist,
    /// It goes with this song, or with what goes with it.
    Near { title: String, steps: u8 },
    /// By an artist whose listeners also play this one, or one further on.
    Related { artist: String, steps: u8 },
    /// Found for something typed into the map.
    Search { term: String },
}

/// Genres and moods with their weights.
pub type Tags = Arc<Vec<(String, f32)>>;

/// What is remembered about a song from the catalog.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Known {
    /// Shared with the map, which has the same songs.
    #[serde(with = "shared")]
    pub track: Arc<TrackInfo>,
    pub plays: Option<u64>,
    #[serde(with = "shared")]
    pub tags: Tags,
    pub at: Option<Point>,
    /// When Spotify was asked about it, in seconds since 1970.
    pub checked: i64,
}

/// What is shared in memory is written down like anything else.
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

/// Changes when stored places or facts would no longer suit the space.
const LAYOUT: u32 = 2;
/// Answers to keep. Old ones say the same as new ones.
const MAX_LISTS: usize = 400;
/// How much a song is tied to the artists related to its own.
const RELATED: f32 = 0.35;
/// How much each kind of tie counts. These did best at finding the rest of a
/// playlist from four of its songs.
const GENRES: f32 = 1.0;
const ARTISTS: f32 = 0.5;
const LISTS: f32 = 1.5;
const PLAYLISTS: f32 = 0.7;

/// Kept between runs, so that the map opens at once and stays as it was.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    layout: u32,
    pub songs: HashMap<String, Known>,
    /// Monthly listeners by artist.
    pub listeners: HashMap<String, Option<u64>>,
    /// When Spotify was asked about them.
    pub met: HashMap<String, i64>,
    /// Artists with the same listeners, by artist.
    pub related: HashMap<String, Vec<String>>,
    /// Songs that Spotify considers to go together, the latest last.
    pub lists: VecDeque<Vec<String>>,
    pub found: HashMap<String, Origin>,
    /// Songs and artists that Spotify should not play for this user.
    pub banned: HashSet<String>,
    /// When new songs were last looked for, in seconds since 1970.
    pub explored: i64,
    /// When what was typed was searched for.
    pub searched: HashMap<String, i64>,
    /// What it means.
    pub about: HashMap<String, About>,
}

impl Store {
    /// This store, or an empty one if it is from another version of GX.
    pub fn current(self) -> Self {
        if self.layout == LAYOUT {
            return self;
        }
        Self {
            layout: LAYOUT,
            ..Default::default()
        }
    }
    /// The monthly listeners of the best known of its artists. Nothing if one
    /// of them is missing.
    pub fn listeners(&self, track: &TrackInfo) -> Option<u64> {
        let artists = track.artist_refs.iter();
        let counts = artists.map(|artist| {
            let uri = format!("spotify:artist:{}", artist.id.as_ref()?);
            self.listeners.get(&uri).copied().flatten()
        });
        counts.collect::<Option<Vec<u64>>>()?.into_iter().max()
    }
    pub fn add_list(&mut self, songs: Vec<String>) {
        self.lists.push_back(songs);
        while self.lists.len() > MAX_LISTS {
            self.lists.pop_front();
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Heard {
    pub liked: bool,
    /// When it joined the library.
    pub added: Option<i64>,
    pub listening: Listening,
    /// Years in which it was one of the songs that the user played most, here
    /// or anywhere else.
    pub best: BTreeSet<i32>,
}
impl Heard {
    /// The last sign that the user listened to it.
    pub fn last(&self) -> Option<i64> {
        let best = self.best.last().map(|year| middle(*year));
        self.listening.last.max(self.added).max(best)
    }
    /// How much the user likes it, from good signs only. Moving on from a song
    /// can mean anything, so it does not count. Recent signs count more.
    pub fn taste(&self, now: i64) -> f32 {
        const HALF: f32 = 6.0;
        let faded = |months: f32| 0.5_f32.powf(months.max(0.0) / HALF);
        let recent: f32 = self
            .listening
            .months
            .iter()
            .map(|(at, plays)| *plays as f32 * faded((month(now) - at) as f32))
            .sum();
        let joined = self
            .added
            .map_or(0.0, |at| faded((month(now) - month(at)) as f32));
        // A year ends with its last month, and this one has not ended.
        let best = |year: &i32| 0.4 + faded((month(now) - (year * 12 + 11)) as f32);
        1.0 + f32::from(u8::from(self.liked))
            + 0.5 * (self.listening.plays as f32).ln_1p()
            + recent.ln_1p()
            + 0.5 * joined
            + self.best.iter().map(best).sum::<f32>().ln_1p()
    }
}

/// The middle of a year, in seconds since 1970.
pub fn middle(year: i32) -> i64 {
    chrono::NaiveDate::from_ymd_opt(year, 7, 1)
        .and_then(|day| day.and_hms_opt(0, 0, 0))
        .map_or(0, |time| time.and_utc().timestamp())
}

#[derive(Clone, Debug)]
pub struct Star {
    pub track: Arc<TrackInfo>,
    pub key: String,
    /// The first artist, folded for comparisons.
    pub artist: String,
    /// All artists as they may be typed.
    pub names: Vec<String>,
    pub tags: Tags,
    pub spot: Spot,
    pub at: Point,
    pub year: Option<i32>,
    pub plays: Option<u64>,
    pub listeners: Option<u64>,
    /// Absent for songs that are new to the user.
    pub heard: Option<Heard>,
    /// The user has heard something by one of its artists.
    pub known_artist: bool,
    pub origin: Option<Origin>,
}

#[derive(Clone, Debug, Default)]
pub struct Galaxy {
    pub stars: Vec<Star>,
    pub labels: Vec<Label>,
    pub words: Vocabulary,
    /// How much the user listens to an artist.
    pub fondness: HashMap<String, f32>,
    /// These are shared by every filter applied to this map.
    locations: OnceLock<HashMap<String, usize>>,
    divisions: [OnceLock<super::regions::Division>; 4],
    unseen: OnceLock<usize>,
    /// What Spotify knows about typed texts.
    pub about: HashMap<String, About>,
}

/// Everything the user has and has heard.
#[derive(Default)]
pub struct Collection {
    /// Songs that count as known, by key.
    pub heard: HashMap<String, (TrackInfo, Heard)>,
    /// More songs that are not new.
    pub seen: HashSet<String>,
    /// The songs of each playlist, by key.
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

/// Songs that count as known, joined from the library and the history.
fn heard_songs(library: &GxLibrary, history: &History) -> HashMap<String, (TrackInfo, Heard)> {
    let mut songs: HashMap<String, (TrackInfo, Heard)> = HashMap::new();
    for (track, liked) in (library.liked.iter().map(|track| (track, true)))
        .chain(library.saved.iter().map(|track| (track, false)))
    {
        let Some(artist) = track.artists.first() else {
            continue;
        };
        let added = track.added_at.map(|at| at.timestamp());
        let entry = songs
            .entry(key(&track.name, artist))
            .or_insert_with(|| (track.clone(), Heard::default()));
        entry.1.liked |= liked;
        entry.1.added = match (entry.1.added, added) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        // Own files sound the same and do not need a connection.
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
            .or_insert_with(|| (track.clone(), Heard::default()));
        if let Played::In(year) = played {
            entry.1.best.insert(*year);
        }
    }
    for (key, listening) in history.songs() {
        if let Some((_, heard)) = songs.get_mut(key) {
            heard.listening = listening.clone();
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
            let heard = Heard {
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
/// The artist it is mostly by.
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
    /// Places on the map are remembered in the store.
    pub fn assemble(collection: &Collection, store: &mut Store, now: i64) -> Self {
        let Collection {
            heard,
            seen,
            history,
            playlists,
        } = collection;
        let banned = |track: &TrackInfo| {
            track
                .uri
                .as_ref()
                .is_some_and(|uri| store.banned.contains(uri))
                || artist_uris(track).any(|uri| store.banned.contains(&uri))
        };
        let met: HashSet<String> = (heard.values())
            .flat_map(|(track, _)| &track.artists)
            .map(|artist| folded(artist))
            .collect();
        let star = |key: String, uri: &str, own: Option<&TrackInfo>, heard: Option<Heard>| {
            let known = store.songs.get(uri);
            let mut track = match (known, own) {
                (Some(known), _) => Arc::clone(&known.track),
                (None, own) => Arc::new(own?.clone()),
            };
            if let Some(own) = own
                && track.added_at != own.added_at
            {
                Arc::make_mut(&mut track).added_at = own.added_at;
            }
            if banned(&track) || !track.is_playable {
                return None;
            }
            let tags = match known {
                Some(known) if !known.tags.is_empty() => Arc::clone(&known.tags),
                _ => Arc::new(
                    track
                        .genres
                        .iter()
                        .flat_map(|genres| genres.split([';', ',', '/']))
                        .map(|genre| (genre.trim().to_lowercase(), 0.8))
                        .filter(|(genre, _)| !genre.is_empty())
                        .collect(),
                ),
            };
            Some(Star {
                key,
                artist: folded(track.artists.first().map_or("", String::as_str)),
                names: track.artists.iter().map(|name| plain(name)).collect(),
                tags,
                spot: Spot::default(),
                at: known.and_then(|known| known.at).unwrap_or([f32::NAN; 2]),
                year: year(&track),
                plays: known.and_then(|known| known.plays),
                listeners: store.listeners(&track),
                known_artist: track.artists.iter().any(|name| met.contains(&folded(name))),
                heard,
                origin: store.found.get(uri).cloned(),
                track,
            })
        };
        let mut stars: Vec<Star> = heard
            .iter()
            .filter_map(|(key, (track, heard))| {
                star(
                    key.clone(),
                    track.uri.as_ref()?,
                    Some(track),
                    Some(heard.clone()),
                )
            })
            .collect();
        let mut taken: HashSet<String> = stars.iter().map(|star| star.key.clone()).collect();
        let with_genres: HashSet<String> = store
            .songs
            .values()
            .filter(|known| !known.tags.is_empty())
            .filter_map(|known| artist_uri(&known.track))
            .collect();
        // Audiobooks and radio plays have no genre, and neither has anyone
        // related to who made them. Music without a genre mostly has company.
        let spoken = |known: &Known| {
            known.checked != 0
                && known.tags.is_empty()
                && artist_uri(&known.track)
                    .and_then(|artist| store.related.get(&artist))
                    .is_some_and(|related| !related.iter().any(|uri| with_genres.contains(uri)))
        };
        let mut found: Vec<_> = store.found.keys().collect();
        found.sort_unstable();
        for uri in found {
            let Some(known) = store.songs.get(uri) else {
                continue;
            };
            let Some(artist) = known.track.artists.first() else {
                continue;
            };
            if spoken(known) {
                continue;
            }
            let key = key(&known.track.name, artist);
            if heard.contains_key(&key)
                || seen.contains(&key)
                || history.heard(&key)
                || !taken.insert(key.clone())
            {
                continue;
            }
            stars.extend(star(key, uri, None, None));
        }
        // The same songs must give the same map.
        stars.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        let words = Vocabulary::new(stars.iter().map(|star| star.tags.as_slice()));
        let directions = directions(&stars, &words, playlists, store);
        for (star, direction) in stars.iter_mut().zip(directions) {
            star.spot = Spot::new(
                direction,
                words.sound(&star.tags),
                star.year,
                star.plays,
                star.listeners,
                star.heard.as_ref().and_then(Heard::last),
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
            if let Some(known) = star
                .track
                .uri
                .as_ref()
                .and_then(|uri| store.songs.get_mut(uri))
            {
                known.at = Some(at);
            }
        }
        let regions: Vec<_> = stars
            .iter()
            .map(|star| (&star.spot.sound, star.at))
            .collect();
        let labels = space::labels(&words, &regions);
        let mut fondness: HashMap<String, f32> = HashMap::new();
        for star in &stars {
            if let Some(heard) = &star.heard {
                *fondness.entry(star.artist.clone()).or_default() += heard.taste(now);
            }
        }
        Self {
            stars,
            labels,
            words,
            fondness,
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

    /// Indices are only valid for one ordering of the stars.
    pub fn retain(&mut self, keep: impl FnMut(&Star) -> bool) {
        self.stars.retain(keep);
        self.locations.take();
        self.unseen.take();
        self.divisions = Default::default();
    }

    /// The songs the user knows that go best with this one, each by another
    /// artist. Better none than some that do not fit.
    pub fn company(&self, lead: &Star, count: usize, wanted: impl Fn(&Star) -> bool) -> Vec<&Star> {
        const NEAR: f32 = 0.3;
        let mut near: Vec<(f32, &Star)> = self
            .stars
            .iter()
            .filter(|star| star.heard.is_some() && star.artist != lead.artist && wanted(star))
            .map(|star| (star.spot.similarity(&lead.spot), star))
            .filter(|(similarity, _)| *similarity > NEAR)
            .collect();
        near.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let mut artists = HashSet::new();
        near.into_iter()
            .map(|(_, star)| star)
            .filter(|star| artists.insert(&star.artist))
            .take(count)
            .collect()
    }
    /// Take over newer numbers.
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

/// Where every song is, from all that ties it to the others.
fn directions(
    stars: &[Star],
    words: &Vocabulary,
    playlists: &[(String, Vec<String>)],
    store: &Store,
) -> Vec<Direction> {
    let count = stars.len();
    let mut genres: Vec<Vec<(usize, f32)>> = vec![Vec::new(); words.names().len()];
    // Own files name their artist, but have no link to it.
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
    // Songs by the same artist are tied to the same others.
    let mut own: Vec<_> = (artists.iter())
        .map(|(artist, songs)| (*artist, songs.clone()))
        .collect();
    own.sort_unstable_by_key(|(artist, _)| *artist);
    for (artist, songs) in own {
        for other in store.related.get(artist).into_iter().flatten() {
            let songs = songs.iter().map(|(song, _)| (*song, RELATED));
            artists.entry(other).or_default().extend(songs);
        }
    }
    let mut by_genre = Ties::new(GENRES, count);
    for (name, songs) in words.names().iter().zip(&genres) {
        by_genre.tie(format!("genre {name}"), songs);
    }
    let mut by_artist = Ties::new(ARTISTS, count);
    let mut artists: Vec<_> = artists.into_iter().collect();
    artists.sort_unstable_by_key(|(artist, _)| *artist);
    for (artist, songs) in &artists {
        by_artist.tie(format!("artist {artist}"), songs);
    }

    let by_key: HashMap<&str, usize> = (stars.iter().enumerate())
        .map(|(song, star)| (star.key.as_str(), song))
        .collect();
    let by_uri: HashMap<&str, usize> = (stars.iter().enumerate())
        .filter_map(|(song, star)| Some((star.track.uri.as_deref()?, song)))
        .collect();
    let together = |ties: &mut Ties, name: String, mut songs: Vec<usize>| {
        songs.sort_unstable();
        songs.dedup();
        let strength = links::rarity(count, songs.len());
        let songs: Vec<_> = songs.into_iter().map(|song| (song, strength)).collect();
        ties.tie(name, &songs);
    };
    let mut by_playlist = Ties::new(PLAYLISTS, count);
    for (id, keys) in playlists {
        let songs = keys
            .iter()
            .filter_map(|key| by_key.get(key.as_str()).copied())
            .collect();
        together(&mut by_playlist, format!("playlist {id}"), songs);
    }
    let mut by_list = Ties::new(LISTS, count);
    for list in &store.lists {
        let songs = list
            .iter()
            .filter_map(|uri| {
                by_uri.get(uri.as_str()).copied().or_else(|| {
                    // Another release of a song on the map.
                    let track = &store.songs.get(uri)?.track;
                    let key = key(&track.name, track.artists.first()?);
                    by_key.get(key.as_str()).copied()
                })
            })
            .collect();
        let name = list.first().map_or("", String::as_str);
        together(&mut by_list, format!("list {name}"), songs);
    }
    links::directions(count, vec![by_genre, by_artist, by_list, by_playlist])
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::ArtistRef;

    const NOW: i64 = 1_790_000_000;

    pub fn track(id: &str, title: &str, artist: &str) -> TrackInfo {
        TrackInfo {
            uri: Some(format!("spotify:track:{id}")),
            name: title.into(),
            artists: vec![artist.into()],
            artist_refs: vec![ArtistRef {
                id: Some(folded(artist)),
                name: artist.into(),
            }],
            release_date: Some("2015".into()),
            duration_ms: 200_000,
            ..Default::default()
        }
    }
    pub fn remember(store: &mut Store, track: TrackInfo, genre: &str, origin: Option<Origin>) {
        let uri = track.uri.clone().unwrap();
        if let Some(origin) = origin {
            store.found.insert(uri.clone(), origin);
        }
        let known = Known {
            track: Arc::new(track),
            plays: Some(1000),
            checked: 0,
            tags: Arc::new(vec![(genre.into(), 0.9)]),
            at: None,
        };
        store.songs.insert(uri, known);
    }

    #[test]
    fn songs_known_in_any_way_are_never_new() {
        let mut store = Store::default();
        for (id, title, artist) in [
            ("a", "Liked", "One"),
            ("b", "Saved - Remastered", "One"),
            ("c", "Played", "Two"),
            ("d", "Followed", "Two"),
            ("e", "Skipped", "Two"),
            ("f", "Unheard", "Two"),
            ("g", "Unheard (Live)", "Two"),
            ("h", "Unwanted", "Three"),
        ] {
            remember(
                &mut store,
                track(id, title, artist),
                "folk",
                Some(Origin::Artist),
            );
        }
        store.banned.insert("spotify:artist:three".into());
        let library = GxLibrary {
            liked: vec![track("x", "Liked", "One")],
            saved: vec![track("y", "Saved", "One")],
            ..Default::default()
        };
        let mut history = History::default();
        for (title, ms, skipped) in [("Played", 200_000, false), ("Skipped", 2_000, true)] {
            history
                .add(super::super::history::Play {
                    at: 1_700_000_000,
                    uri: Some(format!("spotify:track:{}", if skipped { "e" } else { "c" })),
                    title: title.into(),
                    artist: "Two".into(),
                    ms,
                    skipped,
                })
                .unwrap();
        }
        let collection = Collection {
            seen: HashSet::from([key("Followed", "Two")]),
            ..Collection::new(library, history)
        };
        let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
        let names = |new: bool| {
            let mut names: Vec<_> = galaxy
                .stars
                .iter()
                .filter(|star| star.heard.is_none() == new)
                .map(|star| star.track.name.as_str())
                .collect();
            names.sort_unstable();
            names
        };
        // Moving on after two seconds does not make a song known.
        assert_eq!(names(true), ["Skipped", "Unheard"]);
        assert_eq!(names(false), ["Liked", "Played", "Saved"]);
        assert_eq!(galaxy.unheard(), 2);
        assert!(galaxy.fondness["one"] > galaxy.fondness["two"]);
        // Places survive for the next start.
        let again = Galaxy::assemble(&collection, &mut store, NOW);
        let place = |galaxy: &Galaxy| {
            let star = galaxy
                .stars
                .iter()
                .find(|star| star.track.name == "Unheard");
            star.unwrap().at
        };
        assert_eq!(place(&galaxy), place(&again));
    }

    #[test]
    fn every_artist_of_a_song_counts() {
        let mut store = Store::default();
        let together = |id: &str, artists: &[&str]| {
            let mut song = track(id, id, artists[0]);
            let all = artists.iter().map(|name| track(id, id, name));
            song.artist_refs = all.flat_map(|track| track.artist_refs).collect();
            song.artists = artists.iter().map(|name| (*name).to_owned()).collect();
            song
        };
        for song in [
            together("alone", &["small"]),
            together("guest", &["small", "star"]),
            together("stranger", &["small", "nobody"]),
        ] {
            remember(&mut store, song, "folk", Some(Origin::Artist));
        }
        for (artist, listeners) in [("small", Some(900)), ("star", Some(9_000_000))] {
            let uri = format!("spotify:artist:{artist}");
            store.listeners.insert(uri, listeners);
        }
        let library = GxLibrary {
            liked: vec![track("x", "Liked", "Star")],
            ..Default::default()
        };
        let collection = Collection::new(library, History::default());
        let mut galaxy = Galaxy::assemble(&collection, &mut store, NOW);
        let find = |galaxy: &Galaxy, name: &str| {
            let star = galaxy.stars.iter().find(|star| star.track.name == name);
            star.map(|star| (star.listeners, star.known_artist))
        };
        assert_eq!(find(&galaxy, "alone"), Some((Some(900), false)));
        assert_eq!(find(&galaxy, "guest"), Some((Some(9_000_000), true)));
        assert_eq!(find(&galaxy, "stranger"), Some((None, false)));

        // Newer numbers count without another map.
        store
            .listeners
            .insert("spotify:artist:nobody".into(), Some(5));
        store
            .listeners
            .insert("spotify:artist:small".into(), Some(1200));
        store.songs.get_mut("spotify:track:alone").unwrap().plays = Some(7);
        galaxy.recount(&store);
        assert_eq!(find(&galaxy, "alone"), Some((Some(1200), false)));
        assert_eq!(find(&galaxy, "stranger"), Some((Some(1200), false)));
        let alone = galaxy.stars.iter().find(|star| star.track.name == "alone");
        assert_eq!(alone.unwrap().plays, Some(7));
    }

    #[test]
    fn what_was_played_elsewhere_is_known() {
        let mut store = Store::default();
        for id in ["a", "b", "c"] {
            remember(
                &mut store,
                track(id, id, "One"),
                "folk",
                Some(Origin::Artist),
            );
        }
        let library = GxLibrary {
            played: vec![
                (track("x", "a", "One"), Played::In(2022)),
                (track("x", "a", "One"), Played::In(2023)),
                (track("b", "b", "One"), Played::Once),
            ],
            ..Default::default()
        };
        let collection = Collection::new(library, History::default());
        let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
        let heard = |name: &str| {
            let mut stars = galaxy.stars.iter();
            let star = stars.find(|star| star.track.name == name).unwrap();
            star.heard.as_ref()
        };
        let (a, b) = (heard("a").unwrap(), heard("b").unwrap());
        assert!(heard("c").is_none());
        assert_eq!(a.best, BTreeSet::from([2022, 2023]));
        assert_eq!((a.last(), b.last()), (Some(middle(2023)), None));
        assert!(a.taste(NOW) > b.taste(NOW) + 0.3);
    }

    #[test]
    fn own_files_replace_the_stream_and_keep_its_dates() {
        let mut file = track("", "Same", "One");
        file.uri = Some("mpd:music/same.flac".into());
        file.genres = vec!["Folk; Jazz".into()];
        let mut liked = track("a", "Same", "One");
        liked.added_at = chrono::DateTime::from_timestamp(1_600_000_000, 0);
        let library = GxLibrary {
            liked: vec![liked],
            saved: vec![file],
            ..Default::default()
        };
        let collection = Collection::new(library, History::default());
        let (track, listened) = &collection.heard[&key("Same", "One")];
        assert!(is_local(track) && listened.liked);
        assert_eq!(listened.added, Some(1_600_000_000));
        let galaxy = Galaxy::assemble(&collection, &mut Store::default(), NOW);
        let tags: Vec<_> = galaxy.stars[0]
            .tags
            .iter()
            .map(|(tag, _)| tag.as_str())
            .collect();
        assert_eq!(tags, ["folk", "jazz"]);
    }

    #[test]
    fn songs_without_genres_get_a_place_from_their_company() {
        let mut store = Store::default();
        let mut tracks = Vec::new();
        for i in 0..40 {
            let genre = ["folk", "metal"][i % 2];
            let track = track(
                &i.to_string(),
                &format!("{i}"),
                &format!("{genre} {}", i / 8),
            );
            remember(&mut store, track.clone(), genre, None);
            tracks.push(track);
        }
        for uri in ["spotify:track:0", "spotify:track:1", "spotify:track:2"] {
            store.songs.get_mut(uri).unwrap().tags = Tags::default();
        }
        let list = [2, 4, 6, 20, 22].map(|i| format!("spotify:track:{i}"));
        store.add_list(list.to_vec());
        let library = GxLibrary {
            liked: tracks,
            ..Default::default()
        };
        let collection = Collection::new(library, History::default());
        let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
        let spot = |i: usize| {
            let mut stars = galaxy.stars.iter();
            &stars.find(|s| s.track.name == i.to_string()).unwrap().spot
        };
        // By their artists, and by a list.
        for (i, folk, metal) in [(0, 10, 11), (1, 11, 10), (2, 30, 31)] {
            let (same, other) = (
                spot(i).similarity(spot(folk)),
                spot(i).similarity(spot(metal)),
            );
            assert!(same > other + 0.1, "{i}: {same} {other}");
        }
    }

    #[test]
    fn audiobooks_are_not_offered_but_music_without_a_genre_is() {
        let mut store = Store::default();
        let origin = || Some(Origin::Artist);
        remember(&mut store, track("0", "Tune", "Known"), "folk", origin());
        for (id, artist, related) in [
            ("1", "Reader", vec!["other reader"]),
            ("2", "Obscure", vec!["other reader", "known"]),
            ("3", "Alone", vec![]),
            ("4", "Unknown", vec!["known"]),
            ("5", "Pending", vec![]),
        ] {
            remember(&mut store, track(id, artist, artist), "", origin());
            let song = format!("spotify:track:{id}");
            let known = store.songs.get_mut(&song).unwrap();
            known.tags = Tags::default();
            // Missing descriptors do not tell us that a track lacks genres.
            if artist == "Pending" {
                known.plays = None;
            } else {
                known.checked = NOW;
            }
            let uri = |name: &str| format!("spotify:artist:{}", folded(name));
            let related = related.into_iter().map(uri).collect();
            store.related.insert(uri(artist), related);
        }
        store.related.remove("spotify:artist:unknown");
        let collection = Collection::new(GxLibrary::default(), History::default());
        let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
        let names: Vec<_> = galaxy.stars.iter().map(|s| s.track.name.as_str()).collect();
        assert_eq!(names, ["Obscure", "Pending", "Tune", "Unknown"]);
    }

    #[test]
    fn recent_signs_count_more_and_skips_never_count() {
        let heard = |ages: &[i64], skipped: bool| {
            let mut history = History::default();
            for age in ages {
                let play = super::super::history::Play {
                    at: NOW - age * 30 * 86_400,
                    uri: None,
                    title: "A".into(),
                    artist: "B".into(),
                    ms: 100_000,
                    skipped,
                };
                history.add(play).unwrap();
            }
            Heard {
                listening: history.songs()[&key("A", "B")].clone(),
                ..Default::default()
            }
        };
        let taste = |ages: &[i64], skipped| heard(ages, skipped).taste(NOW);
        assert!(taste(&[1, 1], false) > taste(&[1], false));
        assert!(taste(&[1], false) > taste(&[30], false) + 0.3);
        assert!(taste(&[30], false) > Heard::default().taste(NOW));
        assert_eq!(taste(&[0, 0, 0], true), Heard::default().taste(NOW));
    }

    #[test]
    fn a_store_from_an_older_version_starts_over() {
        let old: Store = serde_json::from_str(r#"{"explored":5}"#).unwrap();
        let store = old.current();
        assert_eq!(store.explored, 0);
        let mut again: Store =
            serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        again.explored = 7;
        assert_eq!(again.current().explored, 7);
    }
}
