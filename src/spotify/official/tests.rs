//! The official API against a small copy of Spotify that keeps to the
//! documented limits.
use super::{Api, account::Approval, login::Login};
use crate::{
    config::PlaylistExclusions,
    spotify::{ApiError, PlaylistChange, catalog::collection::CollectionEdit},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

const CLIENT: &str = "0123456789abcdef0123456789abcdef";

/// 22 characters, like the real ones.
fn id(name: impl std::fmt::Display) -> String {
    format!("{name:0>22}")
}
fn track(name: impl std::fmt::Display) -> String {
    format!("spotify:track:{}", id(name))
}

#[derive(Default)]
struct Spotify {
    /// Newest first, with the time of saving.
    liked: Vec<(String, String)>,
    /// Name and number of songs.
    albums: Vec<(String, usize)>,
    artists: HashSet<String>,
    playlists: Vec<(String, Vec<String>)>,
    version: usize,
    /// What was asked, without the parts that never matter.
    log: Vec<String>,
    /// Answers to give instead of the next ones.
    refuse: Vec<(u16, Option<u64>, Value)>,
    access: String,
    refresh: String,
    refreshes: usize,
    /// How long the answer to a sign-in takes.
    delay: Duration,
    clock: usize,
}

fn song(uri: &str) -> Value {
    let id = uri.rsplit(':').next().unwrap();
    json!({
        "id": id, "uri": uri, "type": "track", "name": format!("Song {id}"), "duration_ms": 1000,
        "artists": [{"id": id, "uri": format!("spotify:artist:{id}"), "name": "Artist", "href": ""}],
        "album": {"id": id, "uri": format!("spotify:album:{id}"), "name": "Album", "images": [],
            "artists": [], "release_date": "2026-05-04", "album_type": "album", "total_tracks": 1},
        "track_number": 1, "disc_number": 1, "explicit": false, "available_markets": ["DE"],
    })
}

impl Spotify {
    fn album(&self, name: &str) -> Value {
        let count = self
            .albums
            .iter()
            .find(|(other, _)| other == name)
            .unwrap()
            .1;
        json!({
            "id": id(name), "uri": format!("spotify:album:{}", id(name)), "name": name,
            "artists": [], "images": [], "release_date": "2026", "total_tracks": count,
            "tracks": Self::page(&self.album_songs(name), 0, 50),
        })
    }
    fn album_songs(&self, name: &str) -> Vec<Value> {
        let count = self
            .albums
            .iter()
            .find(|(other, _)| other == name)
            .unwrap()
            .1;
        (0..count)
            .map(|i| {
                let mut song = song(&track(format!("{name}{i}")));
                song.as_object_mut().unwrap().remove("album");
                song
            })
            .collect()
    }
    fn page(items: &[Value], offset: usize, limit: usize) -> Value {
        let end = (offset + limit).min(items.len());
        json!({
            "items": items.get(offset..end).unwrap_or_default(),
            "total": items.len(), "limit": limit, "offset": offset,
            "next": (end < items.len()).then_some("https://api.spotify.com/v1/next"),
        })
    }

    fn token(&mut self, form: &HashMap<String, String>) -> (u16, Value) {
        assert_eq!(form["client_id"], CLIENT);
        if form["grant_type"] == "refresh_token" {
            if form["refresh_token"] != self.refresh {
                return (400, json!({"error": "invalid_grant"}));
            }
        } else {
            assert_eq!(form["code"], "the-code");
            assert!(form["code_verifier"].len() >= 43);
            assert!(form["redirect_uri"].ends_with("/callback"));
        }
        self.refreshes += 1;
        self.access = format!("access{}", self.refreshes);
        self.refresh = format!("refresh{}", self.refreshes);
        (
            200,
            json!({"access_token": self.access, "refresh_token": self.refresh,
                "token_type": "Bearer", "expires_in": 3600}),
        )
    }

    fn answer(
        &mut self,
        method: &str,
        path: &str,
        query: &HashMap<String, String>,
        body: &Value,
    ) -> (u16, Value) {
        let number = |name: &str, default: usize| {
            query
                .get(name)
                .map_or(default, |value| value.parse().unwrap())
        };
        let (offset, limit) = (number("offset", 0), number("limit", 20));
        let allowed = |most: usize| assert!((1..=most).contains(&limit), "{path}: limit {limit}");
        let uris: Vec<_> = query
            .get("uris")
            .map(|uris| uris.split(',').map(str::to_owned).collect())
            .unwrap_or_default();
        assert!(uris.len() <= 40);
        let parts: Vec<_> = path.split('/').collect();
        match (method, parts.as_slice()) {
            ("GET", ["me"]) => (200, json!({"id": "listener"})),
            ("GET", ["me", "tracks"]) => {
                allowed(50);
                let rows: Vec<_> = self
                    .liked
                    .iter()
                    .map(|(at, uri)| json!({"added_at": at, "track": song(uri)}))
                    .collect();
                (200, Self::page(&rows, offset, limit))
            }
            ("GET", ["me", "albums"]) => {
                allowed(50);
                let rows: Vec<_> = self
                    .albums
                    .iter()
                    .map(|(name, _)| json!({"added_at": "2026-01-01T00:00:00Z", "album": self.album(name)}))
                    .collect();
                (200, Self::page(&rows, offset, limit))
            }
            ("GET", ["albums", album]) => (200, self.album(album.trim_start_matches('0'))),
            ("GET", ["albums", album, "tracks"]) => {
                allowed(50);
                let songs = self.album_songs(album.trim_start_matches('0'));
                (200, Self::page(&songs, offset, limit))
            }
            ("GET", ["artists", _, "albums"]) => {
                allowed(10);
                let albums: Vec<_> = (0..23)
                    .map(|i| json!({"id": id(i), "uri": format!("spotify:album:{}", id(i)), "name": format!("{i}")}))
                    .collect();
                (200, Self::page(&albums, offset, limit))
            }
            ("GET", ["search"]) => {
                allowed(10);
                if query["type"] != "track" {
                    let mut answer = json!({});
                    for kind in query["type"].split(',') {
                        let row = json!({"id": id(1), "uri": format!("spotify:{kind}:{}", id(1)), "name": "Example"});
                        answer[format!("{kind}s")] = Self::page(&[Value::Null, row], offset, limit);
                    }
                    return (200, answer);
                }
                let songs: Vec<_> = (0..500).map(|i| song(&track(i))).collect();
                (200, json!({"tracks": Self::page(&songs, offset, limit)}))
            }
            ("GET", ["tracks", id]) => (200, song(&format!("spotify:track:{id}"))),
            ("GET", ["tracks"]) => {
                let ids: Vec<_> = query["ids"].split(',').collect();
                assert!(ids.len() <= 100);
                let songs: Vec<_> = ids
                    .iter()
                    .map(|id| {
                        if id.contains("gone") {
                            Value::Null
                        } else {
                            song(&format!("spotify:track:{id}"))
                        }
                    })
                    .collect();
                (200, json!({"tracks": songs}))
            }
            ("GET", ["me", "following"]) => {
                allowed(50);
                assert_eq!(query["type"], "artist");
                let all: Vec<_> = (0..70).map(id).collect();
                let start = query.get("after").map_or(0, |after| {
                    all.iter().position(|id| id == after).unwrap() + 1
                });
                let end = (start + limit).min(all.len());
                let items: Vec<_> = all[start..end]
                    .iter()
                    .map(|id| json!({"id": id, "uri": format!("spotify:artist:{id}"), "name": id}))
                    .collect();
                (
                    200,
                    json!({"artists": {"items": items, "total": all.len(),
                    "next": (end < all.len()).then_some("https://api.spotify.com/v1/next"),
                    "cursors": {"after": all[end - 1]}}}),
                )
            }
            ("GET", ["me", "library", "contains"]) => {
                let saved = uris.iter().map(|uri| {
                    self.artists.contains(uri) || self.liked.iter().any(|(_, liked)| liked == uri)
                });
                (200, saved.collect())
            }
            ("PUT", ["me", "library"]) => {
                for uri in uris {
                    self.clock += 1;
                    if uri.starts_with("spotify:track:") {
                        let at = format!("2026-06-01T00:00:{:02}Z", self.clock);
                        self.liked.insert(0, (at, uri));
                    } else {
                        self.artists.insert(uri);
                    }
                }
                (200, Value::Null)
            }
            ("DELETE", ["me", "library"]) => {
                self.liked.retain(|(_, uri)| !uris.contains(uri));
                self.artists.retain(|uri| !uris.contains(uri));
                self.playlists
                    .retain(|(name, _)| !uris.contains(&format!("spotify:playlist:{}", id(name))));
                (200, Value::Null)
            }
            ("GET", ["me", "playlists"]) => {
                allowed(50);
                let rows: Vec<_> = self
                    .playlists
                    .iter()
                    .map(|(name, items)| json!({"id": id(name), "uri": format!("spotify:playlist:{}", id(name)),
                        "name": name, "owner": {"id": "someone", "display_name": null},
                        "snapshot_id": format!("v{}", self.version), "items": {"total": items.len()}}))
                    .collect();
                (200, Self::page(&rows, offset, limit))
            }
            ("POST", ["me", "playlists"]) => {
                assert_eq!(body["public"], false);
                let name = body["name"].as_str().unwrap().to_owned();
                let answer = json!({"id": id(&name)});
                self.playlists.insert(0, (name, Vec::new()));
                (201, answer)
            }
            (_, ["playlists", playlist, rest @ ..]) => {
                let version = format!("v{}", self.version);
                let Some((name, items)) = self
                    .playlists
                    .iter_mut()
                    .find(|(name, _)| id(name) == *playlist)
                else {
                    return (
                        404,
                        json!({"error": {"status": 404, "message": "Resource not found"}}),
                    );
                };
                let sent = |key: &str| -> Vec<String> {
                    let uris: Vec<_> = body[key]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|item| item["uri"].as_str().or(item.as_str()).unwrap().to_owned())
                        .collect();
                    assert!(uris.len() <= 100);
                    uris
                };
                if method != "GET" {
                    if let Some(based) = body["snapshot_id"].as_str() {
                        assert_eq!(based, version, "edited an old version");
                    }
                    self.version += 1;
                }
                let answer = json!({"snapshot_id": format!("v{}", self.version)});
                match (method, rest) {
                    ("GET", []) => return (200, json!({"snapshot_id": version})),
                    ("GET", ["items"]) => {
                        allowed(100);
                        assert_eq!(query["additional_types"], "track,episode");
                        let rows: Vec<_> = items.iter().map(|uri| {
                            let item = if uri.is_empty() { Value::Null } else { song(uri) };
                            json!({"added_at": "2026-01-01T00:00:00Z", "added_by": {"id": "someone"}, "is_local": false, "item": item})
                        }).collect();
                        return (200, Self::page(&rows, offset, limit));
                    }
                    ("PUT", []) => *name = body["name"].as_str().unwrap().to_owned(),
                    ("POST", ["items"]) => {
                        let at = body["position"]
                            .as_u64()
                            .map_or(items.len(), |at| at as usize);
                        items.splice(at..at, sent("uris"));
                    }
                    ("DELETE", ["items"]) => {
                        let uris = sent("items");
                        items.retain(|uri| !uris.contains(uri));
                    }
                    ("PUT", ["items"]) if body["uris"].is_array() => *items = sent("uris"),
                    ("PUT", ["items"]) => {
                        let number = |key: &str| body[key].as_u64().unwrap() as usize;
                        let (from, count, before) = (
                            number("range_start"),
                            number("range_length"),
                            number("insert_before"),
                        );
                        let moving: Vec<_> = items.drain(from..from + count).collect();
                        let at = if before > from {
                            before - count
                        } else {
                            before
                        };
                        items.splice(at..at, moving);
                    }
                    _ => panic!("{method} {path}"),
                }
                (200, answer)
            }
            _ => panic!("{method} {path}"),
        }
    }
}

