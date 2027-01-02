//! Reading and editing playlists, on Spotify and in MPD.
use super::{Catalog, TrackInfo, insert_named};
use crate::{
    daemon::{local, queue::within},
    spotify::{
        PlaylistChange,
        reads::{Resource, SongList},
        records::Playlist,
    },
};
use anyhow::{Context, Result, ensure};
use std::{collections::BTreeMap, ops::Range, sync::Arc};

/// Positions count the songs that rspc shows. An end of `usize::MAX` is the end of
/// the playlist.
#[derive(Clone, Debug)]
pub enum PlaylistEdit {
    /// Add songs to the end.
    Add(Vec<String>),
    Remove(Range<usize>),
    Move {
        songs: Range<usize>,
        to: usize,
    },
    Rename(String),
    Delete,
}

impl Catalog {
    /// The IDs of the user's playlists by the name to show.
    pub(super) async fn playlist_names(self: &Arc<Self>) -> Result<BTreeMap<String, String>> {
        let mut names = BTreeMap::new();
        for playlist in self.all::<Playlist>(&Resource::Playlists).await? {
            let name = playlist.name.replace(['/', '\n', '\r', '\0'], " ");
            insert_named(&mut names, name, playlist.id);
        }
        Ok(names)
    }
    async fn playlist_id(self: &Arc<Self>, name: &str) -> Result<String> {
        let id = self.playlist_names().await?.remove(name);
        id.context("playlist not found")
    }
    /// The names of all playlists, on Spotify and in MPD.
    pub async fn all_playlists(self: &Arc<Self>) -> Result<Vec<String>> {
        let (spotify, local) = tokio::join!(self.playlist_names(), self.local.playlists());
        let mut names: Vec<_> = match spotify {
            Err(error) if local.is_ok() => {
                self.report_partial(&error);
                Vec::new()
            }
            names => names?.into_keys().collect(),
        };
        names.extend(local.unwrap_or_default());
        names.sort();
        Ok(names)
    }
    pub async fn playlist_tracks(self: &Arc<Self>, name: &str) -> Result<Vec<TrackInfo>> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return Ok(self.remember(self.local.playlist(name).await?));
        }
        self.songs(SongList::Playlist(self.playlist_id(name).await?))
            .await
    }
    /// Read the playlist straight from Spotify or MPD, skipping cached tracks.
    pub async fn playlist_tracks_fresh(self: &Arc<Self>, name: &str) -> Result<Vec<TrackInfo>> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return Ok(self.remember(self.local.playlist(name).await?));
        }
        let id = self.playlist_id(name).await?;
        self.store
            .forget(&Resource::Songs(SongList::Playlist(id.clone())));
        self.songs(SongList::Playlist(id)).await
    }

    /// What undoes an edit that is about to be made, and which songs a
    /// removal or move has to find. Nothing brings back a deleted playlist.
    pub async fn inverse(
        self: &Arc<Self>,
        name: &str,
        edit: &PlaylistEdit,
    ) -> Result<Vec<(String, PlaylistEdit, Vec<String>)>> {
        let is_local = name.starts_with(local::PLAYLISTS);
        let songs = match edit {
            PlaylistEdit::Rename(new) => {
                ensure!(!new.is_empty(), "empty playlist name");
                let target = if is_local {
                    let bare = new.strip_prefix(local::PLAYLISTS).unwrap_or(new);
                    format!("{}{bare}", local::PLAYLISTS)
                } else {
                    new.replace(['/', '\n', '\r', '\0'], " ")
                };
                let old = PlaylistEdit::Rename(name.to_owned());
                return Ok(vec![(target, old, Vec::new())]);
            }
            PlaylistEdit::Delete => return Ok(Vec::new()),
            PlaylistEdit::Add(_) if is_local => match self.playlist_tracks(name).await {
                Ok(songs) => songs,
                // Adding to a local playlist in MPD creates it if it does not exist yet.
                Err(error) => {
                    let exists = self
                        .local
                        .playlists()
                        .await
                        .ok()
                        .is_some_and(|list| list.iter().any(|item| item == name));
                    ensure!(!exists, error);
                    Vec::new()
                }
            },
            _ => self.playlist_tracks(name).await?,
        };
        let mut edits = Vec::new();
        let mut expected = Vec::new();
        match edit {
            PlaylistEdit::Add(uris) => {
                if is_local {
                    expected = uris
                        .iter()
                        .map(|uri| local::playlists::canonical_uri(uri))
                        .collect::<Result<Vec<_>>>()?;
                } else {
                    expected.clone_from(uris);
                }
                edits.push(PlaylistEdit::Remove(songs.len()..songs.len() + uris.len()));
            }
            PlaylistEdit::Remove(range) => {
                let range = within(range.clone(), songs.len())?;
                let uris = songs[range.clone()].iter();
                edits.push(PlaylistEdit::Add(
                    uris.filter_map(|song| song.uri.clone()).collect(),
                ));
                let left = songs.len() - range.len();
                if range.start < left {
                    edits.push(PlaylistEdit::Move {
                        songs: left..songs.len(),
                        to: range.start,
                    });
                }
            }
            PlaylistEdit::Move { songs: range, to } => {
                let range = within(range.clone(), songs.len())?;
                ensure!(
                    *to <= songs.len() - range.len(),
                    "there is no such position"
                );
                expected = songs[range.clone()]
                    .iter()
                    .filter_map(|song| song.uri.clone())
                    .collect();
                edits.push(PlaylistEdit::Move {
                    songs: *to..*to + range.len(),
                    to: range.start,
                });
            }
            PlaylistEdit::Rename(_) | PlaylistEdit::Delete => {}
        }
        Ok(edits
            .into_iter()
            .map(|edit| (name.to_owned(), edit, expected.clone()))
            .collect())
    }

    pub async fn edit_playlist(self: &Arc<Self>, name: &str, edit: PlaylistEdit) -> Result<()> {
        if let PlaylistEdit::Rename(new) = &edit {
            ensure!(!new.is_empty(), "empty playlist name");
        }
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return self.local.edit_playlist(name, edit).await;
        }
        let id = self.playlist_id(name).await?;
        let change = match edit {
            PlaylistEdit::Add(uris) => {
                ensure!(
                    uris.iter().all(|uri| uri.starts_with("spotify:track:")),
                    "Spotify playlists can only contain songs from Spotify"
                );
                PlaylistChange::Add(uris)
            }
            PlaylistEdit::Remove(songs) => {
                let mut rows = self.rows(&id).await?;
                let songs = within(songs, rows.len())?;
                PlaylistChange::Remove(rows.drain(songs).collect())
            }
            PlaylistEdit::Move { songs, to } => {
                let mut rows = self.rows(&id).await?;
                let songs = within(songs, rows.len())?;
                ensure!(to <= rows.len() - songs.len(), "there is no such position");
                let end = rows.last().map_or(0, |(position, _)| position + 1);
                let moved: Vec<_> = rows.drain(songs).collect();
                // Spotify counts the position after taking the songs out.
                let to = rows.get(to).map_or(end, |(position, _)| *position);
                let before = moved.iter().filter(|(position, _)| *position < to);
                PlaylistChange::Move {
                    to: to - before.count(),
                    entries: moved,
                }
            }
            PlaylistEdit::Rename(new) => {
                let names = self.playlist_names().await?;
                ensure!(!names.contains_key(&new), "playlist already exists");
                PlaylistChange::Rename(new)
            }
            PlaylistEdit::Delete => {
                let result = self.account.remove_playlist(&id).await;
                return self.playlist_edited(id, result);
            }
        };
        let result = self.account.edit_playlist(&id, change).await;
        self.playlist_edited(id, result)
    }
    /// The songs that rspc shows, with their positions in Spotify's list, which
    /// also counts rows that are not shown.
    pub(super) async fn rows(self: &Arc<Self>, id: &str) -> Result<Vec<(usize, String)>> {
        let list = Resource::Songs(SongList::Playlist(id.to_owned()));
        let songs: Vec<Option<TrackInfo>> = self.all(&list).await?;
        let songs = songs.into_iter().enumerate();
        Ok(songs
            .filter_map(|(position, song)| Some((position, song?.uri?)))
            .collect())
    }
    fn playlist_edited(&self, id: String, result: Result<()>) -> Result<()> {
        let result = self.edited(&Resource::Songs(SongList::Playlist(id)), result);
        self.edited(&Resource::Playlists, result)
    }

    pub async fn create_playlist(
        self: &Arc<Self>,
        name: &str,
        songs: Vec<TrackInfo>,
    ) -> Result<()> {
        ensure!(!name.is_empty(), "empty playlist name");
        let uris = songs
            .into_iter()
            .map(|song| song.uri.context("this song cannot be played"));
        let uris = uris.collect::<Result<Vec<_>>>()?;
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return self.local.create_playlist(name, &uris).await;
        }
        ensure!(
            uris.iter().all(|uri| uri.starts_with("spotify:track:")),
            "Spotify playlists cannot contain local files; the shared queue is saved automatically"
        );
        let names = self.playlist_names().await?;
        ensure!(!names.contains_key(name), "playlist already exists");
        let result = self.account.create_playlist(name, uris).await;
        self.edited(&Resource::Playlists, result)
    }
}
