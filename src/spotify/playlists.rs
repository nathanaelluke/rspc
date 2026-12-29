//! The user's playlists. Each edit names the revision that it changes, and is
//! sent only once.
use super::{
    PlaylistChange,
    catalog::many,
    client::{Client, PROTOBUF},
    reads::PAGE_SIZE,
    records::{Page, Playlist},
};
use crate::{config::PlaylistExclusions, model::TrackInfo, text::form_encoded};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use librespot_core::{SpotifyId, SpotifyUri};
use librespot_metadata::Track;
use librespot_protocol::playlist4_external::{
    ChangeInfo, Delta, Item, ListChanges, MetaItem, Op, SelectedListContent, op::Kind,
};
use protobuf::Message;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

const FRESH_FOR: Duration = Duration::from_secs(30);
/// The most rows in one reply.
const MAX_ROWS: usize = 1000;
const CHANGED: &str = "Someone changed the playlist. Open it again";

/// The list of the user's playlists and folders, which Spotify calls the root.
pub type Snapshot = (Instant, Arc<SelectedListContent>);

fn root_path(client: &Client) -> String {
    // Form encoding writes a space as "+", which a path would take literally.
    let username = form_encoded(&client.username).replace('+', "%20");
    format!("/playlist/v2/user/{username}/rootlist")
}
fn path(id: &str) -> Result<String> {
    SpotifyId::from_base62(id)?;
    Ok(format!("/playlist/v2/playlist/{id}"))
}

async fn fetch(
    client: &Client,
    path: &str,
    offset: usize,
    limit: usize,
) -> Result<SelectedListContent> {
    let path = format!(
        "{path}?decorate=revision,attributes,length,owner,capabilities,status_code&from={offset}&length={limit}"
    );
    let reply = client.read(&path, PROTOBUF, None).await?;
    Ok(SelectedListContent::parse_from_bytes(&reply)?)
}
async fn fetch_all(client: &Client, path: &str) -> Result<SelectedListContent> {
    let mut list = fetch(client, path, 0, MAX_ROWS).await?;
    let length = list.length().max(0) as usize;
    while list.contents.items.len() < length {
        let offset = list.contents.items.len();
        let mut page = fetch(client, path, offset, MAX_ROWS).await?;
        ensure!(page.revision() == list.revision(), CHANGED);
        let new = page.contents.mut_or_insert_default();
        ensure!(
            !new.items.is_empty(),
            "Spotify left out a part of the playlist"
        );
        let all = list.contents.mut_or_insert_default();
        // The details of row 5 are entry 5, if there are any.
        all.meta_items.resize_with(offset, MetaItem::new);
        all.items.append(&mut new.items);
        all.meta_items.append(&mut new.meta_items);
    }
    Ok(list)
}

