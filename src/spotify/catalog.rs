//! Songs, albums and artists of Spotify's catalog, and searching them.
use super::{
    client::{ApiError, Client, PROTOBUF},
    reads::{Search, SearchFor},
    records::{Album, Page, Playlist, ReleaseGroup, SearchResults},
};
use crate::model::TrackInfo;
use anyhow::{Context, Result, bail, ensure};
use librespot_core::SpotifyUri;
use librespot_metadata::{Album as SpotifyAlbum, Artist, Metadata, Track};
use librespot_protocol::{
    extended_metadata::{
        BatchedEntityRequest, BatchedExtensionResponse, EntityRequest, ExtensionQuery,
    },
    extension_kind::ExtensionKind,
};
use protobuf::{EnumOrUnknown, Message};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

const SEARCH_URL: &str = if cfg!(test) {
    "/search"
} else {
    "https://api-partner.spotify.com/pathfinder/v2/query"
};
/// Spotify only answers searches that it knows by hash. An older one is tried if
/// it no longer knows the first.
const SEARCH_HASHES: [&str; 2] = [
    "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
    "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c",
];
const MAX_CACHED: usize = 4096;

/// What Spotify said about a URI, and until when to believe it.
pub type Cache = parking_lot::Mutex<HashMap<String, (Instant, Option<Vec<u8>>)>>;

/// Ask for all of these kinds of metadata about each URI, at most 100.
pub async fn extensions(
    client: &Client,
    uris: &[String],
    kinds: &[ExtensionKind],
) -> Result<Vec<(ExtensionKind, String, Vec<u8>)>> {
    if uris.is_empty() {
        return Ok(Vec::new());
    }
    let query = |kind: &ExtensionKind| ExtensionQuery {
        extension_kind: EnumOrUnknown::new(*kind),
        ..Default::default()
    };
    let entity = |uri: &String| EntityRequest {
        entity_uri: uri.clone(),
        query: kinds.iter().map(query).collect(),
        ..Default::default()
    };
    let request = BatchedEntityRequest {
        entity_request: uris.iter().map(entity).collect(),
        ..Default::default()
    };
    let path = "/extended-metadata/v0/extended-metadata";
    let reply = client.read(path, PROTOBUF, Some(request.write_to_bytes()?));
    let reply = BatchedExtensionResponse::parse_from_bytes(&reply.await?)?;
    let groups = reply.extended_metadata.into_iter().flat_map(|group| {
        let kind = group.extension_kind.enum_value();
        group.extension_data.into_iter().filter_map(move |entry| {
            let data = entry.extension_data.into_option()?;
            Some((kind.ok()?, entry.entity_uri, data.value))
        })
    });
    Ok(groups.collect())
}
pub fn parse<T: Metadata>(uri: &str, data: &[u8]) -> Option<T> {
    let uri = SpotifyUri::from_uri(uri).ok()?;
    T::parse(&T::Message::parse_from_bytes(data).ok()?, &uri).ok()
}

/// The metadata of each URI, which must all be of the same type.
pub async fn many<T: Metadata>(client: &Client, uris: &[String]) -> Result<Vec<Option<T>>> {
    let kind = match uris.first() {
        Some(uri) if uri.starts_with("spotify:album:") => ExtensionKind::ALBUM_V4,
        Some(uri) if uri.starts_with("spotify:artist:") => ExtensionKind::ARTIST_V4,
        _ => ExtensionKind::TRACK_V4,
    };
    let now = Instant::now();
    let mut found = HashMap::new();
    let mut missing = Vec::new();
    {
        let cache = client.metadata.lock();
        for uri in uris {
            match cache.get(uri) {
                Some((until, data)) if *until > now => {
                    found.insert(uri.clone(), data.clone());
                }
                _ if missing.contains(uri) => {}
                _ => missing.push(uri.clone()),
            }
        }
    }
    let new = extensions(client, &missing, &[kind]).await?;
    let mut new: HashMap<_, _> = new.into_iter().map(|(_, uri, data)| (uri, data)).collect();
    {
        let mut cache = client.metadata.lock();
        if cache.len() > MAX_CACHED {
            cache.clear();
        }
        for uri in missing {
            let data = new.remove(&uri);
            let keep = Duration::from_secs(if data.is_some() { 600 } else { 30 });
            cache.insert(uri.clone(), (now + keep, data.clone()));
            found.insert(uri, data);
        }
    }
    let read = |uri: &String| parse(uri, found[uri].as_ref()?);
    Ok(uris.iter().map(read).collect())
}
async fn one<T: Metadata>(client: &Client, uri: String) -> Result<T> {
    let found = many(client, &[uri]).await?.pop().flatten();
    found.context("Spotify has nothing there")
}

