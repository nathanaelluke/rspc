//! Requests for Spotify's catalog.
pub(super) mod collection;
pub(crate) mod discovery;
pub(super) mod entities;
pub(super) mod playlists;
pub(super) mod search;
#[cfg(test)]
mod tests;
use super::{
    client::Client,
    records::{Album, Page, ReleaseGroup},
    request::Window,
};
use crate::model::TrackInfo;
use anyhow::Result;
use entities::{many, one};
use librespot_metadata::{Album as SpotifyAlbum, Artist, Track};
use std::collections::HashSet;

pub async fn album(client: &Client, id: &str) -> Result<Album> {
    let album = one::<SpotifyAlbum>(client, &format!("spotify:album:{id}")).await?;
    Ok(album.as_ref().into())
}
pub async fn tracks(client: &Client, uris: &[String]) -> Result<Vec<TrackInfo>> {
    let tracks = many::<Track>(client, uris).await?;
    Ok(tracks
        .iter()
        .flatten()
        .map(|track| track.as_ref().into())
        .collect())
}
pub async fn artist_albums(client: &Client, id: &str, window: Window) -> Result<Page<Album>> {
    let artist = one::<Artist>(client, &format!("spotify:artist:{id}")).await?;
    let mut releases = Vec::new();
    let mut unique = HashSet::new();
    for (group, albums) in [
        (ReleaseGroup::Album, &artist.albums),
        (ReleaseGroup::Single, &artist.singles),
        (ReleaseGroup::Compilation, &artist.compilations),
        (ReleaseGroup::AppearsOn, &artist.appears_on_albums),
    ] {
        for versions in albums.iter() {
            if let Some(uri) = versions.iter().find_map(|id| id.to_uri().ok())
                && unique.insert(uri.clone())
            {
                releases.push((uri, group));
            }
        }
    }
    let selected = window.select(&releases);
    let uris: Vec<_> = selected.iter().map(|(uri, _)| uri.clone()).collect();
    let albums = many::<SpotifyAlbum>(client, &uris).await?;
    let items = selected
        .iter()
        .zip(albums)
        .filter_map(|((_, group), album)| {
            Some(Album {
                group: *group,
                ..album?.as_ref().into()
            })
        });
    Ok(Page {
        items: items.collect(),
        total: releases.len(),
    })
}
