//! All songs of an artist.
use super::{
    Catalog, TrackInfo,
    views::{Gate, Prepared},
};
use crate::spotify::reads::ArtistAlbums;
use anyhow::Result;
use std::sync::{Arc, atomic::Ordering};

pub(super) struct ArtistTracks {
    /// The artist's ID.
    pub(super) id: String,
    tracks: Arc<Vec<TrackInfo>>,
}

impl Catalog {
    /// Find an artist by name, first among those that the user follows.
    pub(super) async fn artist_id(self: &Arc<Self>, name: &str) -> Result<Option<String>> {
        let artists = self.artists().await?;
        if let Some(artist) = artists.into_iter().find(|artist| artist.name == name) {
            return Ok(Some(artist.id));
        }
        let tracks = self.tracks.lock().await;
        let credited = tracks.artists().find(|artist| artist.name == name);
        Ok(credited.and_then(|artist| artist.id.clone()))
    }

    pub(super) async fn cached_artist_tracks(&self, name: &str) -> Option<Arc<Vec<TrackInfo>>> {
        let mut views = self.views.artists.lock().await;
        let view = views.get(&name.to_owned()).filter(|view| view.is_fresh())?;
        Some(Arc::clone(&view.value.tracks))
    }

    /// The songs on one release. Loading everything by the artist can take many
    /// more requests.
    pub(super) async fn artist_release_tracks(
        self: &Arc<Self>,
        name: &str,
        album: &str,
    ) -> Result<Vec<TrackInfo>> {
        if let Some(tracks) = self.cached_artist_tracks(name).await {
            return Ok(tracks.as_ref().clone());
        }
        let Some(id) = self.artist_id(name).await? else {
            return Ok(Vec::new());
        };
        let mut releases = self.all(ArtistAlbums(id)).await?;
        releases.retain(|release| release.name == album);
        self.songs_on(releases).await
    }

    pub(super) async fn artist_tracks(self: &Arc<Self>, name: &str) -> Result<Arc<Vec<TrackInfo>>> {
        if let Some(tracks) = self.cached_artist_tracks(name).await {
            return Ok(tracks);
        }
        let gate = self.gates.get(Gate::ArtistTracks(name.into())).await;
        let _guard = gate.lock().await;
        if let Some(tracks) = self.cached_artist_tracks(name).await {
            return Ok(tracks);
        }
        let version = self.views.artists_version.load(Ordering::Relaxed);
        let Some(id) = self.artist_id(name).await? else {
            return Ok(Arc::new(Vec::new()));
        };
        let releases = self.all(ArtistAlbums(id.clone())).await?;
        let tracks = Arc::new(self.songs_on(releases).await?);
        let mut views = self.views.artists.lock().await;
        if version == self.views.artists_version.load(Ordering::Relaxed) {
            let count = tracks.len();
            let tracks = Arc::clone(&tracks);
            views.insert(
                name.into(),
                Prepared::new(ArtistTracks { id, tracks }),
                count,
            );
        }
        Ok(tracks)
    }
}
