//! Playlists in MPD, which can only contain its own files.
use super::{Library, PLAYLISTS, quote, wire::songs};
use crate::{daemon::catalog::PlaylistEdit, model::TrackInfo};
use anyhow::{Result, ensure};
use std::ops::Range;

/// How a playlist names a song, in the canonical `mpd:` form that `listplaylistinfo` returns.
pub(crate) fn canonical_uri(uri: &str) -> Result<String> {
    ensure!(
        !uri.starts_with("spotify:"),
        "local playlists cannot contain songs from Spotify"
    );
    let file = uri.strip_prefix("mpd:").unwrap_or(uri);
    let file = file.strip_prefix("file://").unwrap_or(file);
    Ok(format!("mpd:{file}"))
}

/// How a playlist names a song in an MPD `playlistadd` command.
fn quoted_file(uri: &str) -> Result<String> {
    let canonical = canonical_uri(uri)?;
    let file = canonical.strip_prefix("mpd:").unwrap_or(&canonical);
    let scheme = if file.starts_with('/') { "file://" } else { "" };
    quote(&format!("{scheme}{file}"))
}
/// Older servers only know single positions here.
fn positions(songs: &Range<usize>) -> String {
    match (songs.start, songs.end) {
        (start, usize::MAX) => format!("{start}:"),
        (start, end) if end == start + 1 => start.to_string(),
        (start, end) => format!("{start}:{end}"),
    }
}

impl Library {
    pub async fn playlists(&self) -> Result<Vec<String>> {
        let reply = self.read("listplaylists").await?.text;
        let names = reply
            .lines()
            .filter_map(|line| line.strip_prefix("playlist: "));
        Ok(names.map(|name| format!("{PLAYLISTS}{name}")).collect())
    }
    pub async fn playlist(&self, name: &str) -> Result<Vec<TrackInfo>> {
        let reply = self
            .read(&format!("listplaylistinfo {}", quote(name)?))
            .await?;
        Ok(songs(&reply.text))
    }

    pub async fn edit_playlist(&self, name: &str, edit: PlaylistEdit) -> Result<()> {
        let name = quote(name)?;
        let command = match edit {
            PlaylistEdit::Add(uris) => {
                let add = |uri: &String| Ok(format!("playlistadd {name} {}", quoted_file(uri)?));
                let commands = uris.iter().map(add).collect::<Result<Vec<_>>>()?;
                return self.write(&commands).await;
            }
            PlaylistEdit::Remove(songs) => format!("playlistdelete {name} {}", positions(&songs)),
            PlaylistEdit::Move { songs, to } => {
                format!("playlistmove {name} {} {to}", positions(&songs))
            }
            PlaylistEdit::Rename(new) => {
                let new = new.strip_prefix(PLAYLISTS).unwrap_or(&new);
                format!("rename {name} {}", quote(new)?)
            }
            PlaylistEdit::Delete => format!("rm {name}"),
        };
        self.write(&[command]).await
    }

    pub async fn create_playlist(&self, name: &str, uris: &[String]) -> Result<()> {
        ensure!(!uris.is_empty(), "cannot save an empty local playlist");
        let quoted = quote(name)?;
        let add = |uri: &String| Ok(format!("playlistadd {quoted} {}", quoted_file(uri)?));
        let commands = uris.iter().map(add).collect::<Result<Vec<_>>>()?;
        let path = format!("{PLAYLISTS}{name}");
        ensure!(
            !self.playlists().await?.contains(&path),
            "playlist already exists"
        );
        self.write(&commands).await
    }
}