type Shared = Arc<Mutex<Spotify>>;

async fn serve(mut stream: TcpStream, spotify: Shared) -> Option<()> {
    let mut data = Vec::new();
    let (head, length) = loop {
        let mut part = [0; 4096];
        let count = stream
            .read(&mut part)
            .await
            .ok()
            .filter(|count| *count > 0)?;
        data.extend_from_slice(&part[..count]);
        if let Some(end) = data.windows(4).position(|end| end == b"\r\n\r\n") {
            let head = String::from_utf8(data[..end].to_vec()).unwrap();
            data.drain(..end + 4);
            let length = head.lines().find_map(|line| {
                line.to_lowercase()
                    .strip_prefix("content-length: ")?
                    .parse()
                    .ok()
            });
            break (head, length.unwrap_or(0));
        }
    };
    while data.len() < length {
        let mut part = [0; 4096];
        let count = stream
            .read(&mut part)
            .await
            .ok()
            .filter(|count| *count > 0)?;
        data.extend_from_slice(&part[..count]);
    }
    let mut words = head.split(' ');
    let (method, target) = (words.next()?, words.next()?);
    let address = url::Url::parse("http://fixture")
        .unwrap()
        .join(target)
        .unwrap();
    let pairs = |text: &[u8]| -> HashMap<String, String> {
        url::form_urlencoded::parse(text).into_owned().collect()
    };
    let delay = if address.path() == "/token" {
        spotify.lock().unwrap().delay
    } else {
        Duration::ZERO
    };
    let (status, wait, answer) = {
        let mut spotify = spotify.lock().unwrap();
        if address.path() == "/token" {
            let (status, answer) = spotify.token(&pairs(&data));
            (status, None, answer)
        } else {
            let path = address.path().strip_prefix("/v1/").unwrap();
            spotify.log.push(format!("{method} {path}"));
            let allowed = head.contains(&format!("Bearer {}\r\n", spotify.access))
                || head.ends_with(&format!("Bearer {}", spotify.access));
            if !allowed {
                (
                    401,
                    None,
                    json!({"error": {"status": 401, "message": "The access token expired"}}),
                )
            } else if let Some(refusal) = spotify.refuse.pop() {
                refusal
            } else {
                let query = pairs(address.query().unwrap_or_default().as_bytes());
                let body = serde_json::from_slice(&data).unwrap_or_default();
                let (status, answer) = spotify.answer(method, path, &query, &body);
                (status, None, answer)
            }
        }
    };
    tokio::time::sleep(delay).await;
    let body = if answer.is_null() {
        String::new()
    } else {
        answer.to_string()
    };
    let wait = wait
        .map(|wait| format!("Retry-After: {wait}\r\n"))
        .unwrap_or_default();
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{wait}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(reply.as_bytes()).await.ok()
}

