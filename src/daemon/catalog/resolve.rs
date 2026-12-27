//! Turning URIs and paths of the browser into songs.
use super::{Catalog, TrackInfo, check_id, selection};
use crate::{daemon::local, spotify::reads::Tracks};
use anyhow::{Context, Result, bail};
use std::sync::Arc;

fn is_local(uri: &str) -> bool {
    let schemes = ["mpd:", "file://", "http://", "https://"];
    schemes.iter().any(|scheme| uri.starts_with(scheme)) || uri.starts_with('/')
}

impl Catalog {
    pub async fn resolve(self: &Arc<Self>, uri: &str) -> Result<Vec<TrackInfo>> {
        if let Some((kind, name)) = selection::library_target(uri)? {
            return self.find_tag(kind, &name).await;
        }
        match uri {
            "" | "/" | "Liked Songs" => return self.liked().await,
            "Recently Played" => return Ok(self.recent().await),
            local::ROOT => return Ok(self.local.all().await?.as_ref().clone()),
            _ => {}
        }
        if uri.starts_with("rspc://artist-album/") {
            return self.artist_album_tracks(uri).await;
        }
        if uri.starts_with("People/playlist/") {
            return Ok(self.browse_people(uri).await?.1);
        }
        if let Some(path) = uri.strip_prefix("Local Files/") {
            return Ok(self
                .remember(self.local.browse(path, true).await?.tracks)
                .await);
        }
        if uri.starts_with(local::PLAYLISTS) {
            return self.playlist_tracks(uri).await;
        }
        if let Some(name) = uri.strip_prefix("Playlists/") {
            return self.playlist_tracks(name).await;
        }
        if let Some(name) = uri.strip_prefix("Albums/") {
            return self.find_tag("Album", name).await;
        }
        if let Some(name) = uri.strip_prefix("Artists/") {
            return self.find_tag("Artist", name).await;
        }
        if let Some(id) = uri.strip_prefix("spotify:album:") {
            return self.album_tracks(id).await;
        }
        if is_local(uri) {
            let known = self.tracks.lock().await.get(uri);
            return match known {
                Some(track) => Ok(vec![track]),
                None => Ok(self.remember(self.local.resolve(uri).await?).await),
            };
        }
        if uri.starts_with("spotify:track:") {
            return Ok(vec![self.song(uri).await?.context("track not found")?]);
        }
        bail!("rspc cannot open {uri}")
    }

    /// The song with this Spotify URI. Other URIs have none.
    pub(super) async fn song(self: &Arc<Self>, uri: &str) -> Result<Option<TrackInfo>> {
        if let Some(track) = self.tracks.lock().await.get(uri) {
            return Ok(Some(track));
        }
        match uri.strip_prefix("spotify:track:") {
            Some(id) => self.request_song(id).await.map(Some),
            None => Ok(None),
        }
    }
    pub(super) async fn request_song(self: &Arc<Self>, id: &str) -> Result<TrackInfo> {
        check_id(id)?;
        let found = self.read(&Tracks(vec![id.to_owned()])).await?;
        let track = found.into_iter().next().context("track not found")?;
        self.remember(vec![track.clone()]).await;
        Ok(track)
    }
}