/// The rows of the root that are playlists to show.
fn visible(list: &SelectedListContent, rules: &PlaylistExclusions) -> Vec<Playlist> {
    // The paths of the folders around a row, and whether they are excluded.
    let mut folders: Vec<(String, bool)> = Vec::new();
    let mut playlists = Vec::new();
    let mut details = list.contents.meta_items.iter();
    for row in &list.contents.items {
        let details = details.next();
        let is_hidden = folders.last().is_some_and(|(_, hidden)| *hidden);
        if let Some(folder) = row.uri().strip_prefix("spotify:start-group:") {
            let (id, name) = folder.split_once(':').unwrap_or((folder, ""));
            let name = crate::text::form_decoded(name).unwrap_or_default();
            let path = match folders.last() {
                Some((parent, _)) => format!("{parent}/{name}"),
                None => name.clone(),
            };
            let is_hidden = is_hidden || rules.folder(id, &name, &path);
            folders.push((path, is_hidden));
        } else if row.uri().starts_with("spotify:end-group:") {
            folders.pop();
        } else if let Some(id) = row.uri().strip_prefix("spotify:playlist:") {
            let name = details.map_or("", |details| details.attributes.name());
            let is_gone = details.is_some_and(|details| details.status_code() >= 400);
            if !is_hidden && !is_gone && !rules.playlist(row.uri(), name) {
                playlists.push(Playlist {
                    id: id.into(),
                    name: name.into(),
                    description: String::new(),
                    owner: details
                        .map_or("", |details| details.owner_username())
                        .into(),
                    collaborative: details
                        .is_some_and(|details| details.attributes.collaborative()),
                });
            }
        }
    }
    playlists
}
pub async fn user_playlists(
    client: &Client,
    offset: usize,
    rules: &PlaylistExclusions,
) -> Result<Page<Playlist>> {
    let mut snapshot = client.playlists.lock().await;
    let list = match &*snapshot {
        Some((at, list)) if at.elapsed() < FRESH_FOR => Arc::clone(list),
        _ => {
            let list = Arc::new(fetch_all(client, &root_path(client)).await?);
            *snapshot = Some((Instant::now(), Arc::clone(&list)));
            list
        }
    };
    Ok(Page::of(&visible(&list, rules), offset))
}
/// Rows that are not Spotify songs keep their place as `None`.
pub async fn songs(client: &Client, id: &str, offset: usize) -> Result<Page<Option<TrackInfo>>> {
    let mut list = fetch(client, &path(id)?, offset, PAGE_SIZE).await?;
    let rows = std::mem::take(&mut list.contents.mut_or_insert_default().items);
    let is_song = |row: &&Item| row.uri().starts_with("spotify:track:");
    let uris: Vec<_> = rows
        .iter()
        .filter(is_song)
        .map(|row| row.uri().into())
        .collect();
    let mut songs = many::<Track>(client, &uris).await?.into_iter();
    let song = |row: &Item| {
        let track = if is_song(&row) { songs.next()? } else { None };
        let added = row.attributes.timestamp();
        let added_at = DateTime::from_timestamp_millis(added).filter(|_| added > 0);
        Some(TrackInfo {
            added_at,
            ..(&track?).into()
        })
    };
    Ok(Page {
        items: rows.iter().map(song).collect(),
        total: list.length().max(0) as usize,
    })
}

fn row(uri: String) -> Item {
    let mut item = Item::new();
    item.set_uri(uri);
    let attributes = item.attributes.mut_or_insert_default();
    attributes.set_timestamp(Utc::now().timestamp_millis());
    item
}
/// Insert rows at a position, or at the end.
fn insertion(items: Vec<Item>, at: Option<usize>) -> Op {
    let mut op = Op::new();
    op.set_kind(Kind::ADD);
    let add = op.add.mut_or_insert_default();
    add.items = items;
    match at {
        Some(at) => add.set_from_index(at as i32),
        None => add.set_add_last(true),
    }
    op
}
fn deletion(at: usize, items: Vec<Item>) -> Op {
    let mut op = Op::new();
    op.set_kind(Kind::REM);
    let rem = op.rem.mut_or_insert_default();
    rem.set_from_index(at as i32);
    rem.set_length(items.len() as i32);
    rem.items = items;
    op
}
fn rename(name: String) -> Op {
    let mut op = Op::new();
    op.set_kind(Kind::UPDATE_LIST_ATTRIBUTES);
    let update = op.update_list_attributes.mut_or_insert_default();
    let new = update.new_attributes.mut_or_insert_default();
    new.values.mut_or_insert_default().set_name(name);
    op
}

fn added(uris: Vec<String>) -> Result<Vec<Item>> {
    let add = |uri: String| {
        let is_song = matches!(SpotifyUri::from_uri(&uri)?, SpotifyUri::Track { .. });
        ensure!(
            is_song,
            "Spotify playlists can only contain songs from Spotify"
        );
        Ok(row(uri))
    };
    uris.into_iter().map(add).collect()
}
/// The rows at these positions, which must still have the URIs that the user saw.
fn chosen(rows: &[Item], entries: Vec<(usize, String)>) -> Result<BTreeMap<usize, Item>> {
    let choose = |(position, uri): (usize, String)| {
        let row = rows.get(position).filter(|row| row.uri() == uri);
        Ok((position, row.context(CHANGED)?.clone()))
    };
    entries.into_iter().map(choose).collect()
}
/// Neighbors go together, and the last ones first, so that positions stay valid.
fn deletions(chosen: &BTreeMap<usize, Item>) -> Vec<Op> {
    let mut groups: Vec<(usize, Vec<Item>)> = Vec::new();
    for (&position, item) in chosen {
        match groups.last_mut() {
            Some((start, items)) if *start + items.len() == position => items.push(item.clone()),
            _ => groups.push((position, vec![item.clone()])),
        }
    }
    let groups = groups.into_iter().rev();
    groups
        .map(|(start, items)| deletion(start, items))
        .collect()
}
fn plan(rows: &[Item], change: PlaylistChange) -> Result<Vec<Op>> {
    Ok(match change {
        PlaylistChange::Rename(name) => vec![rename(name)],
        PlaylistChange::Add(uris) => vec![insertion(added(uris)?, None)],
        PlaylistChange::Remove(entries) => deletions(&chosen(rows, entries)?),
        PlaylistChange::Move { entries, to } => {
            let chosen = chosen(rows, entries)?;
            let mut ops = deletions(&chosen);
            ops.push(insertion(chosen.into_values().collect(), Some(to)));
            ops
        }
    })
}

