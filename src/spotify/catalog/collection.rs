//! Saved collections. Each account and collection has its own refresh lock.
use super::super::{
    client::Client,
    protocol::collection::{CollectionItem, WriteRequest},
    records::{Album, Page, Profile},
    request::{self, Window},
};
use super::entities;
use crate::model::TrackInfo;
use anyhow::Context;
use chrono::{DateTime, Utc};
use librespot_metadata::{Album as SpotifyAlbum, Artist, Track};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

type Snapshot = (Instant, Arc<Vec<CollectionItem>>);
type CollectionSet = Arc<Mutex<Option<Snapshot>>>;
#[derive(Default)]
pub struct CollectionCache {
    sets: Mutex<HashMap<&'static str, CollectionSet>>,
    writes: Mutex<()>,
}

/// Why something cannot be added to Liked Songs.
pub(crate) const NOT_LIKABLE: &str = "Only songs from Spotify can be liked";

impl CollectionCache {
    async fn gate(&self, name: &'static str) -> CollectionSet {
        self.sets.lock().await.entry(name).or_default().clone()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionEdit {
    Add,
    Remove,
    Toggle,
}

pub async fn edit_tracks(
    client: &Client,
    uris: &[String],
    edit: CollectionEdit,
) -> anyhow::Result<(usize, usize)> {
    update_items(client, uris, CollectionKind::Track, edit).await
}

/// Save an album or follow an artist. Returns how many entries changed.
pub async fn update_saved(
    client: &Client,
    uri: &str,
    edit: CollectionEdit,
) -> anyhow::Result<usize> {
    let kind = CollectionKind::of_saved(uri)?;
    let (added, removed) = update_items(client, &[uri.to_owned()], kind, edit).await?;
    Ok(added + removed)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollectionKind {
    Track,
    Album,
    Artist,
}

impl CollectionKind {
    /// Whether the URI is that of an album or an artist.
    pub(crate) fn of_saved(uri: &str) -> anyhow::Result<Self> {
        if uri.starts_with("spotify:album:") {
            Ok(Self::Album)
        } else if uri.starts_with("spotify:artist:") {
            Ok(Self::Artist)
        } else {
            anyhow::bail!("Select a Spotify album or artist")
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Track => "track",
            Self::Album => "album",
            Self::Artist => "artist",
        }
    }

    fn set(&self) -> &'static str {
        match self {
            Self::Track | Self::Album => "collection",
            Self::Artist => "artist",
        }
    }
}

/// Unique URIs, which must all be of this type.
fn distinct(uris: &[String], kind: CollectionKind) -> anyhow::Result<HashSet<&str>> {
    let name = kind.name();
    let prefix = format!("spotify:{name}:");
    let invalid = match kind {
        CollectionKind::Track => NOT_LIKABLE,
        CollectionKind::Album | CollectionKind::Artist => "Select a Spotify album or artist",
    };
    let mut unique = HashSet::new();
    for uri in uris {
        let id = uri.strip_prefix(&prefix).context(invalid)?;
        librespot_core::SpotifyId::from_base62(id)
            .with_context(|| format!("Invalid Spotify {name} ID"))?;
        unique.insert(uri.as_str());
    }
    let empty = match kind {
        CollectionKind::Track => "No songs selected",
        CollectionKind::Album | CollectionKind::Artist => "No album or artist selected",
    };
    anyhow::ensure!(!unique.is_empty(), "{empty}");
    Ok(unique)
}

async fn update_items(
    client: &Client,
    uris: &[String],
    kind: CollectionKind,
    edit: CollectionEdit,
) -> anyhow::Result<(usize, usize)> {
    let mut unique = distinct(uris, kind)?;

    let _write = client.collections.writes.lock().await;
    let existing = load(client, kind.set(), true).await?;
    let known: HashSet<_> = existing.iter().map(|entry| entry.uri.as_str()).collect();
    if edit != CollectionEdit::Toggle {
        unique.retain(|uri| known.contains(uri) == (edit == CollectionEdit::Remove));
        if unique.is_empty() {
            return Ok((0, 0));
        }
    }
    let added_at = chrono::Utc::now().timestamp().try_into()?;
    let items = uris
        .iter()
        .filter(|uri| unique.remove(uri.as_str()))
        .map(|uri| CollectionItem {
            uri: uri.clone(),
            added_at,
            is_removed: known.contains(uri.as_str()),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let removed = items.iter().filter(|item| item.is_removed).count();
    let added = items.len() - removed;
    let result = client
        .collection_write(&WriteRequest {
            username: client.username(),
            set: kind.set().into(),
            items,
            client_update_id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        })
        .await;
    *client.collections.gate(kind.set()).await.lock().await = None;
    result?;
    Ok((added, removed))
}

pub(super) async fn members(client: &Client, name: &'static str) -> anyhow::Result<Vec<String>> {
    Ok(load(client, name, false)
        .await?
        .iter()
        .map(|entry| entry.uri.clone())
        .collect())
}

async fn load(
    client: &Client,
    name: &'static str,
    fresh: bool,
) -> anyhow::Result<Arc<Vec<CollectionItem>>> {
    let gate = client.collections.gate(name).await;
    let mut slot = gate.lock().await;
    if !fresh
        && let Some((_, entries)) = slot
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(30))
    {
        return Ok(Arc::clone(entries));
    }
    let mut token = String::new();
    let mut seen = HashSet::new();
    let mut latest = HashMap::new();
    loop {
        anyhow::ensure!(
            seen.len() < 400 && seen.insert(token.clone()),
            "Collection pagination did not terminate"
        );
        let page = request::read(|| client.collection_page(name, &token, 300)).await?;
        for entry in page.items {
            latest.insert(entry.uri.clone(), entry);
        }
        if page.next_page_token.is_empty() {
            break;
        }
        token = page.next_page_token;
    }
    let mut entries: Vec<_> = latest
        .into_values()
        .filter(|entry| !entry.is_removed)
        .collect();
    entries.sort_by(|a, b| b.added_at.cmp(&a.added_at).then_with(|| a.uri.cmp(&b.uri)));
    let entries = Arc::new(entries);
    *slot = Some((Instant::now(), Arc::clone(&entries)));
    Ok(entries)
}
fn date(seconds: i32) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(i64::from(seconds), 0).filter(|_| seconds > 0)
}
/// One page of a collection's entries of this type, together with the length of
/// the whole list.
async fn entries(
    client: &Client,
    kind: CollectionKind,
    window: Window,
) -> anyhow::Result<(Vec<CollectionItem>, usize)> {
    let prefix = format!("spotify:{}:", kind.name());
    let entries = load(client, kind.set(), false).await?;
    let entries: Vec<_> = entries
        .iter()
        .filter(|entry| entry.uri.starts_with(&prefix))
        .collect();
    let selected = window.select(&entries);
    Ok((
        selected.iter().map(|entry| (*entry).clone()).collect(),
        entries.len(),
    ))
}
fn uris(entries: &[CollectionItem]) -> Vec<String> {
    entries.iter().map(|entry| entry.uri.clone()).collect()
}

pub async fn saved_tracks(
    client: &Client,
    window: Window,
) -> anyhow::Result<Page<Option<TrackInfo>>> {
    let (entries, total) = entries(client, CollectionKind::Track, window).await?;
    let tracks = entities::many::<Track>(client, &uris(&entries)).await?;
    let rows = entries.iter().zip(tracks).map(|(entry, track)| {
        Some(TrackInfo {
            added_at: date(entry.added_at),
            ..track?.as_ref().into()
        })
    });
    Ok(Page {
        items: rows.collect(),
        total,
    })
}
pub async fn saved_albums(client: &Client, window: Window) -> anyhow::Result<Page<Album>> {
    let (entries, total) = entries(client, CollectionKind::Album, window).await?;
    let albums = entities::many::<SpotifyAlbum>(client, &uris(&entries)).await?;
    let rows = entries.iter().zip(albums).filter_map(|(entry, album)| {
        Some(Album {
            added_at: date(entry.added_at),
            ..album?.as_ref().into()
        })
    });
    Ok(Page {
        items: rows.collect(),
        total,
    })
}
pub async fn followed_artists(client: &Client, window: Window) -> anyhow::Result<Page<Profile>> {
    let (entries, total) = entries(client, CollectionKind::Artist, window).await?;
    let artists = entities::many::<Artist>(client, &uris(&entries)).await?;
    Ok(Page {
        items: artists
            .iter()
            .flatten()
            .map(|artist| artist.as_ref().into())
            .collect(),
        total,
    })
}