struct Fixture {
    api: Api,
    spotify: Shared,
    address: String,
    dir: tempfile::TempDir,
    _server: tokio::task::JoinSet<()>,
}
impl Fixture {
    async fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let spotify = Shared::default();
        {
            let mut spotify = spotify.lock().unwrap();
            spotify.access = "access0".into();
            spotify.refresh = "refresh0".into();
        }
        let shared = Arc::clone(&spotify);
        let mut server = tokio::task::JoinSet::new();
        server.spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&shared)));
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("private/spotify-app.json");
        let approval = json!({"client_id": CLIENT, "user": "listener", "refresh_token": "refresh0",
            "access_token": "access0", "expires": chrono::Utc::now().timestamp() + 3600});
        crate::paths::write_private_file_atomic(&file, approval.to_string().as_bytes()).unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        Self {
            api: Api::new(
                http,
                &format!("{address}/v1"),
                &format!("{address}/token"),
                file,
            ),
            spotify,
            address,
            dir,
            _server: server,
        }
    }
    fn with<T>(&self, change: impl FnOnce(&mut Spotify) -> T) -> T {
        change(&mut self.spotify.lock().unwrap())
    }
    /// What was requested since the last time.
    fn log(&self) -> Vec<String> {
        self.with(|spotify| std::mem::take(&mut spotify.log))
    }
    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Value {
        self.try_get(path, query).await.unwrap().unwrap()
    }
    async fn try_get(&self, path: &str, query: &[(&str, &str)]) -> anyhow::Result<Option<Value>> {
        let query: Vec<_> = query
            .iter()
            .map(|(key, value)| (*key, value.to_string()))
            .collect();
        self.api
            .get(path, &query, &PlaylistExclusions::default())
            .await
    }
    async fn page(&self, path: &str, offset: usize) -> Value {
        self.get(path, &[("limit", "100"), ("offset", &offset.to_string())])
            .await
    }
    fn like(&self, count: usize) {
        self.with(|spotify| {
            spotify.liked = (0..count)
                .map(|i| ("2026-01-01T00:00:00Z".to_owned(), track(i)))
                .collect();
        });
    }
    async fn recheck(&self) {
        self.api.shelves.recheck().await;
    }
}
fn uris(page: &Value, key: &str) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row[key]["uri"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[tokio::test]
async fn liked_songs_arrive_in_order_and_only_changes_are_requested_again() {
    let f = Fixture::new().await;
    f.like(230);
    let mut all = Vec::new();
    for offset in [0, 100, 200] {
        let page = f.page("me/tracks", offset).await;
        assert_eq!(page["total"], 230);
        assert_eq!(page["next"].is_string(), offset < 200);
        all.extend(uris(&page, "track"));
    }
    let expected = |f: &Fixture| -> Vec<String> {
        f.with(|spotify| spotify.liked.iter().map(|(_, uri)| uri.clone()).collect())
    };
    assert_eq!(all, expected(&f));
    assert_eq!(f.log().len(), 5);

    let everything = async |f: &Fixture| {
        let mut all = Vec::new();
        for offset in [0, 100, 200] {
            all.extend(uris(&f.page("me/tracks", offset).await, "track"));
        }
        all
    };
    // Nothing changed: one look is enough.
    f.recheck().await;
    assert_eq!(everything(&f).await, expected(&f));
    assert_eq!(f.log(), ["GET me/tracks"]);

    // The user's own edits cost no more than that either.
    let edit = async |uris: &[String], edit| f.api.edit_library(uris, "track", edit).await.unwrap();
    let (new, old) = (track("new"), track(150));
    assert_eq!(
        edit(
            &[new.clone(), old.clone(), new.clone()],
            CollectionEdit::Toggle
        )
        .await,
        (1, 1)
    );
    f.log();
    assert_eq!(everything(&f).await, expected(&f));
    assert_eq!(f.log(), ["GET me/tracks"]);
    assert_eq!(
        edit(std::slice::from_ref(&new), CollectionEdit::Add).await,
        (0, 0)
    );
    assert_eq!(
        edit(std::slice::from_ref(&old), CollectionEdit::Remove).await,
        (0, 0)
    );
    assert_eq!(f.log(), ["GET me/library/contains"; 2]);

    // Something removed elsewhere on another device is noticed.
    f.with(|spotify| spotify.liked.remove(120));
    f.recheck().await;
    assert_eq!(everything(&f).await, expected(&f));
}

#[tokio::test]
async fn large_library_edits_are_split_and_foreign_items_are_refused() {
    let f = Fixture::new().await;
    f.like(10);
    let songs: Vec<_> = (0..95).map(track).collect();
    let result = f
        .api
        .edit_library(&songs, "track", CollectionEdit::Add)
        .await;
    assert_eq!(result.unwrap(), (85, 0));
    assert_eq!(f.with(|spotify| spotify.liked.len()), 95);
    let artist = format!("spotify:artist:{}", id("a"));
    let follow = std::slice::from_ref(&artist);
    assert_eq!(
        f.api
            .edit_library(follow, "artist", CollectionEdit::Add)
            .await
            .unwrap(),
        (1, 0)
    );
    assert!(f.with(|spotify| spotify.artists.contains(&artist)));
    f.log();
    for (uri, kind) in [
        (artist.as_str(), "track"),
        ("mpd:a.flac", "track"),
        ("spotify:track:../me", "track"),
    ] {
        assert!(
            f.api
                .edit_library(&[uri.into()], kind, CollectionEdit::Add)
                .await
                .is_err()
        );
    }
    assert!(f.log().is_empty());
}

#[tokio::test]
async fn albums_bring_all_their_songs() {
    let f = Fixture::new().await;
    f.with(|spotify| spotify.albums = vec![("short".into(), 3), ("long".into(), 130)]);
    let page = f.page("me/albums", 0).await;
    for (row, count) in [(0, 3), (1, 130)] {
        let album = &page["items"][row]["album"];
        assert_eq!(album["rspc_track_uris"].as_array().unwrap().len(), count);
        assert_eq!(
            album["rspc_tracks"][count - 1]["uri"],
            album["rspc_track_uris"][count - 1]
        );
        assert!(album["rspc_tracks"][0].get("album").is_none());
    }
    let album = f.get(&format!("albums/{}", id("long")), &[]).await;
    assert_eq!(album["rspc_track_uris"].as_array().unwrap().len(), 130);
}

#[tokio::test]
async fn gx_search_needs_one_request_and_skips_unavailable_rows() {
    let f = Fixture::new().await;
    for kinds in ["playlist", "playlist,artist,track,album"] {
        let page = f
            .get(
                "search",
                &[("q", "Example"), ("type", kinds), ("limit", "10")],
            )
            .await;
        for kind in kinds.split(',') {
            let rows = &page[format!("{kind}s")]["items"];
            assert_eq!(rows.as_array().unwrap().len(), 1);
            assert_eq!(rows[0]["uri"], format!("spotify:{kind}:{}", id(1)));
        }
        assert_eq!(f.log().len(), 1);
    }
}

#[tokio::test]
async fn small_official_pages_become_the_pages_that_rspc_asks_for() {
    let f = Fixture::new().await;
    let releases = f.page(&format!("artists/{}/albums", id("a")), 0).await;
    assert_eq!(releases["items"].as_array().unwrap().len(), 23);
    assert!(releases["next"].is_null());
    assert_eq!(releases["items"][0]["rspc_partial"], true);
    f.log();
    let found = f
        .get(
            "search",
            &[("q", "some song"), ("type", "track"), ("limit", "50")],
        )
        .await;
    let songs = found["tracks"]["items"].as_array().unwrap();
    assert_eq!(songs.len(), 50);
    assert_eq!(songs[49]["uri"], track(49));
    assert_eq!(f.log().len(), 5);
    let ids: Vec<_> = (0..150).map(id).chain([id("gone")]).collect();
    let songs = f.get("tracks", &[("ids", &ids.join(","))]).await;
    assert_eq!(songs["tracks"].as_array().unwrap().len(), 150);

    let first = f.get("me/following", &[("limit", "100")]).await;
    assert_eq!(first["artists"]["items"].as_array().unwrap().len(), 50);
    assert!(first["artists"]["next"].is_string());
    let after = first["artists"]["cursors"]["after"].as_str().unwrap();
    let last = f
        .get("me/following", &[("limit", "100"), ("after", after)])
        .await;
    assert_eq!(last["artists"]["items"].as_array().unwrap().len(), 20);
    assert!(last["artists"]["next"].is_null());
}

#[tokio::test]
async fn playlists_are_kept_until_their_version_changes() {
    let f = Fixture::new().await;
    let mut songs: Vec<_> = (0..250).map(track).collect();
    songs[3].clear();
    f.with(|spotify| {
        spotify.playlists = (0..60).map(|i| (format!("p{i}"), vec![])).collect();
        spotify.playlists[1].1 = songs;
    });
    let list = f.page("me/playlists", 0).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 60);
    assert_eq!(list["items"][1]["owner"]["display_name"], "someone");
    assert_eq!(list["items"][1]["items"]["total"], 250);
    let path = format!("playlists/{}/tracks", id("p1"));
    f.log();
    for _ in 0..2 {
        for offset in [0, 100, 200] {
            let page = f.page(&path, offset).await;
            assert_eq!(page["total"], 250);
            // A song that is gone keeps its position.
            assert_eq!(page["items"][3]["item"].is_null(), offset == 0);
            assert_eq!(page["items"][4]["item"]["uri"], track(offset + 4));
        }
    }
    assert_eq!(f.log().len(), 3);
    f.with(|spotify| {
        spotify.version += 1;
        spotify.playlists[1].1.remove(0);
    });
    f.recheck().await;
    assert_eq!(
        f.page(&path, 100).await["items"][0]["item"]["uri"],
        track(101)
    );

    // Excluded by name here; folders exist only in the unofficial API.
    let query = [("limit", "100".to_owned())];
    let rules = PlaylistExclusions {
        exclude_playlists: vec!["P2".into()],
        ..Default::default()
    };
    let list = f
        .api
        .get("me/playlists", &query, &rules)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(list["total"], 59);
    let rules = PlaylistExclusions {
        exclude_folders: vec!["Old".into()],
        ..Default::default()
    };
    assert!(
        f.api
            .get("me/playlists", &query, &rules)
            .await
            .unwrap()
            .is_none()
    );
    // Spotify's own playlists, and what the official API does not have.
    let own = format!("playlists/{}/tracks", id("37i9dQ"));
    for path in [own.as_str(), "me/following/users", "users/someone/profile"] {
        assert!(f.try_get(path, &[]).await.unwrap().is_none(), "{path}");
    }
    assert!(f.try_get("tracks/..%2Fme", &[]).await.is_err());
}

