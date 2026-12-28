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
    let mut chosen = BTreeMap::new();
    for (position, uri) in entries {
        let item = rows
            .get(position)
            .filter(|item| item.uri() == uri)
            .context("Someone changed the playlist. Open it again first")?;
        ensure!(
            chosen.insert(position, item.clone()).is_none(),
            "A playlist position was selected twice"
        );
    }
    Ok(chosen)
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
fn plan(rows: &[Item], length: usize, change: PlaylistChange, now: i64) -> Result<Vec<wire::Op>> {
    match change {
        PlaylistChange::Rename(name) => Ok(vec![rename(&name)]),
        PlaylistChange::Clear => {
            if rows.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![deletion(0, rows.to_vec())?])
            }
        }
        PlaylistChange::Add { uris, position } => {
            ensure!(
                position.is_none_or(|at| at <= length),
                "The playlist has no such position"
            );
            let items = new_items(uris, now)?;
            if items.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![insertion(items, position)?])
            }
        }
        PlaylistChange::Replace { uris } => {
            let items = new_items(uris, now)?;
            let mut operations = Vec::new();
            if !rows.is_empty() {
                operations.push(deletion(0, rows.to_vec())?);
            }
            if !items.is_empty() {
                operations.push(insertion(items, Some(0))?);
            }
            Ok(operations)
        }
        PlaylistChange::Remove { entries } => removals(&selected(rows, entries)?),
        PlaylistChange::Move { entries, to } => {
            let chosen = selected(rows, entries)?;
            ensure!(
                to <= rows.len() - chosen.len(),
                "The playlist has no such position"
            );
            let mut operations = removals(&chosen)?;
            if !chosen.is_empty() {
                operations.push(insertion(chosen.into_values().collect(), Some(to))?);
            }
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
    match &change {
        PlaylistChange::Add { uris, position } => {
            for uri in uris {
                validate_uri(uri)?;
            }
            if uris.is_empty() && position.is_none() {
                return Ok(());
            }
        }
        PlaylistChange::Replace { uris } => {
            for uri in uris {
                validate_uri(uri)?;
            }
        }
        PlaylistChange::Remove { entries } | PlaylistChange::Move { entries, .. }
            if entries.is_empty() =>
        {
            return Ok(());
        }
        _ => {}
    }
    let _edit = client.playlists.edits.lock().await;
    edit_locked(client, id, change).await
}
async fn edit_locked(client: &Client, id: &str, change: PlaylistChange) -> Result<()> {
    let invalidate_root = matches!(change, PlaylistChange::Rename(_));
    let target = Target::Playlist(id);
    let current = if matches!(
        &change,
        PlaylistChange::Add { .. } | PlaylistChange::Rename(_)
    ) {
        super::fetch(
            client,
            target,
            request::Window {
                offset: 0,
                limit: 1,
            },
        )
        .await?
    } else {
        complete(client, target).await?
    };
    let now = chrono::Utc::now().timestamp_millis();
    let operations = plan(
        &current.contents.items,
        current.length().max(0) as usize,
        change,
        now,
    )?;
    if !operations.is_empty() {
        send(
            client,
            target,
            &envelope(current.revision(), operations, client.username(), now),
            invalidate_root,
        )
        .await?;
    }
    Ok(())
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
    let added = edit_locked(
        client,
        &id,
        PlaylistChange::Add {
            uris,
            position: None,
        },
    )
    .await;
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
    #[test]
    fn moves_validate_positions_and_preserve_existing_attributes() {
        let original = rows();
        let operations = plan(
            &original,
            original.len(),
            PlaylistChange::Move {
                entries: vec![(3, "fixture-3".into()), (1, "fixture-1".into())],
                to: 0,
            },
            99,
        )
        .unwrap();
        assert_eq!(operations[0].rem.from_index(), 3);
        assert_eq!(operations[1].rem.from_index(), 1);
        assert_eq!(
            operations[2].add.items,
            [original[1].clone(), original[3].clone()]
        );
        assert!(
            plan(
                &original,
                original.len(),
                PlaylistChange::Remove {
                    entries: vec![(2, "stale".into())]
                },
                99
            )
            .is_err()
        );
        assert!(
            plan(
                &original,
                original.len(),
                PlaylistChange::Move {
                    entries: vec![(1, "fixture-1".into()), (1, "fixture-1".into())],
                    to: 0
                },
                99
            )
            .is_err()
        );
    }
    #[test]
    fn adjacent_deletions_are_merged() {
        let changes = plan(
            &rows(),
            6,
            PlaylistChange::Remove {
                entries: vec![
                    (1, "fixture-1".into()),
                    (2, "fixture-2".into()),
                    (5, "fixture-5".into()),
                ],
            },
            99,
        )
        .unwrap();
        assert_eq!(changes.len(), 2);
        assert_eq!(
            (changes[0].rem.from_index(), changes[0].rem.length()),
            (5, 1)
        );
        assert_eq!(
            (changes[1].rem.from_index(), changes[1].rem.length()),
            (1, 2)
        );
    }
    #[test]
    fn the_wire_transaction_keeps_the_base_revision_and_writer() {
        let ops = plan(&rows(), 6, PlaylistChange::Clear, 100).unwrap();
        let change = envelope(&[1, 2, 3], ops, "fixture-user".into(), 100);
        let parsed =
            wire::ListChanges::parse_from_bytes(&change.write_to_bytes().unwrap()).unwrap();
        assert_eq!(parsed.base_revision(), [1, 2, 3]);
        assert_eq!(parsed.deltas[0].info.user(), "fixture-user");
        assert_eq!(parsed.deltas[0].ops[0].rem.length(), 6);
        assert!(parsed.want_sync_result());
    }

    fn uri(kind: &str, value: u8) -> String {
        format!(
            "spotify:{kind}:{}",
            SpotifyId::from_raw(&[value; 16])
                .unwrap()
                .to_base62()
                .unwrap()
        )
    }

    #[test]
    fn replacement_is_one_checked_revision() {
        let original = rows();
        let uris = vec![uri("track", 1), uri("episode", 2), uri("track", 1)];
        let operations = plan(
            &original,
            original.len(),
            PlaylistChange::Replace { uris: uris.clone() },
            100,
        )
        .unwrap();
        let change = envelope(&[1, 2, 3], operations, "fixture-user".into(), 100);
        let parsed =
            wire::ListChanges::parse_from_bytes(&change.write_to_bytes().unwrap()).unwrap();
        assert_eq!(parsed.base_revision(), [1, 2, 3]);
        assert_eq!(parsed.deltas.len(), 1);
        assert_eq!(parsed.deltas[0].info.user(), "fixture-user");
        assert!(parsed.want_sync_result());
        let operations = &parsed.deltas[0].ops;
        assert_eq!(operations.len(), 2);
        assert_eq!(operations[0].kind(), Kind::REM);
        assert_eq!(operations[0].rem.from_index(), 0);
        assert_eq!(operations[0].rem.length(), original.len() as i32);
        assert_eq!(operations[0].rem.items, original);
        assert_eq!(operations[1].kind(), Kind::ADD);
        assert_eq!(operations[1].add.from_index(), 0);
        assert_eq!(
            operations[1]
                .add
                .items
                .iter()
                .map(Item::uri)
                .collect::<Vec<_>>(),
            uris
        );
        assert!(
            operations[1]
                .add
                .items
                .iter()
                .all(|item| item.attributes.timestamp() == 100)
        );
        let mut applied = original;
        let removal = &operations[0].rem;
        applied.drain(
            removal.from_index() as usize..(removal.from_index() + removal.length()) as usize,
        );
        let addition = &operations[1].add;
        let at = addition.from_index() as usize;
        applied.splice(at..at, addition.items.clone());
        assert_eq!(applied.iter().map(Item::uri).collect::<Vec<_>>(), uris);
    }

    #[test]
    fn replacement_handles_empty_sources_and_destinations() {
        let original = rows();
        let cleared = plan(
            &original,
            original.len(),
            PlaylistChange::Replace { uris: vec![] },
            100,
        )
        .unwrap();
        assert_eq!(cleared.len(), 1);
        assert_eq!(cleared[0].kind(), Kind::REM);
        assert_eq!(cleared[0].rem.items, original);
        let track = uri("track", 1);
        let inserted = plan(
            &[],
            0,
            PlaylistChange::Replace {
                uris: vec![track.clone()],
            },
            100,
        )
        .unwrap();
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].kind(), Kind::ADD);
        assert_eq!(inserted[0].add.from_index(), 0);
        assert_eq!(inserted[0].add.items[0].uri(), track);
        assert!(
            plan(&[], 0, PlaylistChange::Replace { uris: vec![] }, 100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn replacement_rejects_invalid_uris() {
        let original = rows();
        for invalid in [
            "mpd:file.flac".into(),
            "spotify:track:invalid".into(),
            uri("album", 2),
            uri("artist", 2),
        ] {
            let result = plan(
                &original,
                original.len(),
                PlaylistChange::Replace {
                    uris: vec![uri("track", 1), invalid.clone()],
                },
                100,
            );
            assert!(result.is_err(), "{invalid}");
            assert_eq!(original, rows());
        }
    }
}
