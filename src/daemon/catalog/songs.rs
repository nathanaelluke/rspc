//! Every song seen so far. A library easily has tens of thousands, and those
//! on one album repeat most of their text, so songs share it here.
use crate::model::{ArtistRef, TrackInfo};
use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::Arc,
};

#[derive(PartialEq, Eq, Hash)]
struct Album {
    name: String,
    id: Option<String>,
    artists: Vec<String>,
    genres: Vec<String>,
    release_date: Option<String>,
    image_url: Option<String>,
}
impl Album {
    fn of(track: &TrackInfo) -> Self {
        Self {
            name: track.album.clone(),
            id: track.album_id.clone(),
            artists: track.album_artists.clone(),
            genres: track.genres.clone(),
            release_date: track.release_date.clone(),
            image_url: track.image_url.clone(),
        }
    }
    fn matches(&self, track: &TrackInfo) -> bool {
        self.name == track.album
            && self.id == track.album_id
            && self.artists == track.album_artists
            && self.genres == track.genres
            && self.release_date == track.release_date
            && self.image_url == track.image_url
    }
}

#[derive(PartialEq, Eq, Hash)]
struct Credits {
    names: Vec<String>,
    refs: Vec<ArtistRef>,
}
impl Credits {
    fn of(track: &TrackInfo) -> Self {
        Self {
            names: track.artists.clone(),
            refs: track.artist_refs.clone(),
        }
    }
    fn matches(&self, track: &TrackInfo) -> bool {
        self.names == track.artists && self.refs == track.artist_refs
    }
}

#[derive(PartialEq)]
enum Id {
    /// The ID at the end of a Spotify URI.
    InUri,
    Other(Option<Box<str>>),
}

struct Song {
    id: Id,
    name: Box<str>,
    album: Arc<Album>,
    credits: Arc<Credits>,
    duration_ms: u64,
    added_at: Option<chrono::DateTime<chrono::Utc>>,
    track_number: u32,
    disc_number: u32,
    explicit: bool,
    is_local: bool,
    is_playable: bool,
    tags: Box<[(String, String)]>,
}

fn id_in(uri: &str) -> &str {
    uri.rsplit(':').next().unwrap_or_default()
}

impl Song {
    fn id<'a>(&'a self, uri: &'a str) -> Option<&'a str> {
        match &self.id {
            Id::InUri => Some(id_in(uri)),
            Id::Other(id) => id.as_deref(),
        }
    }
    fn matches(&self, uri: &str, track: &TrackInfo) -> bool {
        *self.name == *track.name
            && self.id(uri) == track.id.as_deref()
            && self.duration_ms == track.duration_ms
            && self.added_at == track.added_at
            && self.track_number == track.track_number
            && self.disc_number == track.disc_number
            && self.explicit == track.explicit
            && self.is_local == track.is_local
            && self.is_playable == track.is_playable
            && *self.tags == *track.tags
            && self.album.matches(track)
            && self.credits.matches(track)
    }
    fn track(&self, uri: &str) -> TrackInfo {
        TrackInfo {
            uri: Some(uri.to_owned()),
            id: self.id(uri).map(str::to_owned),
            name: self.name.to_string(),
            duration_ms: self.duration_ms,
            artists: self.credits.names.clone(),
            artist_refs: self.credits.refs.clone(),
            album: self.album.name.clone(),
            album_id: self.album.id.clone(),
            album_artists: self.album.artists.clone(),
            genres: self.album.genres.clone(),
            release_date: self.album.release_date.clone(),
            added_at: self.added_at,
            track_number: self.track_number,
            disc_number: self.disc_number,
            image_url: self.album.image_url.clone(),
            explicit: self.explicit,
            is_local: self.is_local,
            is_playable: self.is_playable,
            tags: self.tags.to_vec(),
        }
    }
}

const MAX_SONGS: usize = 50_000;

#[derive(Default)]
pub(super) struct Songs {
    songs: HashMap<Box<str>, (Song, u64)>,
    albums: HashSet<Arc<Album>>,
    credits: HashSet<Arc<Credits>>,
    clock: u64,
}

/// Return the shared copy of a value.
fn share<T: Eq + Hash>(known: &mut HashSet<Arc<T>>, value: T) -> Arc<T> {
    if let Some(shared) = known.get(&value) {
        return Arc::clone(shared);
    }
    let shared = Arc::new(value);
    known.insert(Arc::clone(&shared));
    shared
}

impl Songs {
    pub(super) fn get(&self, uri: &str) -> Option<TrackInfo> {
        Some(self.songs.get(uri)?.0.track(uri))
    }

