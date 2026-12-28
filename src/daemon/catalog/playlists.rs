//! Reading and editing playlists, on Spotify and in MPD.
use super::{Catalog, TrackInfo, insert_named, views::Names};
use crate::{
    daemon::{command_error::CommandError, local},
    spotify::{
        PlaylistChange,
        reads::{Playlists, Resource, SongList},
    },
};
use anyhow::{Context, Result, ensure};
use futures::FutureExt;
use std::{ops::Range, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SaveMode {
    Create,
    Replace,
    Append,
}
impl std::str::FromStr for SaveMode {
    type Err = CommandError;

    fn from_str(mode: &str) -> Result<Self, CommandError> {
        match mode {
            "create" => Ok(Self::Create),
            "replace" => Ok(Self::Replace),
            "append" => Ok(Self::Append),
            _ => Err(CommandError::argument("invalid playlist save mode")),
        }
    }
}

/// A half-open song range whose end defaults to the end of the playlist.
#[derive(Clone, Copy, Debug)]
pub struct PlaylistRange {
    pub start: usize,
    pub end: Option<usize>,
}
impl PlaylistRange {
    pub(crate) fn validate_remove(self, len: usize) -> Result<Range<usize>> {
        let end = self.end.unwrap_or(len);
        ensure!(
            self.start <= end && end <= len,
            "the playlist has no such songs"
        );
        Ok(self.start..end)
    }
    pub(crate) fn validate_move(self, to: usize, len: usize) -> Result<(Range<usize>, usize)> {
        let end = self.end.unwrap_or(len);
        ensure!(
            self.start < end && end <= len && to <= len,
            "the playlist has no such position"
        );
        let range = self.start..end;
        let to = to.min(len - range.len());
        Ok((range, to))
    }
}
impl From<Range<usize>> for PlaylistRange {
    fn from(range: Range<usize>) -> Self {
        Self {
            start: range.start,
            end: Some(range.end),
        }
    }
}

/// Positions count the songs that rspc shows.
#[derive(Clone, Debug)]
pub enum PlaylistEdit {
    Add {
        uri: String,
        /// Behind the last song if there is none.
        position: Option<usize>,
    },
    Remove(PlaylistRange),
    Move {
        songs: PlaylistRange,
        to: usize,
    },
    Clear,
    Rename(String),
    Delete,
}

/// A song that rspc shows.
pub(super) struct Row {
    /// In Spotify's list, which also counts rows that are not shown.
    pub(super) position: usize,
    pub(super) uri: String,
}
fn entries(rows: &[Row]) -> Vec<(usize, String)> {
    let rows = rows.iter();
    rows.map(|row| (row.position, row.uri.clone())).collect()
}
/// Where a song belongs in Spotify's list to follow all of these.
fn end(rows: &[Row]) -> usize {
    rows.last().map_or(0, |row| row.position + 1)
}

impl Catalog {
    /// The IDs of the user's playlists by the name to show.
    pub async fn playlist_names(self: &Arc<Self>) -> Result<Names> {
        let load = async {
            let mut names = Names::new();
            for playlist in self.all(Playlists).await? {
                let name = playlist.name.replace(['/', '\n', '\r', '\0'], " ");
                insert_named(&mut names, name, playlist.id);
            }
            Ok(names)
        };
        self.views.playlists.get_or_prepare(&(), load.boxed()).await
    }
    async fn playlist_id(self: &Arc<Self>, name: &str) -> Result<String> {
        self.playlist_names()
            .await?
            .get(name)
            .cloned()
            .context("playlist not found")
    }
    pub async fn playlist_tracks(self: &Arc<Self>, name: &str) -> Result<Vec<TrackInfo>> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return Ok(self.remember(self.local.playlist(name).await?).await);
        }
        let list = SongList::Playlist(self.playlist_id(name).await?);
        Ok(self.songs(&list).await?.as_ref().clone())
    }

    pub async fn edit_playlist(self: &Arc<Self>, name: &str, edit: PlaylistEdit) -> Result<()> {
        if let PlaylistEdit::Rename(new) = &edit {
            ensure!(!new.is_empty(), "empty playlist name");
        }
        match name.strip_prefix(local::PLAYLISTS) {
            Some(name) => self.local.edit_playlist(name, edit).await,
            None => self.edit_on_spotify(name, edit).await,
        }
    }
    async fn edit_on_spotify(self: &Arc<Self>, name: &str, edit: PlaylistEdit) -> Result<()> {
        let id = self.playlist_id(name).await?;
        let change = match edit {
            PlaylistEdit::Add { uri, position } => {
                ensure!(
                    uri.starts_with("spotify:track:"),
                    "Spotify playlists can only contain songs from Spotify"
                );
                let position = match position {
                    Some(position) => {
                        let rows = self.rows(&id).await?;
                        ensure!(position <= rows.len(), "the playlist has no such position");
                        let row = rows.get(position);
                        Some(row.map_or_else(|| end(&rows), |row| row.position))
                    }
                    None => None,
                };
                PlaylistChange::Add {
                    uris: vec![uri],
                    position,
                }
            }
            PlaylistEdit::Remove(songs) => {
                if songs.end == Some(songs.start) {
                    return Ok(());
                }
                let rows = self.rows(&id).await?;
                let songs = songs.validate_remove(rows.len())?;
                if songs.is_empty() {
                    return Ok(());
                }
                PlaylistChange::Remove {
                    entries: entries(&rows[songs]),
                }
            }
            PlaylistEdit::Move { songs, to } => {
                let mut rows = self.rows(&id).await?;
                let (songs, to) = songs.validate_move(to, rows.len())?;
                let end = end(&rows);
                let moved: Vec<_> = rows.drain(songs).collect();
                let to = match rows.get(to) {
                    // Spotify counts the position after taking the songs out.
                    Some(row) => {
                        let before = moved.iter().filter(|song| song.position < row.position);
                        row.position.saturating_sub(before.count())
                    }
                    None => end.saturating_sub(moved.len()),
                };
                PlaylistChange::Move {
                    entries: entries(&moved),
                    to,
                }
            }
            PlaylistEdit::Clear => PlaylistChange::Clear,
            PlaylistEdit::Rename(new) => {
                let names = self.playlist_names().await?;
                ensure!(!names.contains_key(&new), "playlist already exists");
                PlaylistChange::Rename(new)
            }
            PlaylistEdit::Delete => {
                let result = self.account.remove_playlist(&id).await;
                return self.playlist_edited(Some(&id), result).await;
            }
        };
        self.change_playlist(&id, change).await
    }
    async fn change_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        let result = self.account.edit_playlist(id, change).await;
        self.playlist_edited(Some(id), result).await
    }
    pub(super) async fn rows(self: &Arc<Self>, id: &str) -> Result<Vec<Row>> {
        let list = SongList::Playlist(id.to_owned());
        let songs = self.all(list).await?.into_iter().enumerate();
        let rows = songs.filter_map(|(position, song)| {
            let uri = song?.uri?;
            Some(Row { position, uri })
        });
        Ok(rows.collect())
    }
    /// Load the edited playlists again.
    async fn playlist_edited(&self, id: Option<&str>, result: Result<()>) -> Result<()> {
        let songs = id.map(|id| Resource::Songs(SongList::Playlist(id.to_owned())));
        let mut refreshed = Ok(());
        for resource in songs.iter().chain([&Resource::Playlists]) {
            if result.is_ok() {
                refreshed = refreshed.and(self.forget(resource).await);
            } else {
                self.expire(resource).await;
            }
        }
        result.and(refreshed)
    }

    pub async fn playlist_save(
        self: &Arc<Self>,
        name: &str,
        tracks: Vec<TrackInfo>,
        mode: SaveMode,
    ) -> Result<()> {
        ensure!(!name.is_empty(), "empty playlist name");
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            return self.local.save_playlist(name, &tracks, mode).await;
        }
        let uris = tracks
            .iter()
            .map(|track| track.uri.clone().context("this song cannot be played"))
            .collect::<Result<Vec<_>>>()?;
        ensure!(
            uris.iter().all(|uri| uri.starts_with("spotify:track:")),
            "Spotify playlists cannot contain local files; the shared queue is saved automatically"
        );
        let id = self.playlist_names().await?.get(name).cloned();
        if mode == SaveMode::Create {
            ensure!(id.is_none(), "playlist already exists");
            let result = self.account.create_playlist(name, uris).await;
            return self.playlist_edited(None, result).await;
        }
        let id = id.context("playlist not found")?;
        let change = match mode {
            SaveMode::Replace => PlaylistChange::Replace { uris },
            _ if uris.is_empty() => return Ok(()),
            _ => PlaylistChange::Add {
                uris,
                position: None,
            },
        };
        let result = self.change_playlist(&id, change).await;
        if result.is_err() {
            // Long lists are sent in several requests, some of which may have
            // succeeded.
            let songs = Resource::Songs(SongList::Playlist(id));
            if let Err(error) = self.forget(&songs).await {
                log::warn!("forgetting the old playlist: {error:#}");
            }
        }
        result
    }
}
