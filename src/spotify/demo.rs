//! A small account that only exists in memory, for `rspc --demo`.
use super::{
    CollectionEdit, PlaylistChange,
    reads::SongList,
    records::{Album, Playlist, Profile},
};
use crate::model::{ArtistRef, TrackInfo};
use anyhow::{Context, Result, bail, ensure};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};

const USER: &str = "demo-user";
const ALBUM: &str = "demoalbum";
const ARTIST: &str = "demoartist";

pub struct Demo {
    state: Mutex<State>,
}
struct State {
    playlists: Vec<(Playlist, Vec<TrackInfo>)>,
    /// How many playlists were ever made, which keeps their IDs unique.
    created: usize,
    liked: Vec<TrackInfo>,
    albums: Vec<Album>,
    artists: Vec<Profile>,
    /// Every song of the catalog by its URI, such as those of an old queue.
    known: HashMap<String, TrackInfo>,
}

pub fn tracks() -> Vec<TrackInfo> {
    let artist = ArtistRef {
        id: Some(ARTIST.into()),
        name: artist().name,
    };
    ["Morning Light", "Second Window", "After Hours"]
        .into_iter()
        .zip(1_u32..)
        .map(|(name, number)| {
            let days = i64::from(number - 1);
            TrackInfo {
                uri: Some(format!("spotify:track:demo{number}")),
                id: Some(format!("demo{number}")),
                name: name.into(),
                duration_ms: 150_000 + u64::from(number) * 30_000,
                artists: vec![artist.name.clone()],
                artist_refs: vec![artist.clone()],
                album: "Example Sessions".into(),
                album_id: Some(ALBUM.into()),
                release_date: Some("2026-01-01".into()),
                added_at: chrono::DateTime::from_timestamp(1_767_225_600 + days * 86_400, 0),
                track_number: number,
                ..TrackInfo::default()
            }
        })
        .collect()
}
fn album_from(tracks: &[TrackInfo]) -> Album {
    Album {
        id: ALBUM.into(),
        name: "Example Sessions".into(),
        artists: tracks[0].artist_refs.clone(),
        release_date: "2026-01-01".into(),
        track_uris: tracks
            .iter()
            .filter_map(|track| track.uri.clone())
            .collect(),
        ..Album::default()
    }
}
fn album() -> Album {
    album_from(&tracks())
}
fn artist() -> Profile {
    Profile {
        id: ARTIST.into(),
        name: "The Example Ensemble".into(),
    }
}
fn playlist(number: usize, name: &str) -> Playlist {
    Playlist {
        id: format!("demo{number}"),
        name: name.into(),
        owner: USER.into(),
        ..Playlist::default()
    }
}

impl Default for Demo {
    fn default() -> Self {
        let base = tracks();
        let album = album_from(&base);
        Self {
            state: Mutex::new(State {
                playlists: vec![(playlist(1, "Demo Mix"), base.clone())],
                created: 1,
                liked: base.clone(),
                albums: vec![album],
                artists: vec![artist()],
                known: base
                    .into_iter()
                    .filter_map(|track| Some((track.uri.clone()?, track)))
                    .collect(),
            }),
        }
    }
}

/// The songs with these URIs, as they are after adding them to a list.
fn added_now(known: &HashMap<String, TrackInfo>, uris: &[String]) -> Result<Vec<TrackInfo>> {
    let add = |uri: &String| {
        let mut track = known.get(uri).context("track not found")?.clone();
        track.added_at = Some(chrono::Utc::now());
        Ok(track)
    };
    uris.iter().map(add).collect()
}

impl Demo {
    pub(super) fn introduce(&self, tracks: &[TrackInfo]) {
        let known = &mut self.state.lock().known;
        for track in tracks {
            if let Some(uri) = &track.uri {
                known.insert(uri.clone(), track.clone());
            }
        }
    }
    pub(super) fn songs(&self, list: &SongList) -> Result<Vec<TrackInfo>> {
        let state = self.state.lock();
        match list {
            SongList::Liked => Ok(state.liked.clone()),
            SongList::Playlist(id) => state
                .playlists
                .iter()
                .find(|(playlist, _)| playlist.id == *id)
                .map(|(_, songs)| songs.clone())
                .context("playlist not found"),
        }
    }
    pub(super) fn playlists(&self) -> Vec<Playlist> {
        let state = self.state.lock();
        state
            .playlists
            .iter()
            .map(|(list, _)| list.clone())
            .collect()
    }
    pub(super) fn saved_albums(&self) -> Vec<Album> {
        self.state.lock().albums.clone()
    }
    pub(super) fn followed_artists(&self) -> Vec<Profile> {
        self.state.lock().artists.clone()
    }
    pub(super) fn artist_albums(&self, id: &str) -> Vec<Album> {
        if id == ARTIST {
            vec![album()]
        } else {
            Vec::new()
        }
    }
    pub(super) fn album(&self, id: &str) -> Result<Album> {
        ensure!(id == ALBUM, "album not found");
        Ok(album())
    }
    pub(super) fn all_tracks(&self) -> Vec<TrackInfo> {
        tracks()
    }
    /// The songs with these IDs. Unknown ones are left out.
    pub(super) fn tracks(&self, ids: &[String]) -> Vec<TrackInfo> {
        let known = &self.state.lock().known;
        ids.iter()
            .filter_map(|id| known.get(&format!("spotify:track:{id}")).cloned())
            .collect()
    }
    pub(super) fn people(&self) -> Vec<Profile> {
        vec![Profile {
            id: USER.into(),
            name: "Example Curator".into(),
        }]
    }