#[tokio::test]
async fn playlist_edits_do_what_they_say_or_nothing() {
    let f = Fixture::new().await;
    let start: Vec<_> = ["a", "b", "a", "c", "d"].map(track).into();
    f.with(|spotify| spotify.playlists = vec![("mix".into(), start.clone())]);
    let list = id("mix");
    let songs = || f.with(|spotify| spotify.playlists[0].1.clone());
    let entries = |rows: &[usize]| {
        let now = songs();
        rows.iter()
            .map(|&row| (row, now[row].clone()))
            .collect::<Vec<_>>()
    };
    let edit = async |change| f.api.edit_playlist(&list, &change).await;
    let named = |names: &[&str]| names.iter().map(track).collect::<Vec<_>>();

    // Taking away one of two copies is left to the unofficial connection.
    assert!(
        !edit(PlaylistChange::Remove {
            entries: entries(&[0])
        })
        .await
        .unwrap()
    );
    assert_eq!(songs(), start);
    assert!(
        edit(PlaylistChange::Remove {
            entries: entries(&[1, 3])
        })
        .await
        .unwrap()
    );
    assert_eq!(songs(), named(&["a", "a", "d"]));
    let added = PlaylistChange::Add {
        uris: (0..230).map(track).collect(),
        position: Some(1),
    };
    assert!(edit(added).await.unwrap());
    assert_eq!(songs()[1..231], (0..230).map(track).collect::<Vec<_>>());
    assert_eq!(songs()[231..], named(&["a", "d"]));
    assert!(
        edit(PlaylistChange::Move {
            entries: entries(&[0, 200, 232]),
            to: 5
        })
        .await
        .unwrap()
    );
    assert_eq!(songs()[5..8], [track("a"), track(199), track("d")]);
    assert_eq!(songs().len(), 233);

    let stale = PlaylistChange::Remove {
        entries: vec![(0, track("other"))],
    };
    assert!(
        edit(stale)
            .await
            .unwrap_err()
            .to_string()
            .contains("reopen")
    );
    // Replacing a long list takes several steps, which could lose songs.
    let long = PlaylistChange::Replace {
        uris: (0..101).map(track).collect(),
    };
    assert!(!edit(long).await.unwrap());
    let foreign = PlaylistChange::Replace {
        uris: vec!["mpd:a.flac".into()],
    };
    assert!(edit(foreign).await.is_err());
    assert_eq!(songs().len(), 233);
    assert!(
        edit(PlaylistChange::Replace {
            uris: named(&["x", "y"])
        })
        .await
        .unwrap()
    );
    assert_eq!(songs(), named(&["x", "y"]));
    assert!(edit(PlaylistChange::Clear).await.unwrap());
    assert!(songs().is_empty());
    assert!(edit(PlaylistChange::Rename("other".into())).await.unwrap());

    f.api
        .create_playlist("new", &(0..120).map(track).collect::<Vec<_>>())
        .await
        .unwrap();
    assert_eq!(songs().len(), 120);
    f.api.remove_playlist(&id("new")).await.unwrap();
    assert_eq!(f.with(|spotify| spotify.playlists.len()), 1);
}

