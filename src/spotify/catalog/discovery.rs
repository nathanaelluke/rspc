//! What GX needs to know about songs, and where it finds unheard ones.
use super::super::{
    client::Client,
    protocol::discovery::{RelatedArtists, Reputation, TrackDescriptors},
    request,
};
use super::{collection, records};
use librespot_core::SpotifyUri;
use librespot_metadata::{Album, Artist, Metadata, Track};
use librespot_protocol::{
    extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery},
    extension_kind::ExtensionKind,
};
use protobuf::{EnumOrUnknown, Message};
use serde_json::Value;
use std::collections::HashMap;

/// The most songs or artists for one request.
pub const BATCH: usize = 100;

/// A song with what Spotify knows about its sound.
pub struct Facts {
    /// In the format of `track_from_json`.
    pub song: Value,
    /// How often it was played by everyone, when Spotify says so.
    pub plays: Option<u64>,
    /// Genres and moods with their weights, strongest first.
    pub tags: Vec<(String, f32)>,
}

/// Artists worth trying for someone who likes this one.
#[derive(Default)]
pub struct Neighbors {
    pub top_tracks: Vec<String>,
    pub albums: Vec<String>,
    pub related: Vec<String>,
    pub listeners: Option<u64>,
    pub name: String,
}

/// One reply per URI and requested kind.
async fn extensions(
    client: &Client,
    uris: &[String],
    kinds: &[ExtensionKind],
) -> anyhow::Result<Vec<(ExtensionKind, String, Vec<u8>)>> {
    let mut message = BatchedEntityRequest::new();
    for uri in uris {
        let mut entity = EntityRequest::new();
        entity.entity_uri.clone_from(uri);
        for kind in kinds {
            let mut query = ExtensionQuery::new();
            query.extension_kind = EnumOrUnknown::new(*kind);
            entity.query.push(query);
        }
        message.entity_request.push(entity);
    }
    let reply = request::read(|| client.extended_metadata(&message))
        .await
        .map_err(request::upstream)?;
    Ok(reply
        .extended_metadata
        .into_iter()
        .filter_map(|group| Some((group.extension_kind.enum_value().ok()?, group)))
        .flat_map(|(kind, group)| {
            group.extension_data.into_iter().filter_map(move |entry| {
                let data = entry.extension_data.into_option()?;
                Some((kind, entry.entity_uri, data.value))
            })
        })
        .collect())
}

fn entity<T: Metadata>(uri: &str, data: &[u8]) -> Option<T> {
    let uri = SpotifyUri::from_uri(uri).ok()?;
    T::parse(&T::Message::parse_from_bytes(data).ok()?, &uri).ok()
}

fn count(value: i64) -> Option<u64> {
    u64::try_from(value).ok().filter(|count| *count > 0)
}

/// Songs that no longer exist are missing from the result.
pub async fn facts(client: &Client, uris: &[String]) -> anyhow::Result<HashMap<String, Facts>> {
    let mut songs = HashMap::new();
    let mut tags = HashMap::new();
    let mut plays = HashMap::new();
    for (kind, uri, data) in extensions(
        client,
        uris,
        &[
            ExtensionKind::TRACK_V4,
            ExtensionKind::TRACK_DESCRIPTOR,
            ExtensionKind::ON_PLATFORM_REPUTATION_TRAIT,
        ],
    )
    .await?
    {
        match kind {
            ExtensionKind::TRACK_V4 => {
                if let Some(track) = entity::<Track>(&uri, &data) {
                    songs.insert(uri, records::value(records::Song::from(&track)));
                }
            }
            ExtensionKind::TRACK_DESCRIPTOR => {
                if let Ok(found) = TrackDescriptors::parse_from_bytes(&data) {
                    tags.insert(uri, descriptors(found));
                }
            }
            _ => {
                if let Some(count) = Reputation::parse_from_bytes(&data)
                    .ok()
                    .and_then(|found| count(found.total_plays))
                {
                    plays.insert(uri, count);
                }
            }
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

pub async fn neighbors(
    client: &Client,
    artists: &[String],
) -> anyhow::Result<HashMap<String, Neighbors>> {
    let mut found: HashMap<String, Neighbors> = HashMap::new();
    for (kind, uri, data) in extensions(
        client,
        artists,
        &[
            ExtensionKind::ARTIST_V4,
            ExtensionKind::RELATED_CREATORS_SECTION,
            ExtensionKind::ON_PLATFORM_REPUTATION_TRAIT,
        ],
    )
    .await?
    {
        let entry = found.entry(uri.clone()).or_default();
        match kind {
            ExtensionKind::ARTIST_V4 => {
                if let Some(artist) = entity::<Artist>(&uri, &data) {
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
            ExtensionKind::RELATED_CREATORS_SECTION => {
                if let Ok(related) = RelatedArtists::parse_from_bytes(&data) {
                    entry.related = related
                        .items
                        .into_iter()
                        .flat_map(|item| item.targets)
                        .map(|target| target.uri)
                        .filter(|uri| uri.starts_with("spotify:artist:"))
                        .collect();
                }
            }
            _ => {
                entry.listeners = Reputation::parse_from_bytes(&data)
                    .ok()
                    .and_then(|found| count(found.monthly_listeners));
            }
        }
    }
    Ok(found)
}

/// Monthly listeners. Artists without a number are missing from the result.
pub async fn listeners(
    client: &Client,
    artists: &[String],
) -> anyhow::Result<HashMap<String, u64>> {
    let kind = ExtensionKind::ON_PLATFORM_REPUTATION_TRAIT;
    Ok(extensions(client, artists, &[kind])
        .await?
        .into_iter()
        .filter_map(|(_, uri, data)| {
            let found = Reputation::parse_from_bytes(&data).ok()?;
            Some((uri, count(found.monthly_listeners)?))
        })
        .collect())
}

/// The songs on each album.
pub async fn album_songs(
    client: &Client,
    albums: &[String],
) -> anyhow::Result<HashMap<String, Vec<String>>> {
    Ok(extensions(client, albums, &[ExtensionKind::ALBUM_V4])
        .await?
        .into_iter()
        .filter_map(|(_, uri, data)| {
            let album = entity::<Album>(&uri, &data)?;
            let songs = album.tracks().filter_map(|id| id.to_uri().ok()).collect();
            Some((uri, songs))
        })
        .collect())
}

/// Songs that Spotify would play after this one.
pub async fn radio(client: &Client, track: &str) -> anyhow::Result<Vec<String>> {
    let path = format!("/radio-apollo/v3/tracks/{track}?autoplay=false&count=50");
    let reply = request::read(|| client.get(&path, "application/json"))
        .await
        .map_err(request::upstream)?;
    let reply: Value = serde_json::from_slice(&reply)?;
    Ok(reply["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|track| track["uri"].as_str())
        .filter(|uri| uri.starts_with("spotify:track:"))
        .map(str::to_owned)
        .collect())
}

/// Songs and artists that the user asked Spotify not to play.
pub async fn banned(client: &Client) -> anyhow::Result<Vec<String>> {
    let (songs, artists) = tokio::try_join!(
        collection::members(client, "ban"),
        collection::members(client, "artistban")
    )?;
    Ok(songs.into_iter().chain(artists).collect())
}