    /// Returns how many songs were added and removed.
    pub(super) fn edit_liked(
        &self,
        uris: &[String],
        edit: CollectionEdit,
    ) -> Result<(usize, usize)> {
        let mut state = self.state.lock();
        let mut seen = HashSet::new();
        let (old, new): (Vec<_>, Vec<_>) = uris
            .iter()
            .filter(|uri| seen.insert(*uri))
            .cloned()
            .partition(|uri| {
                state
                    .liked
                    .iter()
                    .any(|track| track.uri.as_ref() == Some(uri))
            });
        let added = if edit == CollectionEdit::Remove {
            Vec::new()
        } else {
            added_now(&state.known, &new)?
        };
        let liked = &mut state.liked;
        let before = liked.len();
        if edit != CollectionEdit::Add {
            liked.retain(|track| track.uri.as_ref().is_none_or(|uri| !old.contains(uri)));
        }
        let result = (added.len(), before - liked.len());
        liked.splice(0..0, added);
        Ok(result)
    }
    /// Returns how many entries changed.
    pub(super) fn update_saved(&self, uri: &str, edit: CollectionEdit) -> Result<usize> {
        fn update<T>(saved: &mut Vec<T>, item: T, edit: CollectionEdit) -> usize {
            // There is only one album and one artist.
            let remove = match edit {
                CollectionEdit::Add => false,
                CollectionEdit::Remove => true,
                CollectionEdit::Toggle => !saved.is_empty(),
            };
            if saved.is_empty() == remove {
                return 0;
            }
            saved.clear();
            if !remove {
                saved.push(item);
            }
            1
        }
        let mut state = self.state.lock();
        match uri.rsplit_once(':') {
            Some(("spotify:album", ALBUM)) => Ok(update(&mut state.albums, album(), edit)),
            Some(("spotify:artist", ARTIST)) => Ok(update(&mut state.artists, artist(), edit)),
            _ => bail!("album or artist not found"),
        }
    }
    pub(super) fn create_playlist(&self, name: &str, uris: &[String]) -> Result<()> {
        let mut state = self.state.lock();
        let songs = added_now(&state.known, uris)?;
        state.created += 1;
        let playlist = playlist(state.created, name);
        state.playlists.push((playlist, songs));
        Ok(())
    }
    pub(super) fn remove_playlist(&self, id: &str) {
        let playlists = &mut self.state.lock().playlists;
        playlists.retain(|(playlist, _)| playlist.id != id);
    }
    pub(super) fn edit_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        let State {
            playlists, known, ..
        } = &mut *self.state.lock();
        let (playlist, songs) = playlists
            .iter_mut()
            .find(|(playlist, _)| playlist.id == id)
            .context("playlist not found")?;
        match change {
            PlaylistChange::Add { uris, position } => {
                let at = position.unwrap_or(songs.len());
                ensure!(at <= songs.len(), "playlist position out of range");
                songs.splice(at..at, added_now(known, &uris)?);
            }
            PlaylistChange::Replace { uris } => *songs = added_now(known, &uris)?,
            PlaylistChange::Remove { entries } => {
                let mut seen = std::collections::HashSet::new();
                let mut positions = Vec::with_capacity(entries.len());
                for (pos, uri) in entries {
                    ensure!(pos < songs.len(), "playlist position out of range");
                    ensure!(seen.insert(pos), "duplicate playlist position");
                    ensure!(
                        songs[pos].uri.as_deref() == Some(uri.as_str()),
                        "playlist changed before edit"
                    );
                    positions.push(pos);
                }
                positions.sort_unstable();
                for position in positions.into_iter().rev() {
                    songs.remove(position);
                }
            }
            PlaylistChange::Move { entries, to } => {
                let mut seen = std::collections::HashSet::new();
                let mut positions = Vec::with_capacity(entries.len());
                for (pos, uri) in entries {
                    ensure!(pos < songs.len(), "playlist position out of range");
                    ensure!(seen.insert(pos), "duplicate playlist position");
                    ensure!(
                        songs[pos].uri.as_deref() == Some(uri.as_str()),
                        "playlist changed before edit"
                    );
                    positions.push(pos);
                }
                ensure!(
                    to <= songs.len().saturating_sub(positions.len()),
                    "playlist destination out of range"
                );
                positions.sort_unstable();
                let mut moved = Vec::with_capacity(positions.len());
                for position in positions.into_iter().rev() {
                    moved.push(songs.remove(position));
                }
                moved.reverse();
                songs.splice(to..to, moved);
            }
            PlaylistChange::Clear => songs.clear(),
            PlaylistChange::Rename(name) => playlist.name = name,
        }
        Ok(())
    }
}
