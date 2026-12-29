//! Build revision-checked playlist transactions. Writes are sent once.
use super::super::super::{PlaylistChange, request};
use super::{Client, Item, Target, complete, root};
use anyhow::{Context, Result, ensure};
use librespot_core::SpotifyId;
use librespot_protocol::playlist4_external::{self as wire, ListAttributes, op::Kind};
use protobuf::MessageField;
use std::collections::BTreeMap;

fn stamped(uri: String, now: i64, public: Option<bool>) -> Item {
    Item {
        uri: Some(uri),
        attributes: MessageField::some(wire::ItemAttributes {
            timestamp: Some(now),
            public,
            ..Default::default()
        }),
        ..Default::default()
    }
}
fn validate_uri(uri: &str) -> Result<()> {
    let parsed = librespot_core::SpotifyUri::from_uri(uri)?;
    ensure!(
        matches!(
            parsed,
            librespot_core::SpotifyUri::Track { .. } | librespot_core::SpotifyUri::Episode { .. }
        ),
        "Only songs and episodes from Spotify can be added to its playlists"
    );
    Ok(())
}
fn new_items(uris: Vec<String>, now: i64) -> Result<Vec<Item>> {
    uris.into_iter()
        .map(|uri| {
            validate_uri(&uri)?;
            Ok(stamped(uri, now, None))
        })
        .collect()
}
fn insertion(items: Vec<Item>, at: Option<usize>) -> Result<wire::Op> {
    let add = wire::Add {
        items,
        from_index: at.map(i32::try_from).transpose()?,
        add_last: at.is_none().then_some(true),
        ..Default::default()
    };
    Ok(wire::Op {
        kind: Some(Kind::ADD.into()),
        add: MessageField::some(add),
        ..Default::default()
    })
}
fn deletion(at: usize, items: Vec<Item>) -> Result<wire::Op> {
    let rem = wire::Rem {
        from_index: Some(i32::try_from(at)?),
        length: Some(i32::try_from(items.len())?),
        items,
        ..Default::default()
    };
    Ok(wire::Op {
        kind: Some(Kind::REM.into()),
        rem: MessageField::some(rem),
        ..Default::default()
    })
}
fn rename(name: &str) -> wire::Op {
    let values = ListAttributes {
        name: Some(name.to_owned()),
        ..Default::default()
    };
    let update = wire::UpdateListAttributes {
        new_attributes: MessageField::some(wire::ListAttributesPartialState {
            values: MessageField::some(values),
            ..Default::default()
        }),
        ..Default::default()
    };
    wire::Op {
        kind: Some(Kind::UPDATE_LIST_ATTRIBUTES.into()),
        update_list_attributes: MessageField::some(update),
        ..Default::default()
    }
}
fn envelope(base: &[u8], ops: Vec<wire::Op>, user: String, now: i64) -> wire::ListChanges {
    wire::ListChanges {
        base_revision: Some(base.to_vec()),
        deltas: vec![wire::Delta {
            ops,
            info: MessageField::some(wire::ChangeInfo {
                user: Some(user),
                timestamp: Some(now),
                ..Default::default()
            }),
            ..Default::default()
        }],
        want_resulting_revisions: Some(true),
        want_sync_result: Some(true),
        ..Default::default()
    }
}

