//! One reply holds the results of all categories.
use super::super::{
    client::Client,
    reads::{Search, SearchFor},
    records::{Playlist, SearchResults},
    request::ApiError,
};
use super::entities;
use librespot_metadata::{Album, Artist};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

// Spotify only accepts stored queries, named by their hash. The older version of
// `searchDesktop` still works and is the fallback when Spotify retires the first.
const HASHES: &[&str] = &[
    "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03",
    "fcad5a3e0d5af727fb76966f06971c19cfa2275e6ff7671196753e008611873c",
];
#[derive(Hash, PartialEq, Eq, Clone)]
struct Key {
    term: String,
    limit: usize,
}
type Response = Arc<Mutex<Option<(Instant, Arc<Value>)>>>;
#[derive(Default)]
pub struct SearchCache {
    entries: Mutex<HashMap<Key, Response>>,
    hash: AtomicUsize,
}

/// Spotify no longer understands fields such as `artist:`.
fn without_field_names(input: &str) -> String {
    let mut out = Vec::new();
    let mut stripping_quotes = false;
    for raw in input.split_whitespace() {
        let mut word = raw;
        if let Some((prefix, text)) = raw.split_once(':')
            && matches!(
                prefix.to_ascii_lowercase().as_str(),
                "track" | "artist" | "album" | "isrc"
            )
        {
            word = text;
            if let Some(unquoted) = word.strip_prefix('"') {
                word = unquoted;
                stripping_quotes = true;
            }
        }
        let cleaned = if stripping_quotes {
            if let Some(unquoted) = word.strip_suffix('"') {
                stripping_quotes = false;
                unquoted
            } else {
                word
            }
        } else {
            word
        };
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out.join(" ")
}
async fn response(client: &Client, key: &Key) -> anyhow::Result<Arc<Value>> {
    let gate = {
        let mut entries = client.search.entries.lock().await;
        if entries.len() >= 64 {
            entries.retain(|_, entry| {
                Arc::strong_count(entry) > 1
                    || entry.try_lock().is_ok_and(|guard| {
                        guard
                            .as_ref()
                            .is_some_and(|(at, _)| at.elapsed() < Duration::from_secs(15))
                    })
            });
            if entries.len() >= 64 {
                let mut idle: Vec<(Instant, Key)> = entries
                    .iter()
                    .filter(|(_, entry)| Arc::strong_count(entry) <= 1)
                    .map(|(k, entry)| {
                        let at = entry
                            .try_lock()
                            .ok()
                            .and_then(|guard| guard.as_ref().map(|(at, _)| *at))
                            .unwrap_or_else(Instant::now);
                        (at, k.clone())
                    })
                    .collect();
                idle.sort_unstable_by_key(|(at, _)| *at);
                let remove = (entries.len() - 48).min(idle.len());
                for (_, k) in idle.into_iter().take(remove) {
                    entries.remove(&k);
                }
            }
        }
        Arc::clone(entries.entry(key.clone()).or_default())
    };
    let mut cached = gate.lock().await;
    if let Some((_, answer)) = cached
        .as_ref()
        .filter(|(at, _)| at.elapsed() < Duration::from_secs(15))
    {
        return Ok(Arc::clone(answer));
    }
    let variables = json!({
        "searchTerm": key.term,
        "offset": 0,
        "limit": key.limit,
        "numberOfTopResults": 5,
        "includeAudiobooks": false,
        "includeArtistHasConcertsField": false,
        "includePreReleases": false,
        "includeLocalConcertsField": false,
        "includeAuthors": false,
    });
    let first = client.search.hash.load(Ordering::Relaxed);
    for step in 0..HASHES.len() {
        let index = (first + step) % HASHES.len();
        let mut answer = match crate::spotify::request::read(|| {
            client.search_query("searchDesktop", HASHES[index], variables.clone())
        })
        .await
        {
            Ok(answer) => answer,
            Err(ApiError::Status(StatusCode::PRECONDITION_FAILED)) => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(result) = answer
            .pointer_mut("/data/searchV2")
            .filter(|v| v.is_object())
        {
            client.search.hash.store(index, Ordering::Relaxed);
            let result = Arc::new(result.take());
            *cached = Some((Instant::now(), Arc::clone(&result)));
            return Ok(result);
        }
        let retired = answer["errors"].as_array().is_some_and(|errors| {
            errors.iter().any(|error| {
                error["message"].as_str().is_some_and(|s| {
                    matches!(s, "PersistedQueryNotFound" | "PersistedQueryNotSupported")
                }) || error.pointer("/extensions/code").and_then(Value::as_str)
                    == Some("PERSISTED_QUERY_NOT_FOUND")
            })
        });
        if !retired {
            anyhow::bail!("Spotify's answer to the search makes no sense to rspc");
        }
    }
    anyhow::bail!("Spotify's search query has changed; update rspc")
}
fn items(section: &Value) -> impl Iterator<Item = &Value> {
    section["items"].as_array().into_iter().flatten()
}
fn uris(section: &Value, pointer: &str) -> Vec<String> {
    let uri = |row: &Value| Some(row.pointer(pointer)?.as_str()?.to_owned());
    items(section).filter_map(uri).collect()
}
fn playlist(row: &Value) -> Option<Playlist> {
    let row = &row["data"];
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
pub async fn search(client: &Client, search: &Search) -> anyhow::Result<SearchResults> {
    let term = without_field_names(&search.text);
    anyhow::ensure!(!term.is_empty(), "Search text is empty");
    let limit = search.limit.clamp(1, 50);
    let found = response(client, &Key { term, limit }).await?;
    let everything = search.kind == SearchFor::Everything;
    let mut results = SearchResults::default();
    if everything || search.kind == SearchFor::Playlists {
        results.playlists = items(&found["playlists"]).filter_map(playlist).collect();
    }
    if everything {
        let (track_uris, album_uris, artist_uris) = (
            uris(&found["tracksV2"], "/item/data/uri"),
            uris(&found["albumsV2"], "/data/uri"),
            uris(&found["artists"], "/data/uri"),
        );
        let (tracks, albums, artists) = tokio::try_join!(
            super::tracks(client, &track_uris),
            entities::many::<Album>(client, &album_uris),
            entities::many::<Artist>(client, &artist_uris)
        )?;
        results.tracks = tracks;
        results.albums = albums
            .iter()
            .flatten()
            .map(|album| album.as_ref().into())
            .collect();
        results.artists = artists
            .iter()
            .flatten()
            .map(|artist| artist.as_ref().into())
            .collect();
    } else if search.kind == SearchFor::Tracks {
        let track_uris = uris(&found["tracksV2"], "/item/data/uri");
        results.tracks = super::tracks(client, &track_uris).await?;
    }
    Ok(results)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_known_field_filters_are_removed() {
        assert_eq!(
            without_field_names(r#"track:"A Song" artist:"Someone""#),
            "A Song Someone"
        );
        assert_eq!(
            without_field_names("isrc:EXAMPLE other:value"),
            "EXAMPLE other:value"
        );
    }
}
