//! Playlist reads, folder filtering and account-scoped rootlist caching.
mod edit;
use super::super::{
    client::Client,
    records::{Page, Playlist},
    request::{self, Window},
};
use super::entities;
use crate::{config::PlaylistExclusions, model::TrackInfo};
use chrono::DateTime;
use librespot_core::SpotifyId;
use librespot_metadata::Track;
use librespot_protocol::playlist4_external::{Item, SelectedListContent};
use protobuf::Message;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub use edit::{create_with, edit, unlist};
#[derive(Default)]
pub struct PlaylistCache {
    root: Mutex<Option<(Instant, Arc<SelectedListContent>)>>,
    edits: Mutex<()>,
}
#[derive(Clone, Copy)]
enum Target<'a> {
    Root,
    Playlist(&'a str),
}
impl Target<'_> {
    fn path(self, client: &Client) -> anyhow::Result<String> {
        match self {
            Self::Root => Ok(client.rootlist_path()),
            Self::Playlist(id) => Ok(format!(
                "/playlist/v2/playlist/{}",
                SpotifyId::from_base62(id)?.to_base62()?
            )),
        }
    }
}
async fn fetch(
    client: &Client,
    target: Target<'_>,
    window: Window,
) -> anyhow::Result<SelectedListContent> {
    let path = format!(
        "{}?decorate=revision,attributes,length,owner,capabilities,status_code&from={}&length={}",
        target.path(client)?,
        window.offset,
        window.limit
    );
    let body = request::read(|| client.get(&path, "application/x-protobuf"))
        .await
        .map_err(request::upstream)?;
    Ok(SelectedListContent::parse_from_bytes(&body)?)
}
async fn complete(client: &Client, target: Target<'_>) -> anyhow::Result<SelectedListContent> {
    let mut all = fetch(
        client,
        target,
        Window {
            offset: 0,
            limit: 1000,
        },
    )
    .await?;
    let expected = usize::try_from(all.length().max(0))?;
    anyhow::ensure!(expected <= 100_000, "This playlist is too long for rspc");
    while all.contents.items.len() < expected {
        let offset = all.contents.items.len();
        let page = fetch(
            client,
            target,
            Window {
                offset,
                limit: 1000,
            },
        )
        .await?;
        anyhow::ensure!(
            page.revision() == all.revision(),
            "Someone changed the playlist. Open it again"
        );
        anyhow::ensure!(
            !page.contents.items.is_empty(),
            "Incomplete playlist response"
        );
        let destination = all.contents.mut_or_insert_default();
        if let Some(mut contents) = page.contents.into_option() {
            destination.meta_items.resize_with(offset, Default::default);
            contents
                .meta_items
                .resize_with(contents.items.len(), Default::default);
            destination.items.append(&mut contents.items);
            destination.meta_items.append(&mut contents.meta_items);
        }
        anyhow::ensure!(
            destination.items.len() <= 100_000,
            "Playlist response exceeds its size limit"
        );
    }
    Ok(all)
}
async fn root(client: &Client, fresh: bool) -> anyhow::Result<Arc<SelectedListContent>> {
    let mut cached = client.playlists.root.lock().await;
    if !fresh
        && let Some((at, value)) = cached.as_ref()
        && at.elapsed() < Duration::from_secs(30)
    {
        return Ok(Arc::clone(value));
    }
    let value = Arc::new(complete(client, Target::Root).await?);
    *cached = Some((Instant::now(), Arc::clone(&value)));
    Ok(value)
}
/// Folder names are form-encoded: a space is a "+".
fn decoded(text: &str) -> String {
    let input = text.replace('+', " ");
    let bytes = input.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut pos = 0;
    while pos < bytes.len() {
        let hex = |byte: u8| (byte as char).to_digit(16).map(|n| n as u8);
        if bytes[pos] == b'%'
            && pos + 2 < bytes.len()
            && let (Some(a), Some(b)) = (hex(bytes[pos + 1]), hex(bytes[pos + 2]))
        {
            result.push(a * 16 + b);
            pos += 3;
            continue;
        }
        result.push(bytes[pos]);
        pos += 1;
    }
    String::from_utf8_lossy(&result).into_owned()
}
fn visible(list: &SelectedListContent, rules: &PlaylistExclusions) -> Vec<usize> {
    let mut stack: Vec<(String, bool)> = Vec::new();
    let mut output = Vec::new();
    for (index, row) in list.contents.items.iter().enumerate() {
        match row.uri().strip_prefix("spotify:start-group:") {
            Some(folder) => {
                let (id, label) = folder.split_once(':').unwrap_or((folder, ""));
                let label = decoded(label);
                let path = stack
                    .last()
                    .map_or_else(|| label.clone(), |(parent, _)| format!("{parent}/{label}"));
                let excluded = stack.last().is_some_and(|(_, hidden)| *hidden)
                    || rules.folder(id, &label, &path);
                stack.push((path, excluded));
            }
            None if row.uri().starts_with("spotify:end-group:") => {
                stack.pop();
            }
            None if row.uri().starts_with("spotify:playlist:") => {
                let metadata = list.contents.meta_items.get(index);
                let excluded = stack.last().is_some_and(|(_, hidden)| *hidden)
                    || metadata.is_some_and(|meta| meta.status_code() >= 400)
                    || rules.playlist(
                        row.uri(),
                        metadata.map_or("", |meta| meta.attributes.name()),
                    );
                if !excluded {
                    output.push(index);
                }
            }
            None => {}
        }
    }
    output
}
pub async fn user_playlists(
    client: &Client,
    window: Window,
    rules: &PlaylistExclusions,
) -> anyhow::Result<Page<Playlist>> {
    let list = root(client, false).await?;
    let indices = visible(&list, rules);
    let playlist = |&index: &usize| {
        let uri = list.contents.items[index].uri();
        let details = list.contents.meta_items.get(index);
        Playlist {
            id: uri.trim_start_matches("spotify:playlist:").into(),
            name: details.map_or("", |meta| meta.attributes.name()).into(),
            description: String::new(),
            owner: details.map_or("", |meta| meta.owner_username()).into(),
            collaborative: details.is_some_and(|meta| meta.attributes.collaborative()),
        }
    };
    Ok(Page {
        items: window.select(&indices).iter().map(playlist).collect(),
        total: indices.len(),
    })
}
/// Rows that are not Spotify songs keep their place as `None`.
pub async fn songs(
    client: &Client,
    id: &str,
    window: Window,
) -> anyhow::Result<Page<Option<TrackInfo>>> {
    let list = fetch(client, Target::Playlist(id), window).await?;
    let rows = &list.contents.items;
    let uris: Vec<_> = rows
        .iter()
        .filter(|row| row.uri().starts_with("spotify:track:"))
        .map(|row| row.uri().to_owned())
        .collect();
    let songs = entities::many::<Track>(client, &uris).await?;
    let songs: HashMap<_, _> = uris.iter().map(String::as_str).zip(songs).collect();
    let song = |row: &Item| {
        let track = songs.get(row.uri())?.as_ref()?;
        let added = row.attributes.timestamp();
        Some(TrackInfo {
            added_at: DateTime::from_timestamp_millis(added).filter(|_| added > 0),
            ..track.as_ref().into()
        })
    };
    Ok(Page {
        items: rows.iter().map(song).collect(),
        total: list.length().max(0) as usize,
    })
}

#[cfg(test)]
mod tests;
