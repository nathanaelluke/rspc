//! What the user saved, follows or hid.
use super::{
    CollectionEdit,
    catalog::many,
    client::Client,
    protocol::collection::{CollectionItem, PageRequest, PageResponse, WriteRequest},
    records::{Album, Page, Profile},
};
use crate::model::TrackInfo;
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use librespot_core::SpotifyUri;
use librespot_metadata::{Album as SpotifyAlbum, Artist, Track};
use protobuf::Message;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const TYPE: &str = "application/vnd.collection-v2.spotify.proto";
const FRESH_FOR: Duration = Duration::from_secs(30);

/// Everything in one collection, newest first. Whoever changes it keeps the lock.
pub type Snapshot = Arc<Mutex<Option<(Instant, Arc<Vec<CollectionItem>>)>>>;

fn snapshot(client: &Client, set: &'static str) -> Snapshot {
    client.collections.lock().entry(set).or_default().clone()
}
async fn download(client: &Client, set: &str) -> Result<Vec<CollectionItem>> {
    let mut request = PageRequest {
        username: client.username.clone(),
        set: set.to_owned(),
        limit: 300,
        ..Default::default()
    };
    let mut items = HashMap::new();
    loop {
        let body = request.write_to_bytes()?;
        let page = client.read("/collection/v2/paging", TYPE, Some(body));
        let page = PageResponse::parse_from_bytes(&page.await?)?;
        items.extend(page.items.into_iter().map(|item| (item.uri.clone(), item)));
        if page.next_page_token.is_empty() {
            break;
        }
        ensure!(
            page.next_page_token != request.pagination_token,
            "Spotify's list of saved music does not end"
        );
        request.pagination_token = page.next_page_token;
    }
    let mut items: Vec<_> = items
        .into_values()
        .filter(|item| !item.is_removed)
        .collect();
    items.sort_by(|a, b| (b.added_at, &a.uri).cmp(&(a.added_at, &b.uri)));
    Ok(items)
}
async fn load(client: &Client, set: &'static str) -> Result<Arc<Vec<CollectionItem>>> {
    let snapshot = snapshot(client, set);
    let mut snapshot = snapshot.lock().await;
    if let Some((at, items)) = &*snapshot
        && at.elapsed() < FRESH_FOR
    {
        return Ok(Arc::clone(items));
    }
    let items = Arc::new(download(client, set).await?);
    *snapshot = Some((Instant::now(), Arc::clone(&items)));
    Ok(items)
}

/// Change songs, albums or artists. Returns how many entries were added and
/// removed.
pub async fn edit(
    client: &Client,
    uris: &[String],
    edit: CollectionEdit,
) -> Result<(usize, usize)> {
    for uri in uris {
        SpotifyUri::from_uri(uri)?;
    }
    let is_artist = uris.iter().any(|uri| uri.starts_with("spotify:artist:"));
    let set = if is_artist { "artist" } else { "collection" };
    let snapshot = snapshot(client, set);
    let mut snapshot = snapshot.lock().await;
    *snapshot = None;
    let saved = download(client, set).await?;
    let saved: HashSet<_> = saved.into_iter().map(|item| item.uri).collect();
    let mut seen = HashSet::new();
    let added_at = Utc::now().timestamp().try_into()?;
    let items: Vec<_> = uris
        .iter()
        .filter(|uri| seen.insert(*uri))
        .map(|uri| CollectionItem {
            uri: uri.clone(),
            added_at,
            is_removed: saved.contains(uri),
            ..Default::default()
        })
        .filter(|item| match edit {
            CollectionEdit::Add => !item.is_removed,
            CollectionEdit::Remove => item.is_removed,
            CollectionEdit::Toggle => true,
        })
        .collect();
    let removed = items.iter().filter(|item| item.is_removed).count();
    let added = items.len() - removed;
    if items.is_empty() {
        return Ok((0, 0));
    }
    let request = WriteRequest {
        username: client.username.clone(),
        set: set.into(),
        items,
        client_update_id: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    };
    let request = Some(request.write_to_bytes()?);
    client.send("/collection/v2/write", TYPE, request).await?;
    Ok((added, removed))
}

/// The URIs in a collection.
pub async fn members(client: &Client, set: &'static str) -> Result<Vec<String>> {
    let items = load(client, set).await?;
    Ok(items.iter().map(|item| item.uri.clone()).collect())
}

/// The entries of a page whose URI starts with `prefix`, with their metadata.
async fn page<T: librespot_metadata::Metadata>(
    client: &Client,
    set: &'static str,
    prefix: &str,
    offset: usize,
) -> Result<Page<(Option<DateTime<Utc>>, Option<T>)>> {
    let items = load(client, set).await?;
    let items: Vec<_> = items
        .iter()
        .filter(|item| item.uri.starts_with(prefix))
        .collect();
    let page = Page::of(&items, offset);
    let uris: Vec<_> = page.items.iter().map(|item| item.uri.clone()).collect();
    let found = many(client, &uris).await?;
    Ok(page.zip(found, |item, found| {
        let date = DateTime::from_timestamp(item.added_at.into(), 0);
        Some((date.filter(|_| item.added_at > 0), found))
    }))
}
pub async fn saved_tracks(client: &Client, offset: usize) -> Result<Page<Option<TrackInfo>>> {
    let page = page::<Track>(client, "collection", "spotify:track:", offset).await?;
    Ok(page.filter_map(|(added_at, track)| {
        Some(track.map(|track| TrackInfo {
            added_at,
            ..(&track).into()
        }))
    }))
}
pub async fn saved_albums(client: &Client, offset: usize) -> Result<Page<Album>> {
    let page = page::<SpotifyAlbum>(client, "collection", "spotify:album:", offset).await?;
    Ok(page.filter_map(|(added_at, album)| {
        Some(Album {
            added_at,
            ..(&album?).into()
        })
    }))
}
pub async fn followed_artists(client: &Client, offset: usize) -> Result<Page<Profile>> {
    let page = page::<Artist>(client, "artist", "spotify:artist:", offset).await?;
    Ok(page.filter_map(|(_, artist)| Some((&artist?).into())))
}
