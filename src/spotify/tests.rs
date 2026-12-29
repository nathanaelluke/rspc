//! Requests as they are sent, to a server that answers with prepared replies.
use super::{
    client::{ApiError, Client},
    protocol::collection::{CollectionItem, PageResponse, WriteRequest},
    reads::{Search, SearchFor},
    *,
};
use crate::model::TrackInfo;
use librespot_core::SpotifyId;
use librespot_metadata::Track;
use librespot_protocol::{
    entity_extension_data::EntityExtensionData,
    extended_metadata::{BatchedEntityRequest, BatchedExtensionResponse, EntityExtensionDataArray},
    extension_kind::ExtensionKind,
    metadata as wire,
    playlist4_external::{Item, ListChanges, MetaItem, Op, SelectedListContent},
};
use protobuf::{EnumOrUnknown, Message, MessageField};
use std::time::Duration;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

/// The first line and the body of a request.
type Request = (String, Vec<u8>);

/// Answers one request with each of these replies.
async fn server(replies: Vec<(u16, Vec<u8>)>) -> (Client, JoinHandle<Vec<Request>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::of_server(format!("http://{}", listener.local_addr().unwrap()));
    let requests = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (status, reply) in replies {
            let stream = tokio::time::timeout(Duration::from_secs(5), listener.accept());
            let mut stream = BufReader::new(stream.await.unwrap().unwrap().0);
            let (mut first, mut length) = (String::new(), 0);
            stream.read_line(&mut first).await.unwrap();
            loop {
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                match line.trim().split_once(": ") {
                    Some(("content-length", value)) => length = value.parse().unwrap(),
                    Some(_) => {}
                    None => break,
                }
            }
            let mut body = vec![0; length];
            stream.read_exact(&mut body).await.unwrap();
            requests.push((first, body));
            let head = format!(
                "HTTP/1.1 {status} Test\r\nRetry-After: 120\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                reply.len()
            );
            let reply = [head.as_bytes(), &reply].concat();
            stream.write_all(&reply).await.unwrap();
        }
        requests
    });
    (client, requests)
}
fn bytes(message: &impl Message) -> Vec<u8> {
    message.write_to_bytes().unwrap()
}
fn id(byte: u8) -> String {
    let id = SpotifyId::from_raw(&[byte; 16]).unwrap();
    id.to_base62().unwrap()
}
fn uri(kind: &str, byte: u8) -> String {
    format!("spotify:{kind}:{}", id(byte))
}

/// A page of a collection with these entries.
fn saved(uris: &[&str]) -> (u16, Vec<u8>) {
    let item = |uri: &&str| CollectionItem {
        uri: (*uri).into(),
        added_at: 1,
        ..Default::default()
    };
    let page = PageResponse {
        items: uris.iter().map(item).collect(),
        ..Default::default()
    };
    (200, bytes(&page))
}
const DONE: (u16, Vec<u8>) = (200, Vec::new());
const BROKEN: (u16, Vec<u8>) = (503, Vec::new());

fn rows(uris: &[&str]) -> SelectedListContent {
    let mut list = SelectedListContent::new();
    list.set_length(uris.len() as i32);
    list.set_revision(vec![1]);
    let row = |uri: &&str| Item {
        uri: Some((*uri).into()),
        ..Default::default()
    };
    let contents = list.contents.mut_or_insert_default();
    contents.set_pos(0);
    contents.set_truncated(false);
    contents.items = uris.iter().map(row).collect();
    list
}
fn details(name: &str) -> MetaItem {
    let mut details = MetaItem::new();
    details
        .attributes
        .mut_or_insert_default()
        .set_name(name.into());
    details
}
fn ops((path, body): &Request) -> Vec<Op> {
    assert!(path.contains("/changes"), "{path}");
    let mut changes = ListChanges::parse_from_bytes(body).unwrap();
    assert_eq!(changes.deltas[0].info.user(), "fixture-user");
    std::mem::take(&mut changes.deltas[0].ops)
}

