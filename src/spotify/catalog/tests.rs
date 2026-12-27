//! Fixtures exercise the real catalog transport and protobuf codecs, without accounts.
use super::*;
use crate::spotify::reads::{Search, SearchFor};
use collection::CollectionEdit;
use librespot_protocol::{
    entity_extension_data::EntityExtensionData, extended_metadata as extended,
    extension_kind::ExtensionKind, metadata as wire,
};
use protobuf::{EnumOrUnknown, Message, MessageField};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

const EVERYTHING: Window = Window {
    offset: 0,
    limit: 100,
};

struct Request {
    path: String,
    body: Vec<u8>,
}

#[tokio::test]
async fn toggling_tracks_sends_each_membership_change_in_one_write() {
    use crate::spotify::protocol::collection::{CollectionItem, PageResponse, WriteRequest};
    let liked = uri("track", 1);
    let unliked = uri("track", 2);
    let before = PageResponse {
        items: vec![CollectionItem {
            uri: liked.clone(),
            added_at: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (client, task) = server(vec![
        (200, before.write_to_bytes().unwrap()),
        (200, Vec::new()),
    ])
    .await;
    assert_eq!(
        collection::edit_tracks(
            &client,
            &[liked.clone(), unliked.clone(), liked.clone()],
            CollectionEdit::Toggle
        )
        .await
        .unwrap(),
        (1, 1)
    );
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 2);
    let write = WriteRequest::parse_from_bytes(&requests[1].body).unwrap();
    assert_eq!(
        write
            .items
            .iter()
            .map(|item| (item.uri.as_str(), item.is_removed))
            .collect::<Vec<_>>(),
        vec![(liked.as_str(), true), (unliked.as_str(), false)]
    );
}

#[tokio::test]
async fn liking_again_keeps_the_addition_date() {
    use crate::spotify::protocol::collection::{CollectionItem, PageResponse, WriteRequest};
    let old = uri("track", 1);
    let new = uri("track", 2);
    let old_entry = CollectionItem {
        uri: old.clone(),
        added_at: 1,
        ..Default::default()
    };
    let before = PageResponse {
        items: vec![old_entry.clone()],
        ..Default::default()
    };
    let after = PageResponse {
        items: vec![
            old_entry,
            CollectionItem {
                uri: new.clone(),
                added_at: 2,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (client, task) = server(vec![
        (200, before.write_to_bytes().unwrap()),
        (200, Vec::new()),
        (200, after.write_to_bytes().unwrap()),
    ])
    .await;
    assert_eq!(
        add_tracks(&client, &[old, new.clone(), new.clone()])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        add_tracks(&client, std::slice::from_ref(&new))
            .await
            .unwrap(),
        0
    );
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].path.starts_with("POST /collection/v2/write "));
    let write = WriteRequest::parse_from_bytes(&requests[1].body).unwrap();
    assert_eq!(write.username, "fixture-user");
    assert_eq!(write.set, "collection");
    assert!(uuid::Uuid::parse_str(&write.client_update_id).is_ok());
    assert_eq!(write.items.len(), 1);
    assert_eq!(write.items[0].uri, new);
    assert!(!write.items[0].is_removed);
    assert!(write.items[0].added_at > 2);
}

#[tokio::test]
async fn unliking_tracks_sends_tombstones_and_preserves_other_likes() {
    use crate::spotify::protocol::collection::{CollectionItem, PageResponse, WriteRequest};
    let removed = uri("track", 1);
    let kept = uri("track", 2);
    let entry = |uri: String, is_removed| CollectionItem {
        uri,
        added_at: 1,
        is_removed,
        ..Default::default()
    };
    let (client, task) = server(vec![
        (
            200,
            PageResponse {
                items: vec![entry(removed.clone(), false), entry(kept.clone(), false)],
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
        ),
        (200, Vec::new()),
        (
            200,
            PageResponse {
                items: vec![entry(removed.clone(), true), entry(kept.clone(), false)],
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
        ),
    ])
    .await;
    assert_eq!(
        remove_tracks(
            &client,
            &[removed.clone(), removed.clone(), uri("track", 3)]
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        remove_tracks(&client, std::slice::from_ref(&removed))
            .await
            .unwrap(),
        0
    );
    assert_eq!(add_tracks(&client, &[kept]).await.unwrap(), 0);
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].path.starts_with("POST /collection/v2/write "));
    let write = WriteRequest::parse_from_bytes(&requests[1].body).unwrap();
    assert_eq!(write.set, "collection");
    assert_eq!(write.items.len(), 1);
    assert_eq!(write.items[0].uri, removed);
    assert!(write.items[0].is_removed);
    assert!(write.items[0].added_at > 1);
}

#[tokio::test]
async fn albums_and_artists_can_be_removed() {
    use crate::spotify::protocol::collection::{
        CollectionItem, PageRequest, PageResponse, WriteRequest,
    };
    for (kind, set) in [("album", "collection"), ("artist", "artist")] {
        let target = uri(kind, 1);
        let unrelated = uri("track", 2);
        let entry = |uri: String, is_removed| CollectionItem {
            uri,
            is_removed,
            added_at: 1,
            ..Default::default()
        };
        let page = |removed: Option<bool>| {
            PageResponse {
                items: std::iter::once(entry(unrelated.clone(), false))
                    .chain(removed.map(|removed| entry(target.clone(), removed)))
                    .collect(),
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap()
        };
        let (client, task) = server(vec![
            (200, page(None)),
            (200, Vec::new()),
            (200, page(Some(false))),
            (200, Vec::new()),
            (200, page(Some(true))),
        ])
        .await;
        assert_eq!(
            collection::update_saved(&client, &target, CollectionEdit::Add)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            collection::update_saved(&client, &target, CollectionEdit::Add)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            collection::update_saved(&client, &target, CollectionEdit::Remove)
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            collection::update_saved(&client, &target, CollectionEdit::Remove)
                .await
                .unwrap(),
            0
        );
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 5);
        for index in [0, 2, 4] {
            assert_eq!(
                PageRequest::parse_from_bytes(&requests[index].body)
                    .unwrap()
                    .set,
                set
            );
        }
        for (index, remove) in [(1, false), (3, true)] {
            let write = WriteRequest::parse_from_bytes(&requests[index].body).unwrap();
            assert_eq!(write.set, set);
            assert_eq!(write.items.len(), 1);
            assert_eq!(write.items[0].uri, target);
            assert_eq!(write.items[0].is_removed, remove);
        }
    }
}

#[tokio::test]
async fn failed_album_and_artist_writes_are_not_retried() {
    use crate::spotify::protocol::collection::PageResponse;
    for kind in ["album", "artist"] {
        let (client, task) = server(vec![
            (200, PageResponse::default().write_to_bytes().unwrap()),
            (503, b"temporarily unavailable".to_vec()),
            (200, Vec::new()),
        ])
        .await;
        let target = uri(kind, 1);
        assert!(
            collection::update_saved(&client, &target, CollectionEdit::Add)
                .await
                .is_err()
        );
        assert_eq!(
            collection::update_saved(&client, &target, CollectionEdit::Add)
                .await
                .unwrap(),
            1
        );
        assert_eq!(task.await.unwrap().len(), 3);
    }
}

#[tokio::test]
async fn library_writes_reject_invalid_ids_early() {
    let client = Client::fixture("http://127.0.0.1:1".into());
    for uri in [
        "mpd:file.flac",
        "spotify:album:invalid",
        "spotify:artist:invalid",
    ] {
        assert!(
            collection::update_saved(&client, uri, CollectionEdit::Add)
                .await
                .is_err()
        );
        assert!(
            collection::update_saved(&client, uri, CollectionEdit::Remove)
                .await
                .is_err()
        );
    }
    for (uris, expected) in [
        (
            vec!["mpd:file.flac".into()],
            "Only songs from Spotify can be liked",
        ),
        (
            vec!["spotify:track:invalid".into()],
            "Invalid Spotify track ID",
        ),
        (Vec::new(), "No songs selected"),
    ] {
        for remove in [false, true] {
            let result = if remove {
                remove_tracks(&client, &uris).await
            } else {
                add_tracks(&client, &uris).await
            };
            let error = result.unwrap_err();
            assert!(error.to_string().contains(expected), "{error:#}");
        }
    }
}

#[tokio::test]
async fn a_failed_like_is_not_retried() {
    use crate::spotify::protocol::collection::PageResponse;
    let (client, task) = server(vec![
        (200, PageResponse::default().write_to_bytes().unwrap()),
        (503, b"temporarily unavailable".to_vec()),
        (200, Vec::new()),
    ])
    .await;
    let uris = vec![uri("track", 1)];
    assert!(add_tracks(&client, &uris).await.is_err());
    assert_eq!(add_tracks(&client, &uris).await.unwrap(), 1);
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].path.starts_with("POST /collection/v2/write "));
    assert!(requests[2].path.starts_with("POST /collection/v2/write "));
}

#[tokio::test]
async fn a_failed_unlike_is_not_retried() {
    use crate::spotify::protocol::collection::{CollectionItem, PageResponse};
    let track = uri("track", 1);
    let (client, task) = server(vec![
        (
            200,
            PageResponse {
                items: vec![CollectionItem {
                    uri: track.clone(),
                    added_at: 1,
                    ..Default::default()
                }],
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap(),
        ),
        (503, b"temporarily unavailable".to_vec()),
        (200, Vec::new()),
    ])
    .await;
    let uris = vec![track];
    assert!(remove_tracks(&client, &uris).await.is_err());
    assert_eq!(remove_tracks(&client, &uris).await.unwrap(), 1);
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].path.starts_with("POST /collection/v2/write "));
    assert!(requests[2].path.starts_with("POST /collection/v2/write "));
}
fn playlist_page(
    total: i32,
    revision: u8,
    rows: &[&str],
) -> librespot_protocol::playlist4_external::SelectedListContent {
    use librespot_protocol::playlist4_external::{Item, ListItems, SelectedListContent};
    SelectedListContent {
        length: Some(total),
        revision: Some(vec![revision]),
        contents: MessageField::some(ListItems {
            pos: Some(0),
            truncated: Some(rows.len() < (total as usize)),
            items: rows
                .iter()
                .map(|uri| Item {
                    uri: Some((*uri).into()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn rootlist_metadata_stays_aligned() {
    use librespot_protocol::playlist4_external::{ListAttributes, MetaItem};
    let first = playlist_page(2, 1, &["spotify:playlist:first"]);
    let mut second = playlist_page(2, 1, &["spotify:playlist:second"]);
    second
        .contents
        .mut_or_insert_default()
        .meta_items
        .push(MetaItem {
            attributes: MessageField::some(ListAttributes {
                name: Some("Second playlist".into()),
                ..Default::default()
            }),
            ..Default::default()
        });
    let (client, task) = server(vec![
        (200, first.write_to_bytes().unwrap()),
        (200, second.write_to_bytes().unwrap()),
    ])
    .await;
    let result = playlists::user_playlists(&client, EVERYTHING, &Default::default())
        .await
        .unwrap();
    assert_eq!(result.items[0].id, "first");
    assert_eq!(result.items[0].name, "");
    assert_eq!(result.items[1].name, "Second playlist");
    assert_eq!(task.await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_new_playlist_is_private_and_listed() {
    use librespot_protocol::playlist4_external::ListChanges;
    let empty = playlist_page(0, 1, &[]).write_to_bytes().unwrap();
    let (client, task) = server(vec![(200, empty); 4]).await;
    playlists::create_with(&client, "A mix", Vec::new())
        .await
        .unwrap();
    playlists::user_playlists(&client, EVERYTHING, &Default::default())
        .await
        .unwrap();
    let requests = task.await.unwrap();
    let root = ListChanges::parse_from_bytes(&requests[2].body).unwrap();
    let item = &root.deltas[0].ops[0].add.items[0];
    let id = item.uri().strip_prefix("spotify:playlist:").unwrap();
    let changes = format!("/playlist/{id}/changes");
    assert!(requests[0].path.contains(&changes));
    assert_eq!(item.attributes.public, Some(false));
    assert!(requests[3].path.contains("/rootlist?"));
}

#[tokio::test]
async fn adding_to_a_large_playlist_reads_only_its_header() {
    use librespot_protocol::playlist4_external::ListChanges;
    let first = playlist_page(5000, 1, &["fixture-existing"]);
    let (client, task) = server(vec![
        (200, first.write_to_bytes().unwrap()),
        (200, first.write_to_bytes().unwrap()),
    ])
    .await;
    let id = librespot_core::SpotifyId::from_raw(&[8; 16])
        .unwrap()
        .to_base62()
        .unwrap();
    playlists::edit(
        &client,
        &id,
        crate::spotify::PlaylistChange::Add {
            uris: vec![uri("track", 1)],
            position: Some(5000),
        },
    )
    .await
    .unwrap();
    let requests = task.await.unwrap();
    assert!(requests[0].path.contains("length=1 "));
    let change = ListChanges::parse_from_bytes(&requests[1].body).unwrap();
    assert_eq!(change.deltas[0].ops[0].add.from_index(), 5000);
    assert_eq!(change.deltas[0].ops[0].add.items.len(), 1);
}

#[tokio::test]
async fn a_revision_change_between_pages_prevents_an_edit() {
    let first = playlist_page(2, 1, &["fixture-one"]);
    let second = playlist_page(2, 2, &["fixture-two"]);
    let (client, task) = server(vec![
        (200, first.write_to_bytes().unwrap()),
        (200, second.write_to_bytes().unwrap()),
    ])
    .await;
    let id = librespot_core::SpotifyId::from_raw(&[8; 16])
        .unwrap()
        .to_base62()
        .unwrap();
    assert!(
        playlists::edit(&client, &id, crate::spotify::PlaylistChange::Clear)
            .await
            .is_err()
    );
    let requests = task.await.unwrap();
    assert!(
        requests
            .iter()
            .all(|request| request.path.starts_with("GET "))
    );
}
async fn add_tracks(client: &Client, uris: &[String]) -> anyhow::Result<usize> {
    let (added, removed) = collection::edit_tracks(client, uris, CollectionEdit::Add).await?;
    assert_eq!(removed, 0);
    Ok(added)
}
async fn remove_tracks(client: &Client, uris: &[String]) -> anyhow::Result<usize> {
    let (added, removed) = collection::edit_tracks(client, uris, CollectionEdit::Remove).await?;
    assert_eq!(added, 0);
    Ok(removed)
}
async fn server(replies: Vec<(u16, Vec<u8>)>) -> (Client, tokio::task::JoinHandle<Vec<Request>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::fixture(format!("http://{}", listener.local_addr().unwrap()));
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, body) in replies {
            let (stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut stream = BufReader::new(stream);
            let mut request_line = String::new();
            stream.read_line(&mut request_line).await.unwrap();
            let mut length = 0;
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((header, value)) = line.trim().split_once(':')
                    && header.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes).await.unwrap();
            requests.push(Request {
                path: request_line,
                body: bytes,
            });
            stream
                .get_mut()
                .write_all(
                    format!(
                        "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            stream.get_mut().write_all(&body).await.unwrap();
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(650), listener.accept())
                .await
                .is_err(),
            "unexpected extra catalog request"
        );
        requests
    });
    (client, task)
}
fn album_message() -> wire::Album {
    wire::Album {
        gid: Some(vec![2; 16]),
        name: Some("A saved release".into()),
        date: MessageField::some(wire::Date {
            year: Some(2025),
            ..Default::default()
        }),
        artist: vec![wire::Artist {
            gid: Some(vec![3; 16]),
            name: Some("Album artist".into()),
            ..Default::default()
        }],
        ..Default::default()
    }
}
fn uri(kind: &str, byte: u8) -> String {
    format!(
        "spotify:{kind}:{}",
        librespot_core::SpotifyId::from_raw(&[byte; 16])
            .unwrap()
            .to_base62()
            .unwrap()
    )
}
fn metadata(kind: ExtensionKind, uri: String, message: impl Message) -> Vec<u8> {
    extended::BatchedExtensionResponse {
        extended_metadata: vec![extended::EntityExtensionDataArray {
            extension_kind: EnumOrUnknown::new(kind),
            extension_data: vec![EntityExtensionData {
                entity_uri: uri,
                extension_data: MessageField::some(protobuf::well_known_types::any::Any {
                    value: message.write_to_bytes().unwrap(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
    .write_to_bytes()
    .unwrap()
}
#[tokio::test]
async fn parallel_metadata_reads_share_a_batch_and_keep_input_order() {
    let song = wire::Track {
        gid: Some(vec![1; 16]),
        name: Some("A song".into()),
        duration: Some(5000),
        album: MessageField::some(album_message()),
        artist: vec![wire::Artist {
            gid: Some(vec![4; 16]),
            name: Some("Track artist".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let id = uri("track", 1);
    let (client, task) = server(vec![(
        200,
        metadata(ExtensionKind::TRACK_V4, id.clone(), song),
    )])
    .await;
    let ids = vec![id.clone(), uri("track", 9), id];
    let (a, b) = tokio::join!(
        entities::many::<Track>(&client, &ids),
        entities::many::<Track>(&client, &ids)
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.len(), 3);
    assert!(a[1].is_none());
    assert!(std::sync::Arc::ptr_eq(
        a[0].as_ref().unwrap(),
        a[2].as_ref().unwrap()
    ));
    assert!(std::sync::Arc::ptr_eq(
        a[0].as_ref().unwrap(),
        b[0].as_ref().unwrap()
    ));
    let song = TrackInfo::from(a[0].as_deref().unwrap());
    assert_eq!(song.artists, ["Track artist"]);
    assert_eq!(song.album_artists, ["Album artist"]);
    let requests = task.await.unwrap();
    assert!(requests[0].path.contains("/extended-metadata/"));
    let decoded = extended::BatchedEntityRequest::parse_from_bytes(&requests[0].body).unwrap();
    assert_eq!(decoded.entity_request.len(), 2);
}
#[tokio::test]
async fn saved_albums_exclude_liked_tracks() {
    use crate::spotify::protocol::collection::{CollectionItem, PageResponse};
    let album = uri("album", 2);
    let collection = PageResponse {
        items: vec![
            CollectionItem {
                uri: uri("track", 1),
                added_at: 10,
                ..Default::default()
            },
            CollectionItem {
                uri: album.clone(),
                added_at: 20,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (client, task) = server(vec![
        (200, collection.write_to_bytes().unwrap()),
        (
            200,
            metadata(ExtensionKind::ALBUM_V4, album, album_message()),
        ),
    ])
    .await;
    let page = collection::saved_albums(&client, EVERYTHING).await.unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.items[0].name, "A saved release");
    assert!(page.items[0].added_at.is_some());
    let repeated = collection::saved_albums(&client, EVERYTHING).await.unwrap();
    assert_eq!(page, repeated);
    assert_eq!(task.await.unwrap().len(), 2);
}
#[tokio::test]
async fn a_repeated_cursor_is_an_error() {
    use crate::spotify::protocol::collection::PageResponse;
    let page = PageResponse {
        next_page_token: "same-cursor".into(),
        ..Default::default()
    }
    .write_to_bytes()
    .unwrap();
    let (client, task) = server(vec![(200, page.clone()), (200, page)]).await;
    assert!(collection::saved_tracks(&client, EVERYTHING).await.is_err());
    assert_eq!(task.await.unwrap().len(), 2);
}
#[tokio::test]
async fn search_categories_share_one_response_and_keep_owner_identity() {
    let body = serde_json::json!({"data":{"searchV2":{"playlists":{"totalCount":1,"items":[{"data":{"uri":"spotify:playlist:fixture","name":"An owner's mix","ownerV2":{"data":{"username":"fixture-owner","name":"A curator"}}}}]},"artists":{"totalCount":0,"items":[]}}}});
    let (client, task) = server(vec![(200, serde_json::to_vec(&body).unwrap())]).await;
    let query = |kind| Search {
        text: "one query".into(),
        kind,
        limit: 10,
    };
    let playlists = query(SearchFor::Playlists);
    let everything = query(SearchFor::Everything);
    let (a, b) = tokio::join!(
        search::search(&client, &playlists),
        search::search(&client, &everything)
    );
    assert_eq!(a.unwrap().playlists[0].owner, "fixture-owner");
    let everything = b.unwrap();
    assert_eq!(everything.playlists.len(), 1);
    assert!(everything.artists.is_empty());
    let captured = task.await.unwrap();
    let request: serde_json::Value = serde_json::from_slice(&captured[0].body).unwrap();
    assert_eq!(request["operationName"], "searchDesktop");
}
#[tokio::test]
async fn a_failed_playlist_write_is_sent_once() {
    use librespot_protocol::playlist4_external::{ListChanges, ListItems, SelectedListContent};
    let current = SelectedListContent {
        revision: Some(vec![1, 2, 3]),
        length: Some(0),
        contents: MessageField::some(ListItems {
            pos: Some(0),
            truncated: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (client, task) = server(vec![
        (200, current.write_to_bytes().unwrap()),
        (503, Vec::new()),
    ])
    .await;
    let id = librespot_core::SpotifyId::from_raw(&[8; 16])
        .unwrap()
        .to_base62()
        .unwrap();
    assert!(
        playlists::edit(
            &client,
            &id,
            crate::spotify::PlaylistChange::Rename("New name".into())
        )
        .await
        .is_err()
    );
    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].path.contains("/changes"));
    let sent = ListChanges::parse_from_bytes(&requests[1].body).unwrap();
    assert_eq!(sent.base_revision(), [1, 2, 3]);
    assert_eq!(
        sent.deltas[0].ops[0]
            .update_list_attributes
            .new_attributes
            .values
            .name(),
        "New name"
    );
}
