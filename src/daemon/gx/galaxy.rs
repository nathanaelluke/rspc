//! All songs the map can choose from: those the user knows and new ones.
use super::{
    history::{History, Listening, folded, key},
    space::{self, Label, Point, Spot, Vocabulary},
};
use crate::{daemon::catalog::GxLibrary, model::TrackInfo};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Why a new song is on the map.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Origin {
    /// By an artist the user listens to.
    Artist,
    /// Spotify plays it after this song.
    Radio { title: String },
    /// People who listen to this artist also play it.
    Related { artist: String },
    /// Found for something typed into the map.
    Search { term: String },
}

/// What is remembered about a song from the catalog.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Known {
    pub track: TrackInfo,
    pub plays: Option<u64>,
    pub tags: Vec<(String, f32)>,
    pub at: Option<Point>,
}

/// Kept between runs, so that the map opens at once and stays as it was.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub songs: HashMap<String, Known>,
    /// Monthly listeners by artist.
    pub listeners: HashMap<String, Option<u64>>,
    pub found: HashMap<String, Origin>,
    /// Songs and artists that Spotify should not play for this user.
    pub banned: HashSet<String>,
    /// When new songs were last looked for, in seconds since 1970.
    pub explored: i64,
    /// Artists and terms that were searched for.
    pub searched: HashMap<String, i64>,
}

#[derive(Clone, Debug, Default)]
pub struct Heard {
    pub liked: bool,
    /// When it joined the library.
    pub added: Option<i64>,
    pub listening: Listening,
}
impl Heard {
    /// The last sign that the user listened to it.
    pub fn last(&self) -> Option<i64> {
        self.listening.last.max(self.added)
    }
    pub fn taste(&self) -> f32 {
        let plays = (self.listening.plays as f32).ln_1p();
        1.0 + f32::from(u8::from(self.liked)) + plays - self.listening.skips.min(5) as f32 * 0.5
    }
}

#[derive(Clone, Debug)]
pub struct Star {
    pub track: TrackInfo,
    pub key: String,
    /// The first artist, folded for comparisons.
    pub artist: String,
    pub tags: Vec<(String, f32)>,
    pub spot: Spot,
    pub at: Point,
    pub year: Option<i32>,
    pub plays: Option<u64>,
    pub listeners: Option<u64>,
    /// Absent for songs that are new to the user.
    pub heard: Option<Heard>,
    pub origin: Option<Origin>,
}

#[derive(Clone, Debug, Default)]
pub struct Galaxy {
    pub stars: Vec<Star>,
    pub labels: Vec<Label>,
    pub words: Vocabulary,
    /// How much the user listens to an artist.
    pub fondness: HashMap<String, f32>,
}

/// Songs that count as known, joined from the library and the history.
pub fn heard_songs(library: &GxLibrary, history: &History) -> HashMap<String, (TrackInfo, Heard)> {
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
pub fn artist_uri(track: &TrackInfo) -> Option<String> {
    let id = track.artist_refs.first()?.id.as_ref()?;
    Some(format!("spotify:artist:{id}"))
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
    /// `heard` as returned by `heard_songs`; `seen` are more songs that are
    /// not new. Places on the map are remembered in the store.
    pub fn assemble(
        heard: &HashMap<String, (TrackInfo, Heard)>,
        seen: &HashSet<String>,
        history: &History,
        store: &mut Store,
    ) -> Self {
        let banned = |track: &TrackInfo| {
            track
                .uri
                .as_ref()
                .is_some_and(|uri| store.banned.contains(uri))
                || track
                    .artist_refs
                    .iter()
                    .filter_map(|artist| artist.id.as_ref())
                    .any(|id| store.banned.contains(&format!("spotify:artist:{id}")))
        };
        let star = |key: String, uri: &str, own: Option<&TrackInfo>, heard: Option<Heard>| {
            let known = store.songs.get(uri);
            let mut track = known.map(|known| &known.track).or(own)?.clone();
            if let Some(own) = own {
                track.added_at = own.added_at;
            }
            if banned(&track) || !track.is_playable {
                return None;
            }
            let tags = match known {
                Some(known) if !known.tags.is_empty() => known.tags.clone(),
                _ => track
                    .genres
                    .iter()
                    .flat_map(|genres| genres.split([';', ',', '/']))
                    .map(|genre| (genre.trim().to_lowercase(), 0.8))
                    .filter(|(genre, _)| !genre.is_empty())
                    .collect(),
            };
            Some(Star {
                key,
                artist: folded(track.artists.first().map_or("", String::as_str)),
                tags,
                spot: Spot::default(),
                at: known.and_then(|known| known.at).unwrap_or([f32::NAN; 2]),
                year: year(&track),
                plays: known.and_then(|known| known.plays),
                listeners: artist_uri(&track)
                    .and_then(|uri| store.listeners.get(&uri).copied().flatten()),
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
        let mut found: Vec<_> = store.found.keys().collect();
        found.sort_unstable();
        for uri in found {
            let Some(known) = store.songs.get(uri) else {
                continue;
            };
            let Some(artist) = known.track.artists.first() else {
                continue;
            };
            let key = key(&known.track.name, artist);
            if heard.contains_key(&key)
                || seen.contains(&key)
                || history.songs().contains_key(&key)
                || !taken.insert(key.clone())
            {
                continue;
            }
            stars.extend(star(key, uri, None, None));
        }
        // The same songs must give the same map.
        stars.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        let words = Vocabulary::new(stars.iter().map(|star| star.tags.as_slice()));
        for star in &mut stars {
            star.spot = Spot::new(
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
                *fondness.entry(star.artist.clone()).or_default() += heard.taste().max(0.0);
            }
        }
        Self {
            stars,
            labels,
            words,
            fondness,
        }
    }
    pub fn unheard(&self) -> usize {
        self.stars
            .iter()
            .filter(|star| star.heard.is_none())
            .count()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::model::ArtistRef;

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
            track,
            plays: Some(1000),
            tags: vec![(genre.into(), 0.9)],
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
            followed: Vec::new(),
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
        let heard = heard_songs(&library, &history);
        let seen = HashSet::from([key("Followed", "Two")]);
        let galaxy = Galaxy::assemble(&heard, &seen, &history, &mut store);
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
        assert_eq!(names(true), ["Unheard"]);
        assert_eq!(names(false), ["Liked", "Played", "Saved"]);
        assert_eq!(galaxy.unheard(), 1);
        assert!(galaxy.fondness["one"] > galaxy.fondness["two"]);
        // Places survive for the next start.
        let again = Galaxy::assemble(&heard, &seen, &history, &mut store);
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
    fn own_files_replace_the_stream_and_keep_its_dates() {
        let mut file = track("", "Same", "One");
        file.uri = Some("mpd:music/same.flac".into());
        file.genres = vec!["Folk; Jazz".into()];
        let mut liked = track("a", "Same", "One");
        liked.added_at = chrono::DateTime::from_timestamp(1_600_000_000, 0);
        let library = GxLibrary {
            liked: vec![liked],
            saved: vec![file],
            followed: Vec::new(),
        };
        let history = History::default();
        let heard = heard_songs(&library, &history);
        let (track, listened) = &heard[&key("Same", "One")];
        assert!(is_local(track) && listened.liked);
        assert_eq!(listened.added, Some(1_600_000_000));
        let galaxy = Galaxy::assemble(&heard, &HashSet::new(), &history, &mut Store::default());
        let tags: Vec<_> = galaxy.stars[0]
            .tags
            .iter()
            .map(|(tag, _)| tag.as_str())
            .collect();
        assert_eq!(tags, ["folk", "jazz"]);
    }
}