#[tokio::test]
async fn a_new_playlist_that_cannot_be_filled_does_not_stay() {
    let f = Fixture::new().await;
    f.with(|spotify| {
        let refusal = (
            403,
            None,
            json!({"error": {"status": 403, "message": "Not allowed"}}),
        );
        // Taken from the end: the playlist is created, filling it is refused.
        spotify.refuse = vec![refusal, (201, None, json!({"id": id("new")}))];
        spotify.playlists = vec![("new".into(), vec![])];
    });
    let error = f.api.create_playlist("new", &[track(1)]).await.unwrap_err();
    assert!(format!("{error:#}").contains("Not allowed"), "{error:#}");
    assert!(f.with(|spotify| spotify.playlists.is_empty()));
}

#[tokio::test]
async fn malformed_library_answers_cannot_trigger_edits_or_unbounded_allocation() {
    let f = Fixture::new().await;
    f.with(|spotify| spotify.refuse.push((200, None, json!([null]))));
    assert!(
        f.api
            .edit_library(&[track(1)], "track", CollectionEdit::Toggle)
            .await
            .is_err()
    );
    assert_eq!(f.log(), ["GET me/library/contains"]);

    f.with(|spotify| {
        spotify
            .refuse
            .push((200, None, json!({"total": u64::MAX, "items": []})))
    });
    assert!(f.try_get("me/tracks", &[]).await.is_err());
    f.like(1);
    assert_eq!(f.page("me/tracks", 0).await["total"], 1);
}

