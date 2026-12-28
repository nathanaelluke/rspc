//! The releases of artists who are not in the library, reached through a song.
use super::{Catalog, TrackInfo, check_id};
use crate::{
    model::ArtistRef,
    spotify::{
        reads::{AlbumById, ArtistAlbums},
        records::Album,
    },
};
use anyhow::{Context, Result};
use std::{collections::HashSet, sync::Arc};

fn find_credit(credits: &[ArtistRef], name: &str) -> Option<String> {
    credits.iter().find_map(|credit| {
        credit
            .name
            .eq_ignore_ascii_case(name)
            .then(|| credit.id.clone())
            .flatten()
    })
}

/// A release in the list of an artist's releases.
pub(super) fn label(album: &Album) -> String {
    let (date, group) = (&album.release_date, album.group.label());
    let label = format!("{date} {} [{group}]", album.name);
    label.trim().to_owned()
}

impl Catalog {
    /// A song with the IDs of its album and artists, which songs from an older
    /// queue can lack.
    async fn song_with_credits(self: &Arc<Self>, id: &str) -> Result<TrackInfo> {
        check_id(id)?;
        let track = self.song(&format!("spotify:track:{id}")).await?;
        let track = track.context("track not found")?;
        let credited = track.artist_refs.iter().any(|artist| artist.id.is_some());
        if track.album_id.is_some() && credited {
            return Ok(track);
        }
        self.request_song(id).await
    }
    pub(super) async fn album_of_song(self: &Arc<Self>, song: &str) -> Result<Vec<TrackInfo>> {
        let track = self.song_with_credits(song).await?;
        let id = track.album_id.context("this song has no album")?;
        self.album_tracks(&id).await
    }
    /// Everything by an artist who is credited on this song.
    pub(super) async fn releases_of(
        self: &Arc<Self>,
        song: &str,
        name: &str,
    ) -> Result<Vec<Album>> {
        let track = self.song_with_credits(song).await?;
        let id = match (find_credit(&track.artist_refs, name), track.album_id) {
            (Some(id), _) => Some(id),
            (None, Some(album)) => {
                let album = self.read(&AlbumById(album)).await?;
                find_credit(&album.artists, name)
            }
            (None, None) => None,
        };
        let id = id.context("this song does not name that artist")?;
        let mut albums = self.all(ArtistAlbums(id)).await?;
        let mut seen = HashSet::new();
        albums.retain(|album| seen.insert(album.id.clone()));
        Ok(albums)
    }
}