async fn send(client: &Client, path: &str, revision: &[u8], ops: Vec<Op>) -> Result<()> {
    let mut info = ChangeInfo::new();
    info.set_user(client.username.clone());
    info.set_timestamp(Utc::now().timestamp_millis());
    let changes = ListChanges {
        base_revision: Some(revision.to_vec()),
        deltas: vec![Delta {
            ops,
            info: Some(info).into(),
            ..Default::default()
        }],
        want_resulting_revisions: Some(true),
        want_sync_result: Some(true),
        ..Default::default()
    };
    let path = format!("{path}/changes");
    // This is what Spotify's own apps say about it.
    let kind = "application/x-www-form-urlencoded";
    let sent = client.send(&path, kind, Some(changes.write_to_bytes()?));
    let result = sent.await;
    // The edit may have been made even if there was no answer.
    *client.playlists.lock().await = None;
    result?;
    Ok(())
}
async fn change(client: &Client, id: &str, change: PlaylistChange) -> Result<()> {
    let path = path(id)?;
    let list = match change {
        PlaylistChange::Rename(_) | PlaylistChange::Add(_) => fetch(client, &path, 0, 1).await?,
        _ => fetch_all(client, &path).await?,
    };
    let ops = plan(&list.contents.items, change)?;
    send(client, &path, list.revision(), ops).await
}
async fn unlist(client: &Client, id: &str) -> Result<()> {
    let path = root_path(client);
    let root = fetch_all(client, &path).await?;
    let uri = format!("spotify:playlist:{id}");
    let rows = &root.contents.items;
    let Some(position) = rows.iter().position(|row| row.uri() == uri) else {
        return Ok(());
    };
    let op = deletion(position, vec![rows[position].clone()]);
    send(client, &path, root.revision(), vec![op]).await
}

pub async fn edit(client: &Client, id: &str, edit: PlaylistChange) -> Result<()> {
    let _edit = client.playlist_edits.lock().await;
    change(client, id, edit).await
}
pub async fn remove(client: &Client, id: &str) -> Result<()> {
    let _edit = client.playlist_edits.lock().await;
    unlist(client, id).await
}
/// Create a playlist with these songs, or none at all if they cannot be added.
pub async fn create(client: &Client, name: &str, uris: Vec<String>) -> Result<()> {
    added(uris.clone())?;
    let _edit = client.playlist_edits.lock().await;
    let id = SpotifyId::from_raw(uuid::Uuid::new_v4().as_bytes())?.to_base62()?;
    let empty = b"\x00\x00\x00\x00root";
    send(client, &path(&id)?, empty, vec![rename(name.to_owned())]).await?;
    let mut listed = row(format!("spotify:playlist:{id}"));
    listed.attributes.mut_or_insert_default().set_public(false);
    let root = fetch(client, &root_path(client), 0, 1).await?;
    let op = insertion(vec![listed], Some(0));
    send(client, &root_path(client), root.revision(), vec![op]).await?;
    if uris.is_empty() {
        return Ok(());
    }
    let result = change(client, &id, PlaylistChange::Add(uris)).await;
    if result.is_err()
        && let Err(error) = unlist(client, &id).await
    {
        log::warn!("could not remove the unfinished playlist: {error:#}");
    }
    result
}