#[tokio::test]
async fn library_pages_from_different_snapshots_are_not_combined() {
    let f = Fixture::new().await;
    f.like(120);
    f.page("me/tracks", 0).await;
    f.like(110);
    assert!(f.try_get("me/tracks", &[("offset", "100")]).await.is_err());
    let page = f.page("me/tracks", 100).await;
    assert_eq!(page["total"], 110);
    assert_eq!(page["items"].as_array().unwrap().len(), 10);
}

#[tokio::test]
async fn diagnostics_do_not_wait_for_a_token_refresh() {
    let f = Fixture::new().await;
    let _refresh = f.api.account.lock().await;
    let status = tokio::time::timeout(Duration::from_millis(100), f.api.description())
        .await
        .unwrap();
    assert_eq!(status, "checking approval");
}

#[tokio::test]
async fn limits_are_waited_for_or_reported_but_never_ignored() {
    let f = Fixture::new().await;
    let limited = |reason: Value| json!({"error": {"status": 429, "message": "Too many requests", "reason": reason}});
    let path = format!("tracks/{}", id(1));
    f.with(|spotify| spotify.refuse = vec![(429, Some(0), limited(Value::Null))]);
    f.get(&path, &[]).await;
    assert_eq!(f.log().len(), 2);

    f.with(|spotify| spotify.refuse = vec![(429, Some(7200), limited("QUOTA_EXCEEDED".into()))]);
    let error = f.try_get(&path, &[]).await.unwrap_err();
    assert_eq!(
        error.downcast_ref::<ApiError>().unwrap().status.as_u16(),
        429
    );
    assert!(error.downcast_ref::<ApiError>().unwrap().endpoint_quota);
    assert!(error.to_string().contains("quota"), "{error}");
    f.log();
    // Until then that kind of request is not sent at all; others are.
    let error = f
        .try_get(&format!("tracks/{}", id(2)), &[])
        .await
        .unwrap_err();
    assert!(
        error.to_string().ends_with("try again in 2 hours"),
        "{error}"
    );
    assert!(error.downcast_ref::<ApiError>().is_none());
    assert!(f.log().is_empty());
    f.like(1);
    f.page("me/tracks", 0).await;

    f.with(|spotify| spotify.refuse = vec![(429, Some(60), limited(Value::Null))]);
    let songs = [track(5)];
    let edit = f.api.edit_library(&songs, "track", CollectionEdit::Add);
    assert!(edit.await.is_err());
    f.log();
    assert!(f.try_get("me/following", &[]).await.is_err());
    assert!(f.log().is_empty());
}

