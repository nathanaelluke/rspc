//! Requests for GX: song and artist metadata, and recommendations. Each is one
//! round trip, except for `banned`.
use super::{
    catalog::{extensions, parse},
    client::Client,
    collection,
    protocol::discovery::{RelatedArtists, Reputation, TrackDescriptors},
};
use crate::model::TrackInfo;
use anyhow::Result;
use librespot_metadata::{Album, Artist, Track};
use librespot_protocol::extension_kind::ExtensionKind;
use protobuf::Message;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// The most songs or artists for one request.
pub const BATCH: usize = 100;
const TRACK: ExtensionKind = ExtensionKind::TRACK_V4;
const ALBUM: ExtensionKind = ExtensionKind::ALBUM_V4;
const ARTIST: ExtensionKind = ExtensionKind::ARTIST_V4;
const DESCRIPTORS: ExtensionKind = ExtensionKind::TRACK_DESCRIPTOR;
const RELATED: ExtensionKind = ExtensionKind::RELATED_CREATORS_SECTION;
const REPUTATION: ExtensionKind = ExtensionKind::ON_PLATFORM_REPUTATION_TRAIT;

/// A song with its genres and popularity.
pub struct Facts {
    pub song: TrackInfo,
    /// Total plays. Spotify reports 0 below 1,000.
    pub plays: Option<u64>,
    /// Genres and moods with their weights, strongest first.
    pub tags: Vec<(String, f32)>,
}

/// What Spotify knows about an artist. Only what was asked for is set.
#[derive(Default)]
pub struct ArtistFacts {
    pub name: String,
    pub top_tracks: Vec<String>,
    pub albums: Vec<String>,
    pub related: Vec<String>,
    pub monthly_listeners: Option<u64>,
}

/// Songs that no longer exist are missing from the result.
pub async fn facts(client: Arc<Client>, uris: Vec<String>) -> Result<HashMap<String, Facts>> {
    let mut songs = HashMap::new();
    let mut tags = HashMap::new();
    let mut plays = HashMap::new();
    for (kind, uri, data) in extensions(&client, &uris, &[TRACK, DESCRIPTORS, REPUTATION]).await? {
        match kind {
            TRACK => {
                if let Some(track) = parse::<Track>(&uri, &data) {
                    songs.insert(uri, TrackInfo::from(&track));
                }
            }
            DESCRIPTORS => {
                if let Ok(found) = TrackDescriptors::parse_from_bytes(&data) {
                    tags.insert(uri, descriptors(found));
                }
            }
            REPUTATION => {
                if let Ok(found) = Reputation::parse_from_bytes(&data)
                    && let Ok(count) = u64::try_from(found.total_plays)
                {
                    plays.insert(uri, count);
                }
            }
            _ => {}
        }
    }
    Ok(songs
        .into_iter()
        .map(|(uri, song)| {
            let facts = Facts {
                song,
                plays: plays.remove(&uri),
                tags: tags.remove(&uri).unwrap_or_default(),
            };
            (uri, facts)
        })
        .collect())
}

/// The total plays of each song.
pub async fn plays(client: Arc<Client>, uris: Vec<String>) -> Result<HashMap<String, u64>> {
    let found = extensions(&client, &uris, &[REPUTATION]).await?.into_iter();
    Ok(found
        .filter_map(|(_, uri, data)| {
            let plays = Reputation::parse_from_bytes(&data).ok()?.total_plays;
            Some((uri, u64::try_from(plays).ok()?))
        })
        .collect())
}

fn descriptors(found: TrackDescriptors) -> Vec<(String, f32)> {
    let mut found: Vec<_> = found
        .descriptors
        .into_iter()
        .filter(|tag| !tag.name.is_empty() && tag.weight.is_finite() && tag.weight > 0.0)
        .map(|tag| (tag.name.to_lowercase(), tag.weight))
        .collect();
    found.sort_by(|a, b| b.1.total_cmp(&a.1));
    found
}