    pub(super) fn remember(&mut self, tracks: &[TrackInfo]) {
        // Neighbors usually come from the same album.
        let mut last: Option<(Arc<Album>, Arc<Credits>)> = None;
        for track in tracks {
            let Some(uri) = track.uri.as_deref() else {
                continue;
            };
            self.clock = self.clock.wrapping_add(1);
            let tick = self.clock;
            if let Some((song, used)) = self.songs.get_mut(uri)
                && song.matches(uri, track)
            {
                *used = tick;
                continue;
            }
            let album = match &last {
                Some((album, _)) if album.matches(track) => Arc::clone(album),
                _ => share(&mut self.albums, Album::of(track)),
            };
            let credits = match &last {
                Some((_, credits)) if credits.matches(track) => Arc::clone(credits),
                _ => share(&mut self.credits, Credits::of(track)),
            };
            last = Some((Arc::clone(&album), Arc::clone(&credits)));
            let id = match track.id.as_deref() {
                Some(id) if id == id_in(uri) => Id::InUri,
                id => Id::Other(id.map(Into::into)),
            };
            self.songs.insert(
                uri.into(),
                (
                    Song {
                        id,
                        name: track.name.as_str().into(),
                        album,
                        credits,
                        duration_ms: track.duration_ms,
                        added_at: track.added_at,
                        track_number: track.track_number,
                        disc_number: track.disc_number,
                        explicit: track.explicit,
                        is_local: track.is_local,
                        is_playable: track.is_playable,
                        tags: track.tags.clone().into(),
                    },
                    tick,
                ),
            );
        }
    }

    /// All credited artists, indexed so that lookups do not scan every song.
    pub(super) fn artists(&self) -> impl Iterator<Item = &ArtistRef> {
        self.credits.iter().flat_map(|credits| &credits.refs)
    }

    pub(super) fn len(&self) -> usize {
        self.songs.len()
    }

    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    /// Cap remembered songs and drop interned album/credit entries no longer referenced.
    pub(super) fn trim(&mut self) {
        if self.songs.len() > MAX_SONGS {
            let target = MAX_SONGS * 3 / 4;
            let remove = self.songs.len() - target;
            let mut order: Vec<(u64, Box<str>)> = self
                .songs
                .iter()
                .map(|(uri, (_, used))| (*used, uri.clone()))
                .collect();
            order.select_nth_unstable_by_key(remove - 1, |&(used, _)| used);
            for (_, uri) in order.into_iter().take(remove) {
                self.songs.remove(&uri);
            }
        }
        self.albums.retain(|album| Arc::strong_count(album) > 1);
        self.credits
            .retain(|credits| Arc::strong_count(credits) > 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: u32) -> TrackInfo {
        TrackInfo {
            uri: Some(format!("spotify:track:song{index}")),
            id: Some(format!("song{index}")),
            name: format!("Song {index}"),
            duration_ms: 1000 + u64::from(index),
            artists: vec!["One".into(), "Two".into()],
            artist_refs: vec![
                ArtistRef {
                    id: Some("one".into()),
                    name: "One".into(),
                },
                ArtistRef {
                    id: None,
                    name: "Two".into(),
                },
            ],
            album: "Album".into(),
            album_id: Some("album".into()),
            album_artists: vec!["One".into()],
            genres: vec!["Jazz".into()],
            release_date: Some("2001-02-03".into()),
            added_at: chrono::DateTime::from_timestamp(1_700_000_000, 0),
            track_number: index,
            disc_number: 2,
            image_url: Some("https://example.invalid/cover".into()),
            explicit: true,
            is_local: false,
            is_playable: false,
            tags: vec![("Composer".into(), "Somebody".into())],
        }
    }

    #[test]
    fn songs_come_back_exactly_as_they_were() {
        let local = TrackInfo {
            uri: Some("mpd:Folder/a:b.flac".into()),
            id: None,
            is_local: true,
            is_playable: true,
            ..Default::default()
        };
        let odd = TrackInfo {
            id: Some("different".into()),
            ..track(3)
        };
        let tracks = [track(1), track(2), local, odd];
        let mut songs = Songs::default();
        songs.remember(&tracks);
        songs.remember(&[TrackInfo::default()]);
        assert_eq!(songs.len(), tracks.len());
        for track in &tracks {
            assert_eq!(
                songs.get(track.uri.as_deref().unwrap()).as_ref(),
                Some(track)
            );
        }
        assert_eq!(songs.get("spotify:track:unknown"), None);
    }

    #[test]
    fn songs_of_an_album_share_its_details() {
        let tracks: Vec<_> = (0..50).map(track).collect();
        let mut songs = Songs::default();
        for track in &tracks {
            songs.remember(std::slice::from_ref(track));
        }
        assert_eq!((songs.albums.len(), songs.credits.len()), (1, 1));
        assert_eq!(songs.artists().count(), 2);
    }

    #[test]
    fn every_changed_detail_replaces_the_song() {
        let changes: [fn(&mut TrackInfo); 18] = [
            |t| t.id = None,
            |t| t.name.push('!'),
            |t| t.duration_ms += 1,
            |t| t.artists.truncate(1),
            |t| t.artist_refs[1].id = Some("two".into()),
            |t| t.album.push('!'),
            |t| t.album_id = None,
            |t| t.album_artists.clear(),
            |t| t.genres.clear(),
            |t| t.release_date = None,
            |t| t.added_at = None,
            |t| t.track_number += 1,
            |t| t.disc_number += 1,
            |t| t.image_url = None,
            |t| t.explicit ^= true,
            |t| t.is_local ^= true,
            |t| t.is_playable ^= true,
            |t| t.tags.clear(),
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut songs = Songs::default();
            let mut track = track(1);
            songs.remember(std::slice::from_ref(&track));
            change(&mut track);
            songs.remember(std::slice::from_ref(&track));
            assert_eq!(
                songs.get("spotify:track:song1"),
                Some(track),
                "change {index} was lost"
            );
        }
    }
}