pub async fn tracks(client: &Client, uris: &[String]) -> Result<Vec<TrackInfo>> {
    let tracks = many::<Track>(client, uris).await?;
    Ok(tracks.iter().flatten().map(Into::into).collect())
}
pub async fn album(client: &Client, id: &str) -> Result<Album> {
    let album: SpotifyAlbum = one(client, format!("spotify:album:{id}")).await?;
    Ok((&album).into())
}
pub async fn artist_albums(client: &Client, id: &str, offset: usize) -> Result<Page<Album>> {
    let artist: Artist = one(client, format!("spotify:artist:{id}")).await?;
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
    let page = Page::of(&releases, offset);
    let uris: Vec<_> = page.items.iter().map(|(uri, _)| uri.clone()).collect();
    let albums = many::<SpotifyAlbum>(client, &uris).await?;
    Ok(page.zip(albums, |(_, group), album| {
        Some(Album {
            group,
            ..(&album?).into()
        })
    }))
}

/// One reply has the results of all categories.
async fn search_reply(client: &Client, search: &Search) -> Result<Value> {
    ensure!(!search.text.is_empty(), "Search text is empty");
    for hash in SEARCH_HASHES {
        let request = json!({
            "operationName": "searchDesktop",
            "variables": {
                "searchTerm": search.text,
                "offset": 0,
                "limit": search.limit,
                "numberOfTopResults": 5,
                "includeAudiobooks": false,
                "includeArtistHasConcertsField": false,
                "includePreReleases": false,
                "includeLocalConcertsField": false,
                "includeAuthors": false,
            },
            "extensions": {"persistedQuery": {"version": 1, "sha256Hash": hash}},
        });
        let mut reply = match client.read_json(SEARCH_URL, Some(&request)).await {
            Ok(reply) => reply,
            Err(error) => match error.downcast_ref() {
                Some(ApiError::Status(StatusCode::PRECONDITION_FAILED)) => continue,
                _ => return Err(error),
            },
        };
        let found = reply["data"]["searchV2"].take();
        if found.is_object() {
            return Ok(found);
        }
        log::debug!("Spotify did not search: {}", reply["errors"]);
    }
    bail!("Spotify changed its search; update rspc")
}
pub async fn search(client: &Client, search: &Search) -> Result<SearchResults> {
    let found = search_reply(client, search).await?;
    let items = |section: &str| found[section]["items"].as_array().into_iter().flatten();
    let uris = |section, pointer| -> Vec<String> {
        let uri = |row: &Value| Some(row.pointer(pointer)?.as_str()?.to_owned());
        items(section).filter_map(uri).collect()
    };
    let mut results = SearchResults::default();
    if search.kind != SearchFor::Tracks {
        results.playlists = items("playlists")
            .filter_map(|row| playlist(&row["data"]))
            .collect();
    }
    if search.kind != SearchFor::Playlists {
        results.tracks = tracks(client, &uris("tracksV2", "/item/data/uri")).await?;
    }
    if search.kind == SearchFor::Everything {
        let (albums, artists) = (uris("albumsV2", "/data/uri"), uris("artists", "/data/uri"));
        let (albums, artists) = tokio::try_join!(
            many::<SpotifyAlbum>(client, &albums),
            many::<Artist>(client, &artists)
        )?;
        results.albums = albums.iter().flatten().map(Into::into).collect();
        results.artists = artists.iter().flatten().map(Into::into).collect();
    }
    Ok(results)
}
fn playlist(row: &Value) -> Option<Playlist> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Some(Playlist {
        id: row["uri"]
            .as_str()?
            .strip_prefix("spotify:playlist:")?
            .into(),
        name: text(&row["name"]),
        description: text(&row["description"]),
        owner: text(&row["ownerV2"]["data"]["username"]),
        collaborative: false,
    })
}