fn album() -> wire::Album {
    wire::Album {
        gid: Some(vec![2; 16]),
        name: Some("A saved release".into()),
        artist: vec![artist("Album artist")],
        ..Default::default()
    }
}
fn artist(name: &str) -> wire::Artist {
    wire::Artist {
        gid: Some(vec![3; 16]),
        name: Some(name.into()),
        ..Default::default()
    }
}
fn metadata(kind: ExtensionKind, uri: &str, message: &impl Message) -> (u16, Vec<u8>) {
    let any = protobuf::well_known_types::any::Any {
        value: bytes(message),
        ..Default::default()
    };
    let entry = EntityExtensionData {
        entity_uri: uri.into(),
        extension_data: MessageField::some(any),
        ..Default::default()
    };
    let group = EntityExtensionDataArray {
        extension_kind: EnumOrUnknown::new(kind),
        extension_data: vec![entry],
        ..Default::default()
    };
    let reply = BatchedExtensionResponse {
        extended_metadata: vec![group],
        ..Default::default()
    };
    (200, bytes(&reply))
}

#[tokio::test]
async fn only_reads_are_tried_again() {
    let secret = (503, b"private-account-details".to_vec());
    let (client, requests) = server(vec![secret.clone(), secret.clone(), DONE, secret]).await;
    client.read("/a", "", None).await.unwrap();
    let error = client.send("/b", "", None).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Spotify answered with HTTP 503 Service Unavailable"
    );
    requests.await.unwrap();

    let (client, requests) = server(vec![(429, Vec::new())]).await;
    let error = client.read("/a", "", None).await.unwrap_err();
    let Some(ApiError::Limited(wait)) = error.downcast_ref() else {
        panic!("{error}");
    };
    assert_eq!(wait.as_secs(), 120);
    requests.await.unwrap();
}

#[tokio::test]
async fn saving_changes_only_what_is_different() {
    use CollectionEdit::{Add, Remove, Toggle};
    for (kind, set) in [
        ("track", "collection"),
        ("album", "collection"),
        ("artist", "artist"),
    ] {
        let (old, new) = (uri(kind, 1), uri(kind, 2));
        let uris = [old.clone(), new.clone(), old.clone()];
        let unsaved: &[(&str, bool)] = &[(&new, false)];
        let gone: &[(&str, bool)] = &[(&old, true)];
        let both: &[(&str, bool)] = &[(&old, true), (&new, false)];
        for (edit, counts, changes) in [
            (Add, (1, 0), unsaved),
            (Remove, (0, 1), gone),
            (Toggle, (1, 1), both),
        ] {
            let (client, requests) = server(vec![saved(&[&old]), DONE]).await;
            let result = collection::edit(&client, &uris, edit).await.unwrap();
            assert_eq!(result, counts);
            let requests = requests.await.unwrap();
            assert!(requests[1].0.starts_with("POST /collection/v2/write "));
            let write = WriteRequest::parse_from_bytes(&requests[1].1).unwrap();
            assert_eq!((&*write.username, &*write.set), ("fixture-user", set));
            let items = write.items.iter();
            let items: Vec<_> = items.map(|item| (&*item.uri, item.is_removed)).collect();
            assert_eq!(items, changes);
            assert!(write.items[0].added_at > 1);
        }
        let (client, requests) = server(vec![saved(&[&old])]).await;
        let result = collection::edit(&client, &[old], Add).await.unwrap();
        assert_eq!(result, (0, 0));
        assert_eq!(requests.await.unwrap().len(), 1);
    }
    let client = Client::of_server("http://127.0.0.1:1".into());
    let invalid = ["spotify:track:invalid".to_owned()];
    assert!(collection::edit(&client, &invalid, Add).await.is_err());
}

#[tokio::test]
async fn failed_edits_are_sent_once() {
    let (client, requests) = server(vec![saved(&[]), BROKEN, saved(&[]), DONE]).await;
    let song = [uri("track", 1)];
    let add = || collection::edit(&client, &song, CollectionEdit::Add);
    assert!(add().await.is_err());
    assert_eq!(add().await.unwrap(), (1, 0));
    requests.await.unwrap();

    let (client, requests) = server(vec![(200, bytes(&rows(&[]))), BROKEN]).await;
    let change = PlaylistChange::Rename("New name".into());
    assert!(playlists::edit(&client, &id(8), change).await.is_err());
    let ops = ops(&requests.await.unwrap()[1]);
    let attributes = &ops[0].update_list_attributes.new_attributes;
    assert_eq!(attributes.values.name(), "New name");
}