#[tokio::test]
async fn reads_survive_a_hiccup_but_edits_are_sent_once() {
    let f = Fixture::new().await;
    let hiccup = || (502, None, Value::Null);
    f.with(|spotify| spotify.refuse = vec![hiccup(), hiccup()]);
    f.get(&format!("tracks/{}", id(1)), &[]).await;
    assert_eq!(f.log().len(), 3);
    f.with(|spotify| {
        spotify.refuse = vec![hiccup()];
        spotify.playlists = vec![("mix".into(), vec![])];
    });
    let change = PlaylistChange::Add {
        uris: vec![track(1)],
        position: None,
    };
    assert!(f.api.edit_playlist(&id("mix"), &change).await.is_err());
    assert_eq!(f.log().len(), 1);
}

#[tokio::test]
async fn tokens_are_renewed_and_an_ended_approval_steps_aside() {
    let f = Fixture::new().await;
    let file = f.dir.path().join("private/spotify-app.json");
    let saved = || serde_json::from_slice::<Value>(&std::fs::read(&file).unwrap()).unwrap();
    let path = format!("tracks/{}", id(1));
    // Withdrawn early: one renewal, although several requests need it.
    f.with(|spotify| spotify.access = "other".into());
    let requests = (0..4).map(|_| f.get(&path, &[]));
    futures::future::join_all(requests).await;
    assert_eq!(f.with(|spotify| spotify.refreshes), 1);
    assert_eq!(saved()["refresh_token"], "refresh1");

    // A sign-in in another process replaces what this one knew.
    f.with(|spotify| (spotify.access, spotify.refresh) = ("newer".into(), "newest".into()));
    let mut approval = saved();
    approval["access_token"] = "newer".into();
    approval["refresh_token"] = "newest".into();
    std::fs::write(&file, approval.to_string()).unwrap();
    assert!(f.api.usable().await);
    f.get(&path, &[]).await;
    assert_eq!(f.with(|spotify| spotify.refreshes), 1);

    f.with(|spotify| (spotify.access, spotify.refresh) = ("gone".into(), "gone".into()));
    let error = f.try_get(&path, &[]).await.unwrap_err();
    assert!(
        error.to_string().contains("rspc login --official"),
        "{error}"
    );
    assert!(!f.api.usable().await);
    assert!(f.api.description().await.starts_with("unofficial"));
    // The app stays known, so that only the approval has to be repeated.
    assert_eq!(saved()["client_id"], CLIENT);
    assert_eq!(saved()["refresh_token"], "");
    std::fs::remove_file(&file).unwrap();
    assert!(!f.api.usable().await);
    assert_eq!(f.api.description().await, "unofficial");
}