/// The songs, albums and related artists of each artist.
pub async fn neighbors(
    client: Arc<Client>,
    artists: Vec<String>,
) -> Result<HashMap<String, ArtistFacts>> {
    artist_facts(&client, &artists, &[ARTIST, RELATED]).await
}
/// The size and the related artists of each artist.
pub async fn audiences(
    client: Arc<Client>,
    artists: Vec<String>,
) -> Result<HashMap<String, ArtistFacts>> {
    artist_facts(&client, &artists, &[RELATED, REPUTATION]).await
}

async fn artist_facts(
    client: &Client,
    artists: &[String],
    kinds: &[ExtensionKind],
) -> Result<HashMap<String, ArtistFacts>> {
    let mut found: HashMap<String, ArtistFacts> = HashMap::new();
    for (kind, uri, data) in extensions(client, artists, kinds).await? {
        match kind {
            ARTIST => {
                if let Some(artist) = parse::<Artist>(&uri, &data) {
                    let entry = found.entry(uri).or_default();
                    if let Some(top) = artist.top_tracks.first() {
                        entry.top_tracks =
                            top.tracks.iter().filter_map(|t| t.to_uri().ok()).collect();
                    }
                    entry.albums = [&artist.albums, &artist.singles]
                        .into_iter()
                        .flat_map(|groups| groups.iter())
                        .filter_map(|group| group.iter().find_map(|id| id.to_uri().ok()))
                        .collect();
                    entry.name = artist.name;
                }
            }
            RELATED => {
                let list = related(&data);
                if !list.is_empty() {
                    found.entry(uri).or_default().related = list;
                }
            }
            REPUTATION => {
                if let Some(listeners) = monthly_listeners(&data) {
                    found.entry(uri).or_default().monthly_listeners = Some(listeners);
                }
            }
            _ => {}
        }
    }
    Ok(found)
}

fn related(data: &[u8]) -> Vec<String> {
    let found = RelatedArtists::parse_from_bytes(data).unwrap_or_default();
    found
        .items
        .into_iter()
        .flat_map(|item| item.targets)
        .map(|target| target.uri)
        .filter(|uri| uri.starts_with("spotify:artist:"))
        .collect()
}
fn monthly_listeners(data: &[u8]) -> Option<u64> {
    let listeners = Reputation::parse_from_bytes(data).ok()?.monthly_listeners;
    u64::try_from(listeners).ok().filter(|count| *count > 0)
}

/// The songs on each album.
pub async fn album_songs(
    client: Arc<Client>,
    albums: Vec<String>,
) -> Result<HashMap<String, Vec<String>>> {
    Ok(extensions(&client, &albums, &[ALBUM])
        .await?
        .into_iter()
        .filter_map(|(_, uri, data)| {
            let album = parse::<Album>(&uri, &data)?;
            let songs = album.tracks().filter_map(|id| id.to_uri().ok()).collect();
            Some((uri, songs))
        })
        .collect())
}

/// Recommended songs for this group, best first. Also works for little-known
/// songs.
pub async fn more_like(client: Arc<Client>, songs: &[String]) -> Result<Vec<String>> {
    let ids: Vec<_> = songs
        .iter()
        .filter_map(|uri| uri.strip_prefix("spotify:track:"))
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let request = json!({"trackIDs": ids, "trackSkipIDs": ids, "numResults": BATCH});
    let path = "/playlistextender/extendp/";
    let reply = client.read_json(path, Some(&request)).await?;
    Ok(reply["recommendedTracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|song| Some(format!("spotify:track:{}", song["id"].as_str()?)))
        .collect())
}

/// Songs and artists that the user hid on Spotify.
pub async fn banned(client: Arc<Client>) -> Result<Vec<String>> {
    let (songs, artists) = tokio::try_join!(
        collection::members(&client, "ban"),
        collection::members(&client, "artistban")
    )?;
    Ok(songs.into_iter().chain(artists).collect())
}