#[tokio::test]
async fn saved_albums_exclude_liked_songs() {
    let (song, album_uri) = (uri("track", 1), uri("album", 2));
    let (client, requests) = server(vec![
        saved(&[&song, &album_uri]),
        metadata(ExtensionKind::ALBUM_V4, &album_uri, &album()),
    ])
    .await;
    let page = collection::saved_albums(&client, 0).await.unwrap();
    assert_eq!((page.total, &*page.items[0].name), (1, "A saved release"));
    assert!(page.items[0].added_at.is_some());
    // This one comes from memory.
    let again = collection::saved_albums(&client, 0).await.unwrap();
    assert_eq!(page, again);
    requests.await.unwrap();
}

#[tokio::test]
async fn a_repeated_cursor_is_an_error() {
    let page = PageResponse {
        next_page_token: "same-cursor".into(),
        ..Default::default()
    };
    let (client, requests) = server(vec![(200, bytes(&page)); 2]).await;
    assert!(collection::saved_tracks(&client, 0).await.is_err());
    requests.await.unwrap();
}

#[tokio::test]
async fn metadata_keeps_the_order_of_the_request() {
    let song = wire::Track {
        gid: Some(vec![1; 16]),
        name: Some("A song".into()),
        album: MessageField::some(album()),
        artist: vec![artist("Track artist")],
        ..Default::default()
    };
    let (known, gone) = (uri("track", 1), uri("track", 9));
    let reply = metadata(ExtensionKind::TRACK_V4, &known, &song);
    let (client, requests) = server(vec![reply]).await;
    let uris = [known.clone(), gone, known];
    for _ in 0..2 {
        let songs = catalog::many::<Track>(&client, &uris).await.unwrap();
        assert!(songs[1].is_none() && songs[2].is_some());
        let song = TrackInfo::from(songs[0].as_ref().unwrap());
        assert_eq!(song.artists, ["Track artist"]);
        assert_eq!(song.album_artists, ["Album artist"]);
    }
    let request = &requests.await.unwrap()[0].1;
    let request = BatchedEntityRequest::parse_from_bytes(request).unwrap();
    assert_eq!(request.entity_request.len(), 2);
}

#[tokio::test]
async fn the_older_search_is_tried_if_the_new_one_is_gone() {
    let gone = br#"{"errors": [{"message": "PersistedQueryNotFound"}]}"#.to_vec();
    let found = br#"{"data": {"searchV2": {"playlists": {"items": [{"data": {
        "uri": "spotify:playlist:one", "name": "A mix",
        "ownerV2": {"data": {"username": "owner"}}}}]}}}}"#;
    let search = Search {
        text: "one query".into(),
        kind: SearchFor::Everything,
        limit: 10,
    };
    for refusal in [(200, gone), (412, Vec::new())] {
        let (client, requests) = server(vec![refusal, (200, found.to_vec())]).await;
        let found = catalog::search(&client, &search).await.unwrap();
        assert_eq!(found.playlists[0].owner, "owner");
        assert!(found.artists.is_empty());
        let request: serde_json::Value =
            serde_json::from_slice(&requests.await.unwrap()[1].1).unwrap();
        assert_eq!(request["variables"]["searchTerm"], "one query");
    }
}

#[tokio::test]
async fn playlists_come_with_their_own_details() {
    let mut first = rows(&["spotify:playlist:first"]);
    first.set_length(2);
    let mut second = rows(&["spotify:playlist:second"]);
    second.contents.mut_or_insert_default().meta_items = vec![details("Second")];
    let (client, requests) = server(vec![(200, bytes(&first)), (200, bytes(&second))]).await;
    let rules = Default::default();
    let page = playlists::user_playlists(&client, 0, &rules).await.unwrap();
    let names: Vec<_> = page
        .items
        .iter()
        .map(|list| (&*list.id, &*list.name))
        .collect();
    assert_eq!(names, [("first", ""), ("second", "Second")]);
    requests.await.unwrap();
}