#[tokio::test]
async fn a_renewal_is_finished_for_a_request_that_was_given_up() {
    let f = Fixture::new().await;
    let path = format!("tracks/{}", id(1));
    f.with(|spotify| {
        spotify.access = "other".into();
        spotify.delay = Duration::from_millis(500);
    });
    let request = tokio::time::timeout(Duration::from_millis(250), f.get(&path, &[]));
    assert!(request.await.is_err());
    // The old refresh token is spent, so only the new one can still be used.
    f.get(&path, &[]).await;
    assert_eq!(f.with(|spotify| spotify.refreshes), 1);
    assert!(f.api.usable().await);
}

async fn login(f: &Fixture) -> (Login, String, url::Url) {
    let file = f.dir.path().join("private/spotify-app.json");
    let login = Login::new(
        CLIENT,
        &format!("{}/token", f.address),
        &format!("{}/v1", f.address),
        file,
    )
    .await
    .unwrap();
    let url = url::Url::parse(login.url()).unwrap();
    let query: HashMap<_, _> = url.query_pairs().into_owned().collect();
    assert_eq!(url.host_str(), Some("accounts.spotify.com"));
    assert_eq!(query["code_challenge_method"], "S256");
    assert!(query["scope"].contains("user-library-modify"));
    let back = url::Url::parse(&query["redirect_uri"]).unwrap();
    assert_eq!(
        (back.host_str(), back.path()),
        (Some("127.0.0.1"), "/callback")
    );
    (login, query["state"].clone(), back)
}

#[tokio::test]
async fn only_the_browser_that_was_sent_out_can_finish_the_sign_in() {
    let f = Fixture::new().await;
    std::fs::remove_file(f.dir.path().join("private/spotify-app.json")).unwrap();
    f.with(|spotify| spotify.access = "access1".into());
    let (login, state, back) = login(&f).await;
    let browser = async {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let open = async |path: String| {
            let answer = http.get(back.join(&path).unwrap()).send().await.unwrap();
            answer.status().as_u16()
        };
        // An idle connection must not hold up the others for long.
        let _idle = TcpStream::connect(("127.0.0.1", back.port().unwrap()))
            .await
            .unwrap();
        assert_eq!(open("/favicon.ico".into()).await, 404);
        assert_eq!(open("/callback?code=stolen&state=guess".into()).await, 404);
        assert_eq!(open("/callback?code=stolen".into()).await, 404);
        assert_eq!(
            open(format!("/callback?code=the-code&state={state}")).await,
            200
        );
    };
    let (user, ()) = tokio::join!(login.finish(std::future::pending()), browser);
    assert_eq!(user.unwrap(), "listener");
    assert!(f.api.usable().await);
    assert_eq!(f.api.description().await, "official");
    let file = f.dir.path().join("private/spotify-app.json");
    assert!(Approval::load(&file).is_some());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
}

#[tokio::test]
async fn a_sign_in_can_be_declined_or_finished_by_pasting() {
    let f = Fixture::new().await;
    let (declined, state, back) = login(&f).await;
    let address = format!("{back}?error=access_denied&state={state}");
    let error = declined
        .finish(std::future::ready(address))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("did not approve"), "{error}");
    let (wrong, ..) = login(&f).await;
    assert!(
        wrong
            .finish(std::future::ready("what?".into()))
            .await
            .is_err()
    );
    f.with(|spotify| spotify.access = "access1".into());
    let (pasted, state, back) = login(&f).await;
    let address = format!("  {back}?code=the-code&state={state}\n");
    let user = tokio::time::timeout(
        Duration::from_secs(5),
        pasted.finish(std::future::ready(address)),
    );
    assert_eq!(user.await.unwrap().unwrap(), "listener");
}

#[tokio::test]
async fn a_song_that_spotify_counts_but_leaves_out_does_not_block_the_others() {
    let f = Fixture::new().await;
    f.like(120);
    f.page("me/tracks", 0).await;
    let rest: Vec<_> = (0..19)
        .map(|i| json!({"added_at": "2025-01-01T00:00:00Z", "track": song(&track(i))}))
        .collect();
    f.with(|spotify| {
        let answer = json!({"items": rest, "total": 120});
        spotify.refuse.push((200, None, answer));
    });
    let page = f.page("me/tracks", 100).await;
    assert_eq!(page["total"], 120);
    let songs = uris(&page, "track");
    assert_eq!(songs.len(), 19);
    f.log();
    assert_eq!(uris(&f.page("me/tracks", 100).await, "track"), songs);
    assert!(f.log().is_empty());
}