fn selected(rows: &[Item], entries: Vec<(usize, String)>) -> Result<BTreeMap<usize, Item>> {
    let select = |(position, uri): (usize, String)| {
        let item = rows.get(position).filter(|item| item.uri() == uri);
        let item = item.context("Someone changed the playlist. Open it again first")?;
        Ok((position, item.clone()))
    };
    entries.into_iter().map(select).collect()
}
/// Merge adjacent deletions, highest index first, so positions stay valid.
fn removals(chosen: &BTreeMap<usize, Item>) -> Result<Vec<wire::Op>> {
    let mut groups: Vec<(usize, Vec<Item>)> = Vec::new();
    for (&position, item) in chosen {
        if let Some((_, items)) = groups
            .last_mut()
            .filter(|(start, items)| *start + items.len() == position)
        {
            items.push(item.clone());
        } else {
            groups.push((position, vec![item.clone()]));
        }
    }
    groups
        .into_iter()
        .rev()
        .map(|(start, items)| deletion(start, items))
        .collect()
}
fn plan(rows: &[Item], change: PlaylistChange, now: i64) -> Result<Vec<wire::Op>> {
    match change {
        PlaylistChange::Rename(name) => Ok(vec![rename(&name)]),
        PlaylistChange::Add(uris) => Ok(vec![insertion(new_items(uris, now)?, None)?]),
        PlaylistChange::Remove(entries) => removals(&selected(rows, entries)?),
        PlaylistChange::Move { entries, to } => {
            let chosen = selected(rows, entries)?;
            ensure!(
                to <= rows.len() - chosen.len(),
                "The playlist has no such position"
            );
            let mut operations = removals(&chosen)?;
            operations.push(insertion(chosen.into_values().collect(), Some(to))?);
            Ok(operations)
        }
    }
}
async fn send(
    client: &Client,
    target: Target<'_>,
    changes: &wire::ListChanges,
    invalidate_root: bool,
) -> Result<()> {
    let result = match target {
        Target::Root => client.rootlist_changes(changes).await,
        Target::Playlist(id) => {
            client
                .playlist_changes(&SpotifyId::from_base62(id)?, changes)
                .await
        }
    };
    if invalidate_root {
        // A read started during the edit may have cached the previous revision.
        *client.playlists.root.lock().await = None;
    }
    result?;
    Ok(())
}
pub async fn edit(client: &Client, id: &str, change: PlaylistChange) -> Result<()> {
    let _edit = client.playlists.edits.lock().await;
    edit_locked(client, id, change).await
}
async fn edit_locked(client: &Client, id: &str, change: PlaylistChange) -> Result<()> {
    let is_renaming = matches!(change, PlaylistChange::Rename(_));
    let target = Target::Playlist(id);
    let current = if is_renaming || matches!(change, PlaylistChange::Add(_)) {
        let window = request::Window {
            offset: 0,
            limit: 1,
        };
        super::fetch(client, target, window).await?
    } else {
        complete(client, target).await?
    };
    let now = chrono::Utc::now().timestamp_millis();
    let operations = plan(&current.contents.items, change, now)?;
    let changes = envelope(current.revision(), operations, client.username(), now);
    send(client, target, &changes, is_renaming).await
}
async fn create_locked(client: &Client, name: &str) -> Result<String> {
    let id = SpotifyId::from_raw(uuid::Uuid::new_v4().as_bytes())?.to_base62()?;
    let now = chrono::Utc::now().timestamp_millis();
    let changes = envelope(
        b"\x00\x00\x00\x00root",
        vec![rename(name)],
        client.username(),
        now,
    );
    send(client, Target::Playlist(&id), &changes, false).await?;
    let uri = format!("spotify:playlist:{id}");
    let current = root(client, true).await?;
    let changes = envelope(
        current.revision(),
        vec![insertion(vec![stamped(uri, now, Some(false))], Some(0))?],
        client.username(),
        now,
    );
    send(client, Target::Root, &changes, true).await?;
    Ok(id)
}
/// Create a playlist with these songs, or none at all if they cannot be added.
pub async fn create_with(client: &Client, name: &str, uris: Vec<String>) -> Result<()> {
    // Do not start with songs that cannot be added.
    for uri in &uris {
        validate_uri(uri)?;
    }
    let _edit = client.playlists.edits.lock().await;
    let id = create_locked(client, name).await?;
    if uris.is_empty() {
        return Ok(());
    }
    let added = edit_locked(client, &id, PlaylistChange::Add(uris)).await;
    if added.is_err()
        && let Err(error) = unlist_locked(client, &format!("spotify:playlist:{id}")).await
    {
        log::warn!("could not remove the unfinished playlist: {error:#}");
    }
    added
}
pub async fn unlist(client: &Client, uri: &str) -> Result<()> {
    let _edit = client.playlists.edits.lock().await;
    unlist_locked(client, uri).await
}
async fn unlist_locked(client: &Client, uri: &str) -> Result<()> {
    let current = root(client, true).await?;
    if let Some(position) = current
        .contents
        .items
        .iter()
        .position(|item| item.uri() == uri)
    {
        let now = chrono::Utc::now().timestamp_millis();
        let operation = deletion(position, vec![current.contents.items[position].clone()])?;
        send(
            client,
            Target::Root,
            &envelope(current.revision(), vec![operation], client.username(), now),
            true,
        )
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use protobuf::Message;
    fn rows() -> Vec<Item> {
        (0..6)
            .map(|n| stamped(format!("fixture-{n}"), n, None))
            .collect()
    }
    fn entries(positions: &[usize]) -> Vec<(usize, String)> {
        positions
            .iter()
            .map(|at| (*at, format!("fixture-{at}")))
            .collect()
    }
    #[test]
    fn moved_songs_keep_their_order_and_attributes() {
        let original = rows();
        let change = PlaylistChange::Move {
            entries: entries(&[3, 1]),
            to: 0,
        };
        let operations = plan(&original, change, 99).unwrap();
        assert_eq!(operations[0].rem.from_index(), 3);
        assert_eq!(operations[1].rem.from_index(), 1);
        let moved = [original[1].clone(), original[3].clone()];
        assert_eq!(operations[2].add.items, moved);
        let stale = PlaylistChange::Remove(vec![(2, "stale".into())]);
        assert!(plan(&original, stale, 99).is_err());
    }
    #[test]
    fn adjacent_deletions_are_merged() {
        let change = PlaylistChange::Remove(entries(&[1, 2, 5]));
        let changes = plan(&rows(), change, 99).unwrap();
        let removed = |op: &wire::Op| (op.rem.from_index(), op.rem.length());
        assert_eq!(
            changes.iter().map(removed).collect::<Vec<_>>(),
            [(5, 1), (1, 2)]
        );
    }
    #[test]
    fn a_change_names_its_revision_and_writer() {
        let id = SpotifyId::from_raw(&[1; 16]).unwrap().to_base62().unwrap();
        let song = format!("spotify:track:{id}");
        let ops = plan(&rows(), PlaylistChange::Add(vec![song.clone()]), 100).unwrap();
        let change = envelope(&[1, 2, 3], ops, "fixture-user".into(), 100);
        let sent = wire::ListChanges::parse_from_bytes(&change.write_to_bytes().unwrap()).unwrap();
        assert_eq!(sent.base_revision(), [1, 2, 3]);
        assert_eq!(sent.deltas[0].info.user(), "fixture-user");
        let add = &sent.deltas[0].ops[0].add;
        assert!(sent.want_sync_result() && add.add_last());
        assert_eq!(
            (add.items[0].uri(), add.items[0].attributes.timestamp()),
            (&*song, 100)
        );
        for invalid in [
            "mpd:file.flac",
            "spotify:track:invalid",
            &format!("spotify:album:{id}"),
        ] {
            assert!(
                plan(&[], PlaylistChange::Add(vec![invalid.into()]), 1).is_err(),
                "{invalid}"
            );
        }
    }
}
