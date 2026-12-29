//! Normalized Spotify catalog record types.
use super::reads::PAGE_SIZE;
use crate::model::{ArtistRef, TrackInfo};
use chrono::{DateTime, Utc};
use librespot_core::SpotifyUri;
use librespot_metadata::{
    album::Album as SpotifyAlbum, artist::Artist as SpotifyArtist, track::Track,
};
use serde::{Deserialize, Serialize};

/// One part of a list and the length of the whole list. Songs that Spotify no
/// longer offers can be missing from a page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: usize,
}
impl<T> Page<T> {
    /// The page of a list that starts at `offset`.
    pub fn of(all: &[T], offset: usize) -> Self
    where
        T: Clone,
    {
        Self {
            items: all.iter().skip(offset).take(PAGE_SIZE).cloned().collect(),
            total: all.len(),
        }
    }
    pub fn filter_map<U>(self, change: impl FnMut(T) -> Option<U>) -> Page<U> {
        Page {
            items: self.items.into_iter().filter_map(change).collect(),
            total: self.total,
        }
    }
    /// Combine each item with its counterpart.
    pub fn zip<U, V>(self, others: Vec<U>, mut join: impl FnMut(T, U) -> Option<V>) -> Page<V> {
        let mut others = others.into_iter();
        self.filter_map(|item| join(item, others.next()?))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Album {
    pub id: String,
    pub name: String,
    pub artists: Vec<ArtistRef>,
    pub release_date: String,
    /// Where the artist's page lists it.
    pub group: ReleaseGroup,
    pub track_uris: Vec<String>,
    /// When the user saved it.
    pub added_at: Option<DateTime<Utc>>,
}
impl Album {
    pub fn uri(&self) -> String {
        format!("spotify:album:{}", self.id)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGroup {
    #[default]
    Album,
    Single,
    Compilation,
    AppearsOn,
}
impl ReleaseGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Album => "album",
            Self::Single => "single",
            Self::Compilation => "compilation",
            Self::AppearsOn => "appears_on",
        }
    }
}

/// An artist or a listener.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: String,
    /// The user name of its owner.
    pub owner: String,
    pub collaborative: bool,
}
impl Playlist {
    pub fn uri(&self) -> String {
        format!("spotify:playlist:{}", self.id)
    }
}

/// Search results by category. Categories that were not requested are empty.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SearchResults {
    pub tracks: Vec<TrackInfo>,
    pub albums: Vec<Album>,
    pub artists: Vec<Profile>,
    pub playlists: Vec<Playlist>,
}

fn id(uri: &SpotifyUri) -> Option<String> {
    uri.to_id().ok()
}
fn credits(artists: &[SpotifyArtist]) -> Vec<ArtistRef> {
    let credit = |artist: &SpotifyArtist| ArtistRef {
        id: id(&artist.id),
        name: artist.name.clone(),
    };
    artists.iter().map(credit).collect()
}
/// Spotify's catalog says more about release dates, but rspc only shows years.
fn release_year(album: &SpotifyAlbum) -> Option<String> {
    let year = album.date.year();
    (year > 0).then(|| format!("{year:04}"))
}
fn largest_cover(album: &SpotifyAlbum) -> Option<String> {
    let cover = album.covers.iter().max_by_key(|image| image.width.max(0))?;
    Some(format!("https://i.scdn.co/image/{}", cover.id))
}

impl From<&SpotifyAlbum> for Album {
    fn from(album: &SpotifyAlbum) -> Self {
        Self {
            id: id(&album.id).unwrap_or_default(),
            name: album.name.clone(),
            artists: credits(&album.artists),
            release_date: release_year(album).unwrap_or_default(),
            track_uris: album.tracks().filter_map(|id| id.to_uri().ok()).collect(),
            ..Self::default()
        }
    }
}
impl From<&SpotifyArtist> for Profile {
    fn from(artist: &SpotifyArtist) -> Self {
        Self {
            id: id(&artist.id).unwrap_or_default(),
            name: artist.name.clone(),
        }
    }
}
impl From<&Track> for TrackInfo {
    fn from(track: &Track) -> Self {
        let artist_refs = credits(&track.artists);
        Self {
            uri: Some(track.id.to_string()),
            id: id(&track.id),
            name: track.name.clone(),
            duration_ms: track.duration.max(0) as u64,
            artists: artist_refs
                .iter()
                .map(|artist| artist.name.clone())
                .collect(),
            artist_refs,
            album: track.album.name.clone(),
            album_id: id(&track.album.id),
            album_artists: track
                .album
                .artists
                .iter()
                .map(|artist| artist.name.clone())
                .collect(),
            release_date: release_year(&track.album),
            track_number: track.number.max(0) as u32,
            disc_number: track.disc_number.max(0) as u32,
            image_url: largest_cover(&track.album),
            explicit: track.is_explicit,
            ..Self::default()
        }
    }
}
