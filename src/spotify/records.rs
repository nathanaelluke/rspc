//! What rspc keeps of Spotify's songs, albums, artists and playlists.
use crate::model::{ArtistRef, TrackInfo};
use chrono::{DateTime, Utc};
use librespot_core::SpotifyUri;
use librespot_metadata::{
    album::Album as SpotifyAlbum, artist::Artist as SpotifyArtist, track::Track,
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;

/// One part of a list and the length of the whole list. Songs that Spotify no
/// longer offers can be missing from a page.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total: usize,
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
fn release_year(album: &SpotifyAlbum) -> String {
    format!("{:04}", album.date.year().max(0))
}
fn largest_cover(album: &SpotifyAlbum) -> Option<String> {
    let cover = album
        .covers
        .iter()
        .min_by_key(|image| Reverse(image.width.max(0)))?;
    Some(format!("https://i.scdn.co/image/{}", cover.id))
}

impl From<&SpotifyAlbum> for Album {
    fn from(album: &SpotifyAlbum) -> Self {
        Self {
            id: id(&album.id).unwrap_or_default(),
            name: album.name.clone(),
            artists: credits(&album.artists),
            release_date: release_year(album),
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
            release_date: Some(release_year(&track.album)),
            track_number: track.number.max(0) as u32,
            disc_number: track.disc_number.max(0) as u32,
            image_url: largest_cover(&track.album),
            explicit: track.is_explicit,
            ..Self::default()
        }
    }
}
