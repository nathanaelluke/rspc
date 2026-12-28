//! URI and virtual-path track resolution.
use super::{Catalog, Folder, TrackInfo, check_id};
use crate::spotify::reads::Tracks;
use anyhow::{Context, Result, bail, ensure};
use std::sync::Arc;

fn is_local(uri: &str) -> bool {
    let schemes = ["mpd:", "file://", "http://", "https://"];
    schemes.iter().any(|scheme| uri.starts_with(scheme)) || uri.starts_with('/')
}

impl Catalog {
    pub async fn resolve(self: &Arc<Self>, uri: &str) -> Result<Vec<TrackInfo>> {
        match Folder::parse(uri)? {
            Some(Folder::Top) => return self.liked().await,
            Some(Folder::LocalFiles("")) => return Ok(self.local.all().await?.as_ref().clone()),
            Some(Folder::LocalFiles(path)) => {
                let below = self.local.browse(path, true).await?;
                return Ok(self.remember(below.songs).await);
            }
            Some(folder) => {
                ensure!(
                    folder.kind_of_folders().is_none(),
                    "{uri} only contains other folders"
                );
                return Ok(Box::pin(self.open(&folder)).await?.songs);
            }
            None => {}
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

    /// Every song in a folder and in the folders below it.
    pub async fn resolve_recursively(self: &Arc<Self>, path: &str) -> Result<Vec<TrackInfo>> {
        match Folder::parse(path)? {
            Some(Folder::Top) => self.library_tracks().await,
            // One request for all songs is much faster than one for each album.
            Some(Folder::Albums) => self.album_library().await,
            Some(folder) if folder.kind_of_folders().is_some() => {
                let mut songs = Vec::new();
                for path in Box::pin(self.open(&folder)).await?.directories {
                    songs.extend(Box::pin(self.resolve_recursively(&path)).await?);
                }
                Ok(songs)
            }
            _ => self.resolve(path).await,
        }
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
