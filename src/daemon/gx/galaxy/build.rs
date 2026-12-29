//! Builds star records and arranges them on the GX similarity map.
use super::{
    Collection, Galaxy, KnownSong, Metadata, Star, Store, artist_uri, artist_uris, is_local, year,
};
use crate::{
    daemon::gx::{
        history::{folded, key},
        links::{self, Direction, LinkSet},
        space::{self, Point, Position, Vocabulary},
        vibe::plain,
    },
    model::TrackInfo,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Weight of related artists compared to the song's own artists.
const RELATED_WEIGHT: f32 = 0.35;
/// Weights of the link types. Tuned by hiding parts of playlists and measuring
/// how many of the songs were found again.
const GENRE_WEIGHT: f32 = 1.0;
const ARTIST_WEIGHT: f32 = 0.5;
const RECOMMENDATION_WEIGHT: f32 = 1.5;
const PLAYLIST_WEIGHT: f32 = 0.7;
/// The place of a star that is not on the map yet.
const NO_PLACE: Point = [f32::NAN; 2];

impl Galaxy {
    /// Build the map. Positions are saved in the store.
    pub fn assemble(collection: &Collection, store: &mut Store, now: i64) -> Self {
        let galaxy = Self::build(collection, store, now, true);
        for star in &galaxy.stars {
            if let Some(song) = star
                .track
                .uri
                .as_ref()
                .and_then(|uri| store.songs.get_mut(uri))
            {
                song.at = Some(star.at);
            }
        }
        galaxy
    }

    /// Until the full library arrives, we cannot tell which recommendations
    /// the user already knows. Don't persist positions from this partial map.
    pub fn initial(
        library: &super::GxLibrary,
        history: &super::History,
        store: &Store,
        now: i64,
    ) -> Self {
        let collection = Collection {
            heard: super::heard_songs(library, history),
            ..Default::default()
        };
        Self::build(&collection, store, now, false)
    }

    fn build(collection: &Collection, store: &Store, now: i64, include_new: bool) -> Self {
        let builder = StarBuilder::new(collection, store);
        let mut stars = builder.known_songs();
        if include_new {
            let new = builder.new_songs(&stars);
            stars.extend(new);
        }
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
            partial: !include_new,
            stars,
            labels,
            words,
            artist_taste,
            about: store.about.clone(),
            ..Default::default()
        }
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

/// Find the position of every star in the similarity space and on the map. Places
/// on the map are saved in the store.
fn locate(
    stars: &mut [Star],
    words: &Vocabulary,
    playlists: &[(String, Vec<String>)],
    store: &Store,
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
