//! The releases of artists who are not in the library, reached through a song.
use super::{Catalog, TrackInfo, check_id, path_label};
use crate::{
    model::ArtistRef,
    spotify::reads::{AlbumById, ArtistAlbums},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub const PREFIX: &str = "rspc://catalog/";

fn find_credit(credits: &[ArtistRef], name: &str) -> Option<String> {
    let mut credits = credits.iter();
    let credit = credits.find(|credit| credit.name.eq_ignore_ascii_case(name))?;
    credit.id.clone()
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

    /// Returns directories and songs. Nothing here becomes part of the library.
    pub async fn browse_catalog(
        self: &Arc<Self>,
        path: &str,
    ) -> Result<(Vec<String>, Vec<TrackInfo>)> {
        let path = path.strip_prefix(PREFIX).context("unknown folder")?;
        let parts: Vec<_> = path.splitn(3, '/').collect();
        match parts.as_slice() {
            ["album", track] => {
                let track = self.song_with_credits(track).await?;
                let id = track.album_id.context("this song has no album")?;
                Ok((Vec::new(), self.album_tracks(&id).await?))
            }
            ["release", id, ..] => {
                check_id(id)?;
                Ok((Vec::new(), self.album_tracks(id).await?))
            }
            ["artist", track, name] => Ok((self.releases(track, name).await?, Vec::new())),
            _ => bail!("unknown folder"),
        }
    }

    /// Directories for the releases of an artist, who is credited on this song.
    async fn releases(self: &Arc<Self>, track: &str, encoded_name: &str) -> Result<Vec<String>> {
        let name = super::selection::decoded(encoded_name).context("unknown folder")?;
        let track = self.song_with_credits(track).await?;
        let id = match (find_credit(&track.artist_refs, &name), track.album_id) {
            (Some(id), _) => Some(id),
            (None, Some(album)) => {
                let album = self.read(&AlbumById(album)).await?;
                find_credit(&album.artists, &name)
            }
            (None, None) => None,
        };
        let id = id.context("this song does not name that artist")?;
        let mut albums = self.all(ArtistAlbums(id)).await?;
        let mut seen = HashSet::new();
        albums.retain(|album| seen.insert(album.id.clone()));
        let mut names = HashMap::<String, usize>::new();
        let mut directories = Vec::new();
        for album in &albums {
            let (date, group) = (&album.release_date, album.group.label());
            let label = format!("{date} {} [{group}]", album.name);
            let mut label = path_label(label.trim());
            let count = names.entry(label.clone()).or_default();
            *count += 1;
            if *count > 1 {
                label.push_str(&format!(" ({count})"));
            }
            directories.push(format!("{PREFIX}release/{}/{label}", album.id));
        }
        self.know_albums(albums).await;
        Ok(directories)
    }
}