#[tokio::test]
async fn folders_can_be_excluded_with_everything_in_them() {
    let mut list = rows(&[
        "spotify:playlist:before",
        "spotify:start-group:one:A%2FB+%26%3D",
        "spotify:playlist:hidden",
        "spotify:start-group:two:Child",
        "spotify:playlist:nested",
        "spotify:end-group:two",
        "spotify:end-group:one",
        "spotify:playlist:gone",
        "spotify:playlist:after",
    ]);
    let mut gone = MetaItem::new();
    gone.set_status_code(403);
    let contents = list.contents.mut_or_insert_default();
    contents.meta_items = vec![MetaItem::new(); 9];
    contents.meta_items[7] = gone;
    let rules = crate::config::PlaylistExclusions {
        exclude_folders: vec!["A/B &=".into()],
        ..Default::default()
    };
    let (client, _) = server(vec![(200, bytes(&list))]).await;
    let page = playlists::user_playlists(&client, 0, &rules).await.unwrap();
    let ids: Vec<_> = page.items.iter().map(|list| &*list.id).collect();
    assert_eq!(ids, ["before", "after"]);
}

#[tokio::test]
async fn a_new_playlist_is_private_and_listed() {
    let empty = (200, bytes(&rows(&[])));
    let (client, requests) = server(vec![empty; 5]).await;
    let song = uri("track", 1);
    playlists::create(&client, "A mix", vec![song.clone()])
        .await
        .unwrap();
    let requests = requests.await.unwrap();
    let listed = &ops(&requests[2])[0].add.items[0];
    assert_eq!(listed.attributes.public, Some(false));
    let id = listed.uri().strip_prefix("spotify:playlist:").unwrap();
    assert!(requests[0].0.contains(&format!("/playlist/{id}/changes")));
    // Adding does not need the songs that are already there.
    assert!(requests[3].0.contains("length=1 "));
    let ops = ops(&requests[4]);
    assert!(ops[0].add.add_last());
    assert_eq!(ops[0].add.items[0].uri(), song);

    let client = Client::of_server("http://127.0.0.1:1".into());
    for invalid in ["mpd:file.flac", "spotify:track:invalid", &uri("album", 1)] {
        let created = playlists::create(&client, "A mix", vec![invalid.into()]).await;
        assert!(created.is_err(), "{invalid}");
    }
}

#[tokio::test]
async fn playlist_edits_name_the_rows_they_expect() {
    let list = rows(&["a", "b", "c", "d", "e", "f"]);
    let entries = |rows: &[(usize, &str)]| -> Vec<_> {
        rows.iter()
            .map(|(at, uri)| (*at, (*uri).to_owned()))
            .collect()
    };
    let edit = async |change| {
        let (client, requests) = server(vec![(200, bytes(&list)), DONE]).await;
        playlists::edit(&client, &id(8), change).await.unwrap();
        ops(&requests.await.unwrap()[1])
    };
    let removed = |op: &Op| (op.rem.from_index(), op.rem.length());
    // The last ones go first, so that the positions of the others stay valid.
    let remove = PlaylistChange::Remove(entries(&[(1, "b"), (2, "c"), (5, "f")]));
    let ops = edit(remove).await;
    assert_eq!(
        ops.iter().map(removed).collect::<Vec<_>>(),
        [(5, 1), (1, 2)]
    );
    let ops = edit(PlaylistChange::Move {
        entries: entries(&[(3, "d"), (1, "b")]),
        to: 0,
    })
    .await;
    assert_eq!((removed(&ops[0]), removed(&ops[1])), ((3, 1), (1, 1)));
    let moved: Vec<_> = ops[2].add.items.iter().map(|item| item.uri()).collect();
    assert_eq!((ops[2].add.from_index(), moved), (0, vec!["b", "d"]));

    // Nothing is sent if the playlist changed before or while it was read.
    let (client, _) = server(vec![(200, bytes(&list))]).await;
    let stale = PlaylistChange::Remove(entries(&[(1, "other")]));
    assert!(playlists::edit(&client, &id(8), stale).await.is_err());
    let mut first = rows(&["a"]);
    first.set_length(2);
    let mut second = rows(&["b"]);
    second.set_revision(vec![2]);
    let (client, requests) = server(vec![(200, bytes(&first)), (200, bytes(&second))]).await;
    let remove = PlaylistChange::Remove(Vec::new());
    assert!(playlists::edit(&client, &id(8), remove).await.is_err());
    requests.await.unwrap();
}
