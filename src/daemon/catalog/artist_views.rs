//! All songs of an artist.
use super::{Catalog, TrackInfo};
use crate::spotify::reads::ArtistAlbums;
use anyhow::Result;
use futures::FutureExt;
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct ArtistTracks {
    /// The artist's ID.
    pub(super) id: String,
    pub(super) songs: Arc<Vec<TrackInfo>>,
}

impl Catalog {
    /// Find an artist by name, first among those that the user follows.
    pub(super) async fn artist_id(self: &Arc<Self>, name: &str) -> Result<Option<String>> {
        let artists = self.artists().await?;
        if let Some(artist) = artists.into_iter().find(|artist| artist.name == name) {
            return Ok(Some(artist.id));
        }
        let tracks = self.tracks.lock().await;
        Ok(tracks.artists().find_map(|artist| {
            (artist.name == name)
                .then_some(artist.id.as_ref())
                .flatten()
                .cloned()
        }))
    }

    /// The songs on one release. Loading everything by the artist can take many
    /// more requests.
    pub(super) async fn artist_release_tracks(
        self: &Arc<Self>,
        name: &str,
        album: &str,
    ) -> Result<Vec<TrackInfo>> {
        if let Some(artist) = self.views.artists.fresh(&name.to_owned()).await {
            return Ok(artist
                .songs
                .iter()
                .filter(|track| track.album == album)
                .cloned()
                .collect());
        }
        let Some(id) = self.artist_id(name).await? else {
            return Ok(Vec::new());
        };
        let mut releases = self.all(ArtistAlbums(id)).await?;
        releases.retain(|release| release.name == album);
        self.songs_on(releases).await
    }

    pub(super) async fn artist_tracks(self: &Arc<Self>, name: &str) -> Result<Arc<Vec<TrackInfo>>> {
        let name = name.to_owned();
        if let Some(artist) = self.views.artists.fresh(&name).await {
            return Ok(artist.songs);
        }
        let Some(id) = self.artist_id(&name).await? else {
            return Ok(Default::default());
        };
        let load = async {
            let releases = self.all(ArtistAlbums(id.clone())).await?;
            let songs = Arc::new(self.songs_on(releases).await?);
            Ok(ArtistTracks { id, songs })
        };
        let artist = self
            .views
            .artists
            .get_or_prepare(&name, load.boxed())
            .await?;
        Ok(artist.songs)
    }
}
