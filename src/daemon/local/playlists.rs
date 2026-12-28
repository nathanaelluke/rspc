//! Playlists in MPD, which can only contain its own files.
use super::{Library, PLAYLISTS, playlist_uri, quote, wire::tracks};
use crate::{
    daemon::catalog::{PlaylistEdit, SaveMode},
    model::TrackInfo,
};
use anyhow::{Context, Result, ensure};

/// How `playlistadd` names a song.
fn quoted_file(uri: &str) -> Result<String> {
    ensure!(
        !uri.starts_with("spotify:"),
        "local playlists cannot contain songs from Spotify"
    );
    quote(&playlist_uri(uri))
}

impl Library {
    pub async fn playlists(&self) -> Result<Vec<String>> {
        let reply = self.request("listplaylists").await?;
        Ok(String::from_utf8_lossy(&reply)
            .lines()
            .filter_map(|line| line.strip_prefix("playlist: "))
            .map(|name| format!("{PLAYLISTS}{name}"))
            .collect())
    }
    pub async fn playlist(&self, name: &str) -> Result<Vec<TrackInfo>> {
        let command = format!("listplaylistinfo {}", quote(name)?);
        Ok(tracks(&self.request(&command).await?))
    }
    async fn playlist_len(&self, name: &str) -> Result<usize> {
        let command = format!("listplaylist {}", quote(name)?);
        let reply = self.request(&command).await?;
        Ok(String::from_utf8_lossy(&reply)
            .lines()
            .filter(|line| line.starts_with("file: "))
            .count())
    }

    pub async fn edit_playlist(&self, name: &str, edit: PlaylistEdit) -> Result<()> {
        let playlist = quote(name)?;
        let command = match edit {
            PlaylistEdit::Add { uri, position } => {
                let position = position.map(|position| format!(" {position}"));
                let file = quoted_file(&uri)?;
                format!(
                    "playlistadd {playlist} {file}{}",
                    position.unwrap_or_default()
                )
            }
            PlaylistEdit::Remove(songs) => {
                let len = self.playlist_len(name).await?;
                let songs = songs.validate_remove(len)?;
                if songs.is_empty() {
                    return Ok(());
                }
                format!("playlistdelete {playlist} {}:{}", songs.start, songs.end)
            }
            PlaylistEdit::Move { songs, to } => {
                let len = self.playlist_len(name).await?;
                let (songs, to) = songs.validate_move(to, len)?;
                format!("playlistmove {playlist} {}:{} {to}", songs.start, songs.end)
            }
            PlaylistEdit::Clear => format!("playlistclear {playlist}"),
            PlaylistEdit::Rename(new) => {
                let new = new.strip_prefix(PLAYLISTS).unwrap_or(&new);
                format!("rename {playlist} {}", quote(new)?)
            }
            PlaylistEdit::Delete => format!("rm {playlist}"),
        };
        self.write(&command).await?;
        Ok(())
    }

    pub async fn save_playlist(
        &self,
        name: &str,
        tracks: &[TrackInfo],
        mode: SaveMode,
    ) -> Result<()> {
        ensure!(!name.is_empty(), "empty playlist name");
        let files = tracks
            .iter()
            .map(|track| quoted_file(track.uri.as_deref().context("this song cannot be played")?))
            .collect::<Result<Vec<_>>>()?;
        let known = self.playlists().await?;
        let exists = known
            .iter()
            .any(|known| known.strip_prefix(PLAYLISTS) == Some(name));
        let playlist = quote(name)?;
        match mode {
            SaveMode::Create => {
                ensure!(!exists, "playlist already exists");
                ensure!(!files.is_empty(), "cannot save an empty local playlist");
            }
            SaveMode::Replace | SaveMode::Append => ensure!(exists, "playlist not found"),
        }
        if mode == SaveMode::Replace {
            if files.is_empty() {
                return self.edit_playlist(name, PlaylistEdit::Clear).await;
            }
            return self.replace_playlist(&playlist, files).await;
        }
        match files.as_slice() {
            [] => {}
            [file] => {
                self.write(&format!("playlistadd {playlist} {file}"))
                    .await?;
            }
            files => {
                let commands: Vec<_> = files
                    .iter()
                    .map(|file| format!("playlistadd {playlist} {file}"))
                    .collect();
                self.write_batch(&commands).await?;
            }
        }
        Ok(())
    }
}
