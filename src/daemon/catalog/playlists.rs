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
use std::sync::{Arc, atomic::Ordering};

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

impl Catalog {
    /// The IDs of the user's playlists by the name to show.
    pub async fn playlist_names(self: &Arc<Self>) -> Result<Names> {
        if let Some(names) = self.views.playlists().await {
            return Ok(names);
        }
        let version = self.views.lists_version.load(Ordering::Relaxed);
        let mut names = Names::new();
        for playlist in self.all(Playlists).await? {
            let name = playlist.name.replace(['/', '\n', '\r', '\0'], " ");
            insert_named(&mut names, name, playlist.id);
        }
        self.views.keep_playlists(version, &names).await;
        Ok(names)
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
        self.views.forget_playlists().await;
        result.and(refreshed)
    }
    async fn edit_playlist(&self, id: &str, change: PlaylistChange) -> Result<()> {
        let result = self.account.edit_playlist(id, change).await;
        self.playlist_edited(Some(id), result).await
    }
    /// The songs of a playlist with their positions, which count rows that are
    /// not shown.
    pub(super) async fn playlist_positions(
        self: &Arc<Self>,
        name: &str,
    ) -> Result<Vec<(usize, String)>> {
        if name.starts_with(local::PLAYLISTS) {
            return Ok(self
                .playlist_tracks(name)
                .await?
                .into_iter()
                .enumerate()
                .filter_map(|(p, t)| t.uri.map(|u| (p, u)))
                .collect());
        }
        let id = self.playlist_id(name).await?;
        let rows = self
            .all(SongList::Playlist(id))
            .await?
            .into_iter()
            .enumerate();
        Ok(rows
            .filter_map(|(position, song)| Some((position, song?.uri?)))
            .collect())
    }
    pub async fn playlist_add(
        self: &Arc<Self>,
        name: &str,
        uri: &str,
        position: Option<usize>,
    ) -> Result<()> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            let path = local::playlist_uri(uri);
            ensure!(
                !path.starts_with("spotify:"),
                "local playlists cannot contain songs from Spotify"
            );
            let tail = position.map(|p| format!(" {p}")).unwrap_or_default();
            self.local
                .request(&format!(
                    "playlistadd {} {}{tail}",
                    local::quote(name)?,
                    local::quote(&path)?
                ))
                .await?;
            return Ok(());
        }
        ensure!(
            uri.starts_with("spotify:track:"),
            "Spotify playlists can only contain songs from Spotify"
        );
        let id = self.playlist_id(name).await?;
        let position = if let Some(position) = position {
            let positions = self.playlist_positions(name).await?;
            ensure!(
                position <= positions.len(),
                "the playlist has no such position"
            );
            Some(
                positions
                    .get(position)
                    .map_or_else(|| positions.last().map_or(0, |(p, _)| p + 1), |(p, _)| *p),
            )
        } else {
            None
        };
        self.edit_playlist(
            &id,
            PlaylistChange::Add {
                uris: vec![uri.to_owned()],
                position,
            },
        )
        .await
    }
    pub async fn playlist_remove(
        self: &Arc<Self>,
        name: &str,
        start: usize,
        end: usize,
    ) -> Result<()> {
        let positions = self.playlist_positions(name).await?;
        ensure!(
            start <= end && end <= positions.len(),
            "the playlist has no such songs"
        );
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            if start < end {
                self.local
                    .request(&format!(
                        "playlistdelete {} {start}:{end}",
                        local::quote(name)?
                    ))
                    .await?;
            }
            return Ok(());
        }
        let id = self.playlist_id(name).await?;
        self.edit_playlist(
            &id,
            PlaylistChange::Remove {
                entries: positions[start..end].to_vec(),
            },
        )
        .await
    }
    pub async fn playlist_move(
        self: &Arc<Self>,
        name: &str,
        from: usize,
        end: usize,
        to: usize,
    ) -> Result<()> {
        let positions = self.playlist_positions(name).await?;
        ensure!(
            from < end && end <= positions.len() && to <= positions.len(),
            "the playlist has no such position"
        );
        let to = to.min(positions.len() - (end - from));
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            self.local
                .request(&format!(
                    "playlistmove {} {from}:{end} {to}",
                    local::quote(name)?
                ))
                .await?;
            return Ok(());
        }
        let id = self.playlist_id(name).await?;
        let entries = positions[from..end].to_vec();
        let remaining: Vec<_> = positions[..from].iter().chain(&positions[end..]).collect();
        let to = remaining.get(to).map_or_else(
            || positions.last().map_or(0, |(p, _)| p + 1) - entries.len(),
            |(p, _)| p - entries.iter().filter(|(removed, _)| removed < p).count(),
        );
        self.edit_playlist(&id, PlaylistChange::Move { entries, to })
            .await
    }
    pub async fn playlist_clear(self: &Arc<Self>, name: &str) -> Result<()> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            self.local
                .request(&format!("playlistclear {}", local::quote(name)?))
                .await?;
            return Ok(());
        }
        let id = self.playlist_id(name).await?;
        self.edit_playlist(&id, PlaylistChange::Clear).await
    }
    pub async fn playlist_rename(self: &Arc<Self>, name: &str, new: &str) -> Result<()> {
        ensure!(!new.is_empty(), "empty playlist name");
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            let new = new.strip_prefix(local::PLAYLISTS).unwrap_or(new);
            self.local
                .request(&format!(
                    "rename {} {}",
                    local::quote(name)?,
                    local::quote(new)?
                ))
                .await?;
            return Ok(());
        }
        ensure!(
            !self.playlist_names().await?.contains_key(new),
            "playlist already exists"
        );
        let id = self.playlist_id(name).await?;
        self.edit_playlist(&id, PlaylistChange::Rename(new.into()))
            .await
    }
    pub async fn playlist_delete(self: &Arc<Self>, name: &str) -> Result<()> {
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            self.local
                .request(&format!("rm {}", local::quote(name)?))
                .await?;
            return Ok(());
        }
        let id = self.playlist_id(name).await?;
        let result = self.account.remove_playlist(&id).await;
        self.playlist_edited(Some(&id), result).await
    }
    pub async fn playlist_save(
        self: &Arc<Self>,
        name: &str,
        tracks: Vec<TrackInfo>,
        mode: SaveMode,
    ) -> Result<()> {
        ensure!(!name.is_empty(), "empty playlist name");
        if let Some(name) = name.strip_prefix(local::PLAYLISTS) {
            ensure!(!name.is_empty(), "empty playlist name");
            let quoted_name = local::quote(name)?;
            let paths = tracks
                .iter()
                .map(|track| {
                    let uri = track.uri.as_deref().context("this song cannot be played")?;
                    ensure!(
                        uri.starts_with("mpd:"),
                        "local playlists cannot contain songs from Spotify"
                    );
                    let path = local::playlist_uri(uri);
                    ensure!(
                        !path.starts_with("spotify:"),
                        "local playlists cannot contain songs from Spotify"
                    );
                    local::quote(&path)
                })
                .collect::<Result<Vec<_>>>()?;
            let exists = self
                .local
                .playlists()
                .await?
                .iter()
                .any(|n| n.strip_prefix(local::PLAYLISTS) == Some(name));
            if mode == SaveMode::Create {
                ensure!(!exists, "playlist already exists");
                ensure!(!paths.is_empty(), "cannot save an empty local playlist");
            } else {
                ensure!(exists, "playlist not found");
            }
            if mode == SaveMode::Replace {
                if !paths.is_empty() {
                    return self.local.replace_playlist(&quoted_name, paths).await;
                }
                self.local
                    .request(&format!("playlistclear {quoted_name}"))
                    .await?;
            }
            for path in paths {
                self.local
                    .request(&format!("playlistadd {quoted_name} {path}"))
                    .await?;
            }
            return Ok(());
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
        if mode == SaveMode::Append && uris.is_empty() {
            return Ok(());
        }
        let change = if mode == SaveMode::Replace {
            PlaylistChange::Replace { uris }
        } else {
            PlaylistChange::Add {
                uris,
                position: None,
            }
        };
        let result = self.edit_playlist(&id, change).await;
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
