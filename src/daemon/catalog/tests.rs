use super::*;

#[tokio::test]
async fn search_during_an_outage_uses_loaded_songs_and_keeps_all_filters() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    *catalog.cooldown.get_mut() = Some(std::time::Instant::now() + Duration::from_secs(30));
    let catalog = Arc::new(catalog);
    for path in ["me/tracks", "playlists/public/tracks"] {
        cache_page(
            &catalog,
            path,
            0,
            vec![
                json!({"track":playlist_track(1)}),
                json!({"track":playlist_track(2)}),
            ],
            2,
        );
        catalog.playlist_view(path).await.unwrap();
    }
    let matches =
        filter::parse("(Title contains 'SONG 2') AND (Artist contains 'playlist')").unwrap();
    let tracks = catalog.spotify_find(&matches, true).await.unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].name, "Playlist song 2");
    assert!(catalog.notice().unwrap().contains("cached Spotify matches"));
    let missing = filter::parse("(Title contains 'absent')").unwrap();
    assert!(catalog.spotify_find(&missing, true).await.is_err());
}

#[tokio::test]
async fn people_keeps_followed_listeners_when_saved_playlists_fail() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    *catalog.cooldown.get_mut() = Some(std::time::Instant::now() + Duration::from_secs(30));
    let key = catalog.cache_key("me/following/users", &[]);
    let page =
        Cached::new(&json!({"items":[{"uri":"spotify:user:alice","name":"Alice"}]})).unwrap();
    catalog.cache.get_mut().insert(key, Arc::new(page));
    let (people, _) = Arc::new(catalog).browse_people("People").await.unwrap();
    assert_eq!(people, ["People/profile/alice/Alice"]);
}

#[tokio::test]
async fn random_library_pool_keeps_cached_likes_when_album_tracks_are_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = directory.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    *catalog.cooldown.get_mut() = Some(std::time::Instant::now() + Duration::from_secs(30));
    let liked = playlist_track(0);
    let mut album = liked["album"].clone();
    album["rspc_track_uris"] = json!([playlist_track(1)["uri"]]);
    cache_page(&catalog, "me/tracks", 0, vec![json!({"track":liked})], 1);
    cache_page(&catalog, "me/albums", 0, vec![json!({"album":album})], 1);

    let tracks = Arc::new(catalog).library_tracks().await.unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].uri.as_deref(), Some("spotify:track:fixture0"));
}

#[tokio::test]
async fn random_library_pool_includes_likes_and_saved_albums_without_duplicate_uris() {
    let directory = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = directory.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    let liked = playlist_track(0);
    let album_only = playlist_track(1);
    let mut album = liked["album"].clone();
    album["rspc_track_uris"] = json!([liked["uri"], album_only["uri"], liked["uri"]]);
    cache_page(&catalog, "me/tracks", 0, vec![json!({"track":liked})], 1);
    cache_page(&catalog, "me/albums", 0, vec![json!({"album":album})], 1);
    let catalog = Arc::new(catalog);
    catalog
        .remember(vec![
            track_from_json(&liked).unwrap(),
            track_from_json(&album_only).unwrap(),
        ])
        .await;
    let _network = catalog
        .limit
        .acquire_many(catalog.limit.available_permits() as u32)
        .await
        .unwrap();
    let tracks = tokio::time::timeout(Duration::from_secs(2), catalog.library_tracks())
        .await
        .expect("cached library reads must not fetch unrelated metadata")
        .unwrap();
    assert_eq!(
        tracks
            .iter()
            .filter_map(|track| track.uri.as_deref())
            .collect::<Vec<_>>(),
        ["spotify:track:fixture0", "spotify:track:fixture1"]
    );
}

#[test]
fn matching_metadata_on_different_discs_keeps_both_recordings() {
    let spotify = track_from_json(&json!({
        "uri": "spotify:track:disc2intro",
        "name": "Intro",
        "album": {"name": "Concert"},
        "artists": [{"name": "Artist"}],
        "duration_ms": 60000,
        "track_number": 1,
        "disc_number": 2
    }))
    .expect("Spotify fixture");
    let local = crate::daemon::local::tracks(b"file: Concert/Disc1/01.flac\nTitle: Intro\nAlbum: Concert\nArtist: Artist\nTrack: 1\nDisc: 1/2\nduration: 60\n");
    assert_eq!(spotify.disc_number, 2);
    assert_eq!(local[0].disc_number, 1);
    assert_eq!(
        prefer_local_tracks(vec![spotify.clone()], local.clone()).len(),
        2
    );
    let same_disc = TrackInfo {
        disc_number: 1,
        ..spotify.clone()
    };
    assert_eq!(prefer_local_tracks(vec![same_disc], local.clone()), local);
    let unknown_disc = TrackInfo {
        disc_number: 0,
        ..spotify
    };
    assert_eq!(
        prefer_local_tracks(vec![unknown_disc], local.clone()),
        local
    );
}

#[test]
fn merged_results_prefer_playable_local_copies_without_hiding_other_recordings() {
    let spotify = TrackInfo {
        uri: Some("spotify:track:fixture".into()),
        name: "Song of the Sisters".into(),
        album: "The Dune Sketchbook".into(),
        artists: vec!["Hans Zimmer".into()],
        duration_ms: 100_000,
        track_number: 1,
        ..TrackInfo::default()
    };
    let local = TrackInfo {
        uri: Some("mpd:Sketchbook/01.flac".into()),
        name: " Song  of the Sisters ".into(),
        artists: vec!["HANS ZIMMER".into()],
        duration_ms: 100_500,
        is_local: true,
        ..spotify.clone()
    };
    let merged = prefer_local_tracks(vec![spotify.clone(), spotify.clone()], vec![local.clone()]);
    assert_eq!(merged, vec![local.clone()]);
    for different in [
        TrackInfo {
            album: "Other release".into(),
            ..local.clone()
        },
        TrackInfo {
            artists: vec!["Other artist".into()],
            ..local.clone()
        },
        TrackInfo {
            duration_ms: 110_000,
            ..local.clone()
        },
        TrackInfo {
            track_number: 2,
            ..local.clone()
        },
        TrackInfo {
            is_playable: false,
            ..local.clone()
        },
        TrackInfo {
            duration_ms: 0,
            ..local.clone()
        },
        TrackInfo {
            name: "Song of the Sisters (live)".into(),
            ..local.clone()
        },
        TrackInfo {
            artists: vec![" ".into()],
            ..local.clone()
        },
        TrackInfo {
            album: String::new(),
            ..local.clone()
        },
        TrackInfo {
            uri: Some("mpd:https://example.test/stream".into()),
            is_local: false,
            ..local.clone()
        },
    ] {
        assert_eq!(
            prefer_local_tracks(vec![spotify.clone()], vec![different.clone()]),
            vec![spotify.clone(), different]
        );
    }
    let spotify_only = TrackInfo {
        name: "Spotify only".into(),
        ..spotify.clone()
    };
    let local_only = TrackInfo {
        name: "Local only".into(),
        ..local.clone()
    };
    assert_eq!(
        prefer_local_tracks(
            vec![spotify_only.clone(), spotify.clone()],
            vec![local.clone(), local_only.clone()]
        ),
        vec![spotify_only, local.clone(), local_only],
    );
    assert_eq!(
        prefer_local_tracks(vec![spotify.clone(), spotify.clone()], vec![]),
        vec![spotify.clone(), spotify]
    );
    assert_eq!(
        prefer_local_tracks(vec![], vec![local.clone(), local.clone()]),
        vec![local.clone(), local]
    );
}

#[test]
fn playlist_and_library_rows_keep_addition_dates_separate_from_release_dates() {
    for key in ["item", "track"] {
        let mut row = json!({"added_at":"2026-11-01T10:00:00-05:00"});
        row[key] = playlist_track(0);
        let track = track_from_playlist_item(&row).unwrap();
        assert_eq!(
            track.added_at.unwrap().to_rfc3339(),
            "2026-11-01T15:00:00+00:00"
        );
        row["added_at"] = json!("bad date");
        assert!(track_from_playlist_item(&row).unwrap().added_at.is_none());
        row["added_at"] = Value::Null;
        assert!(track_from_playlist_item(&row).unwrap().added_at.is_none());
    }
}

#[tokio::test]
async fn adding_liked_songs_updates_the_library_without_touching_playlists() {
    let catalog = Arc::new(Catalog::new(true));
    let original = catalog.liked().await.unwrap();
    let mut new = original[0].clone();
    new.uri = Some("spotify:track:demo-new".into());
    new.name = "A new liked song".into();
    catalog.remember(vec![new.clone()]).await;
    let uri = new.uri.clone().unwrap();
    let before = chrono::Utc::now();
    assert_eq!(
        catalog
            .add_liked(&[uri.clone(), uri.clone()])
            .await
            .unwrap(),
        1
    );
    assert_eq!(catalog.add_liked(&[uri]).await.unwrap(), 0);
    let liked = catalog.liked().await.unwrap();
    assert_eq!(liked.len(), original.len() + 1);
    assert!(liked[0].added_at.is_some_and(|date| date >= before));
    new.added_at = liked[0].added_at;
    assert_eq!(liked[0], new);
    assert_eq!(catalog.playlist_tracks("Demo Mix").await.unwrap(), original);
    assert!(catalog.add_liked(&["mpd:file.flac".into()]).await.is_err());
}

#[test]
fn persistent_pages_are_partitioned_by_account_without_storing_its_name() {
    let first = account_namespace(Some("first-user"));
    assert_eq!(first, account_namespace(Some("first-user")));
    assert_ne!(first, account_namespace(Some("second-user")));
    assert!(!first.contains("first-user"));
    assert_ne!(account_namespace(None), account_namespace(None));
}

#[tokio::test]
async fn library_actions_use_credited_ids_and_ignore_local_tracks() {
    let catalog = Arc::new(Catalog::new(true));
    let mut track = demo_tracks().remove(0);
    track.uri = Some("spotify:track:new-fixture".into());
    track.album_id = Some("new-album".into());
    track.album = "An unsaved album".into();
    track.artist_refs = vec![
        ArtistRef {
            id: Some("new-artist".into()),
            name: "An unfollowed artist".into(),
        },
        ArtistRef {
            id: None,
            name: "A local credit".into(),
        },
    ];
    let mut local = track.clone();
    local.uri = Some("mpd:local.flac".into());
    local.is_local = true;
    catalog.remember(vec![track, local]).await;
    let items = catalog
        .library_items("track", "spotify:track:new-fixture")
        .await
        .unwrap();
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| !item.saved));
    assert_eq!(items[0].uri, "spotify:album:new-album");
    assert_eq!(items[1].uri, "spotify:artist:new-artist");
    assert!(
        catalog
            .library_items("track", "mpd:local.flac")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(catalog.saved_albums().await.unwrap().len(), 1);
    assert_eq!(catalog.artists().await.unwrap().len(), 1);
}

#[tokio::test]
async fn album_and_artist_actions_do_not_load_unrelated_collections() {
    for (kind, name, uri) in [
        ("album", "Playlist Album", "spotify:album:album1"),
        ("artist", "Playlist Artist", "spotify:artist:artist1"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::new(false);
        catalog.disk_root = directory.path().join("catalog");
        if kind == "album" {
            cache_page(
                &catalog,
                "me/albums",
                0,
                vec![json!({"album":playlist_track(0)["album"]})],
                1,
            );
        } else {
            cache_following(
                &catalog,
                None,
                vec![json!({"id":"artist1","name":name})],
                None,
            );
        }
        let catalog = Arc::new(catalog);
        let _network = catalog
            .limit
            .acquire_many(catalog.limit.available_permits() as u32)
            .await
            .unwrap();
        let items = tokio::time::timeout(Duration::from_secs(5), catalog.library_items(kind, name))
            .await
            .expect("cached collection actions must not wait for unrelated network requests")
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].uri, uri);
        assert!(items[0].saved);
    }
}

#[test]
fn duplicate_names_preserve_every_item_and_accept_unicode_ids() {
    let mut names = BTreeMap::new();
    insert_named(&mut names, "Curator".into(), "abcdefgh一".into());
    insert_named(&mut names, "Curator".into(), "abcdefg二".into());
    insert_named(&mut names, "Curator".into(), "abcdefgh三".into());
    insert_named(&mut names, "Curator [abcdefg二]".into(), "fourth".into());
    assert_eq!(names.len(), 4);
    let ids: std::collections::HashSet<_> = names.values().map(String::as_str).collect();
    assert_eq!(
        ids,
        ["abcdefgh一", "abcdefg二", "abcdefgh三", "fourth"]
            .into_iter()
            .collect()
    );
}

#[tokio::test]
async fn completed_requests_do_not_leave_unbounded_cache_gates() {
    let catalog = Catalog::new(true);
    let active = catalog.request_gate("active").await;
    for index in 0..MAX_GATES * 2 {
        drop(catalog.request_gate(&index.to_string()).await);
    }
    assert!(Arc::ptr_eq(&active, &catalog.request_gate("active").await));
    assert!(catalog.gates.lock().await.len() <= MAX_GATES);
}

#[tokio::test]
async fn invalidation_clears_derived_metadata_and_rejects_queued_cache_writes() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(true);
    catalog.disk_root = dir.path().join("catalog");
    let catalog = Arc::new(catalog);
    let track = demo_tracks().remove(0);
    catalog.remember(vec![track.clone()]).await;
    catalog
        .albums
        .lock()
        .await
        .insert("old".into(), json!({"id":"old"}));
    let blocked = catalog.disk_writes.lock().await;
    let writer = Arc::clone(&catalog);
    let pending = tokio::spawn(async move {
        writer
            .persist_entry(
                "stale",
                0,
                Arc::new(Cached::new(&json!({"old":true})).unwrap()),
            )
            .await
    });
    let invalidated = Arc::clone(&catalog);
    let invalidation = tokio::spawn(async move { invalidated.invalidate().await });
    while catalog.generation.load(Ordering::Relaxed) == 0 {
        tokio::task::yield_now().await;
    }
    drop(blocked);
    pending.await.unwrap().unwrap();
    invalidation.await.unwrap();
    assert_eq!(catalog.tracks.lock().await.len(), 0);
    assert!(catalog.albums.lock().await.is_empty());
    assert!(catalog.artist_views.lock().await.is_empty());
    assert!(
        !catalog.disk("stale").exists(),
        "an old cache write survived invalidation"
    );
}
#[tokio::test]
async fn people_browsing_keeps_curators_separate_and_opens_public_playlist_tracks() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    catalog
        .playlist_settings
        .lock()
        .unwrap()
        .rules
        .exclude_playlists = vec!["Hidden".into()];
    cache_page(
        &catalog,
        "me/playlists",
        0,
        vec![json!({"id":"saved","name":"Workout","owner":{"id":"bob","display_name":"bob"}})],
        1,
    );
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"artist","name":"Saved Musician"})],
        None,
    );
    for (path, value) in [
        (
            "me/following/users",
            json!({"items":[{"uri":"spotify:user:alice","name":"Alice"}]}),
        ),
        (
            "users/alice/profile",
            json!({"name":"Alice","public_playlists":[{"uri":"spotify:playlist:public1","name":"Public Mix"},{"uri":"spotify:playlist:hidden1","name":"Hidden"}]}),
        ),
        (
            "users/bob/profile",
            json!({"name":"Bob","uri":"spotify:user:bob"}),
        ),
    ] {
        let entry = Cached::new(&value).unwrap();
        crate::paths::write_private_file_atomic(
            &catalog.disk(&catalog.cache_key(path, &[])),
            &serde_json::to_vec(&entry).unwrap(),
        )
        .unwrap();
    }
    cache_page(
        &catalog,
        "playlists/public1/tracks",
        0,
        vec![json!({"item":playlist_track(0)})],
        1,
    );
    let catalog = Arc::new(catalog);
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let (people, _) = catalog.browse_people("People").await.unwrap();
    assert_eq!(people.len(), 2);
    let alice = people.iter().find(|path| path.ends_with("/Alice")).unwrap();
    assert!(
        people
            .iter()
            .any(|path| path.contains("Curator of Workout"))
    );
    let (playlists, _) = catalog.browse_people(alice).await.unwrap();
    assert_eq!(playlists, ["People/playlist/public1/Public Mix"]);
    let bob = people.iter().find(|path| path.contains("/bob/")).unwrap();
    assert!(catalog.browse_people(bob).await.unwrap().0.is_empty());
    assert_eq!(
        catalog.browse_people(&playlists[0]).await.unwrap().1.len(),
        1
    );
    assert_eq!(
        catalog.spotify_tags("Artist", "").await.unwrap(),
        ["Saved Musician"]
    );
}
#[tokio::test]
async fn changing_exclusions_invalidates_playlist_caches_without_discarding_album_cache_keys() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.ron");
    std::fs::write(&config, "(spotify:(exclude_folders:[\"archive\"]),)").unwrap();
    std::fs::File::open(&config)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(5))
        .unwrap();
    let catalog = Catalog::new(false);
    catalog
        .playlist_settings
        .lock()
        .unwrap()
        .configure(Some(config.clone()))
        .unwrap();
    let before = catalog.cache_key("me/playlists", &[]);
    let albums = catalog.cache_key("me/albums", &[]);
    *catalog.playlists.lock().await = Some((std::time::Instant::now(), BTreeMap::new()));
    std::fs::write(&config, "(spotify:(exclude_playlists:[\"Old Mix\"]),)").unwrap();
    std::fs::File::open(&config)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(10))
        .unwrap();
    assert!(catalog.reload_playlist_settings().await.unwrap());
    assert_ne!(catalog.cache_key("me/playlists", &[]), before);
    assert_eq!(catalog.cache_key("me/albums", &[]), albums);
    assert!(catalog.playlists.lock().await.is_none());
}
#[tokio::test]
async fn songs_that_arrive_with_an_album_are_not_requested_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    *catalog.cooldown.get_mut() = Some(std::time::Instant::now() + Duration::from_secs(60));
    let mut songs = [playlist_track(0), playlist_track(1)];
    let mut album = songs[0]["album"].clone();
    for song in &mut songs {
        song.as_object_mut().unwrap().remove("album");
    }
    album["rspc_track_uris"] = json!([songs[0]["uri"], songs[1]["uri"]]);
    album["rspc_tracks"] = json!(songs);
    let catalog = Arc::new(catalog);
    let tracks = catalog
        .album_tracks_many(std::slice::from_ref(&album))
        .await
        .unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[1].uri.as_deref(), songs[1]["uri"].as_str());
    assert_eq!(tracks[1].album, album["name"].as_str().unwrap());
    // Playing one of them later needs no request either.
    let uri = songs[1]["uri"].as_str().unwrap();
    assert_eq!(catalog.resolve(uri).await.unwrap().len(), 1);
}
#[tokio::test]
async fn song_info_catalog_navigation_fetches_full_releases_without_changing_library_roots() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_page(&catalog, "me/albums", 0, vec![], 0);
    cache_following(&catalog, None, vec![], None);
    let mut first = playlist_track(0);
    first["album"]["id"] = json!("fullalbum1");
    let mut second = playlist_track(1);
    second["album"]["id"] = json!("fullalbum1");
    let mut album = first["album"].clone();
    album["rspc_track_uris"] = json!([first["uri"], second["uri"]]);
    cache_page(
        &catalog,
        "artists/artist1/albums",
        0,
        vec![album.clone()],
        1,
    );
    let entry = Cached::new(&album).unwrap();
    crate::paths::write_private_file_atomic(
        &catalog.disk(&catalog.cache_key("albums/fullalbum1", &[])),
        &serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    let catalog = Arc::new(catalog);
    catalog
        .remember(vec![
            track_from_json(&first).unwrap(),
            track_from_json(&second).unwrap(),
        ])
        .await;
    catalog.albums.lock().await.insert(
        "fullalbum1".into(),
        json!({"id":"fullalbum1","rspc_partial":true,"rspc_track_uris":[first["uri"]]}),
    );
    let (_, tracks) = catalog
        .browse_catalog("rspc://catalog/album/fixture0")
        .await
        .unwrap();
    assert_eq!(
        tracks.len(),
        2,
        "opening song info's album must load more than the liked subset"
    );
    let (directories, tracks) = catalog
        .browse_catalog("rspc://catalog/artist/fixture0/Playlist%20Artist")
        .await
        .unwrap();
    assert!(tracks.is_empty());
    assert_eq!(directories.len(), 1);
    assert_eq!(
        catalog
            .browse_catalog(&directories[0])
            .await
            .unwrap()
            .1
            .len(),
        2
    );
    for tag in ["Album", "AlbumArtist", "Artist"] {
        assert!(
            catalog.spotify_tags(tag, "").await.unwrap().is_empty(),
            "{tag} must stay restricted to saved items"
        );
    }
}
#[tokio::test]
async fn library_browsers_distinguish_album_artists_and_guest_performers() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    let mut track = playlist_track(0);
    track["artists"] = json!([{"id":"guest","name":"Guest Performer"}]);
    track["album"]["artists"] = json!([{"id":"various","name":"Various Artists"}]);
    let metadata = track_from_json(&track).unwrap();
    let mut album = track["album"].clone();
    album["rspc_track_uris"] = json!([track["uri"], track["uri"]]);
    cache_page(&catalog, "artists/guest/albums", 0, vec![album.clone()], 1);
    cache_page(&catalog, "me/albums", 0, vec![json!({"album":album})], 1);
    cache_page(&catalog, "me/tracks", 0, vec![json!({"track":track})], 1);
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"guest","name":"Guest Performer"})],
        None,
    );
    let catalog = Arc::new(catalog);
    catalog.remember(vec![metadata]).await;
    // No uncached request can succeed: both the library and the full artist
    // catalog have been seeded separately.
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    assert_eq!(
        catalog.tags("AlbumArtist", "").await.unwrap(),
        ["Various Artists"]
    );
    assert_eq!(
        catalog.tags("Artist", "").await.unwrap(),
        ["Guest Performer"]
    );
    assert_eq!(
        catalog
            .tags("Album", "(Artist == 'Guest Performer')")
            .await
            .unwrap(),
        ["Playlist Album"]
    );
    let tracks = catalog
        .spotify_find(
            &filter::parse("(AlbumArtist == 'Various Artists')").unwrap(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(
        tracks.len(),
        2,
        "album order and duplicate tracks must survive metadata reuse"
    );
    assert!(
        catalog
            .spotify_find(
                &filter::parse("(AlbumArtist == 'Guest Performer')").unwrap(),
                false
            )
            .await
            .unwrap()
            .is_empty()
    );
    let wire = super::super::protocol::song(
        &super::super::queue::Entry {
            id: 1,
            track: tracks[0].clone(),
        },
        None,
    );
    assert!(wire.contains("Artist: Guest Performer\n"));
    assert!(wire.contains("AlbumArtist: Various Artists\n"));
}
#[tokio::test]
async fn album_and_album_artist_roots_only_use_saved_albums() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    let mut saved = playlist_track(0);
    saved["album"]["artists"] = json!([{"name":"Saved Album Artist"}]);
    let mut album = saved["album"].clone();
    album["rspc_track_uris"] = json!([saved["uri"]]);
    cache_page(&catalog, "me/albums", 0, vec![json!({"album":album})], 1);
    let mut liked = playlist_track(1);
    liked["album"] = json!({"id":"not-saved","name":"Liked-only Album","artists":[{"name":"Liked-only Artist"}]});
    let mut same_name = playlist_track(2);
    same_name["album"]["id"] = json!("unsaved-same-title");
    cache_page(
        &catalog,
        "me/tracks",
        0,
        vec![
            json!({"track":saved}),
            json!({"track":liked}),
            json!({"track":same_name}),
        ],
        3,
    );
    let catalog = Arc::new(catalog);
    catalog.liked().await.unwrap();
    assert_eq!(
        catalog.spotify_tags("AlbumArtist", "").await.unwrap(),
        ["Saved Album Artist"]
    );
    assert_eq!(
        catalog.spotify_tags("Album", "").await.unwrap(),
        ["Playlist Album"]
    );
    assert_eq!(
        catalog
            .spotify_find(
                &filter::parse("(AlbumArtist == 'Saved Album Artist')").unwrap(),
                false
            )
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        catalog
            .spotify_find(
                &filter::parse("(Album == 'Liked-only Album')").unwrap(),
                false
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        catalog
            .spotify_find(
                &filter::parse("(Album == 'Playlist Album')").unwrap(),
                false
            )
            .await
            .unwrap()
            .len(),
        1,
        "an unsaved album with the same title must not leak into the saved album"
    );
    assert!(
        catalog
            .spotify_find(
                &filter::parse("(AlbumArtist == 'Liked-only Artist')").unwrap(),
                false
            )
            .await
            .unwrap()
            .is_empty()
    );
}
#[tokio::test]
async fn artists_use_full_catalog_even_with_liked_tracks_without_changing_saved_album_roots() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_page(&catalog, "me/albums", 0, vec![], 0);
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"backyardigans","name":"The Backyardigans"})],
        None,
    );
    let mut track = playlist_track(0);
    track["artists"] = json!([{"id":"backyardigans","name":"The Backyardigans"}]);
    cache_page(
        &catalog,
        "me/tracks",
        0,
        vec![json!({"track":track.clone()})],
        1,
    );
    let mut unsaved = playlist_track(1);
    unsaved["artists"] = track["artists"].clone();
    let mut album = track["album"].clone();
    album["artists"] = track["artists"].clone();
    album["rspc_track_uris"] = json!([track["uri"], unsaved["uri"]]);
    cache_page(&catalog, "artists/backyardigans/albums", 0, vec![album], 1);
    let catalog = Arc::new(catalog);
    catalog
        .remember(vec![
            track_from_json(&track).unwrap(),
            track_from_json(&unsaved).unwrap(),
        ])
        .await;
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let tracks = catalog
        .spotify_find(
            &filter::parse("(Artist == 'The Backyardigans')").unwrap(),
            false,
        )
        .await
        .unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(
        catalog
            .spotify_tags("Album", "(Artist == 'The Backyardigans')")
            .await
            .unwrap(),
        ["Playlist Album"]
    );
    for tag in ["Album", "AlbumArtist"] {
        assert!(catalog.spotify_tags(tag, "").await.unwrap().is_empty());
    }
    assert!(
        catalog
            .spotify_find(
                &filter::parse("(AlbumArtist == 'The Backyardigans')").unwrap(),
                false
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        catalog
            .spotify_find(&filter::parse("(Artist == 'Unfollowed')").unwrap(), false)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn prepared_artist_reads_share_work_and_invalidation_discards_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"artist1","name":"Playlist Artist"})],
        None,
    );
    let first_track = playlist_track(0);
    let mut album = first_track["album"].clone();
    album["rspc_track_uris"] = json!([first_track["uri"]]);
    cache_page(&catalog, "artists/artist1/albums", 0, vec![album], 1);
    let catalog = Arc::new(catalog);
    catalog
        .remember(vec![track_from_json(&first_track).unwrap()])
        .await;
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let views =
        futures::future::join_all((0..12).map(|_| catalog.artist_tracks("Playlist Artist"))).await;
    let first = views[0].as_ref().unwrap();
    assert_eq!(first.len(), 1);
    assert!(
        views
            .iter()
            .all(|view| Arc::ptr_eq(first, view.as_ref().unwrap()))
    );
    catalog.cache.lock().await.clear();
    std::fs::remove_dir_all(&catalog.disk_root).unwrap();
    assert!(Arc::ptr_eq(
        first,
        &catalog.artist_tracks("Playlist Artist").await.unwrap()
    ));
    catalog.invalidate().await;
    assert!(catalog.artist_views.lock().await.is_empty());
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"artist1","name":"Playlist Artist"})],
        None,
    );
    let second_track = playlist_track(1);
    let mut album = second_track["album"].clone();
    album["rspc_track_uris"] = json!([second_track["uri"]]);
    cache_page(&catalog, "artists/artist1/albums", 0, vec![album], 1);
    catalog
        .remember(vec![track_from_json(&second_track).unwrap()])
        .await;
    let refreshed = catalog.artist_tracks("Playlist Artist").await.unwrap();
    assert!(!Arc::ptr_eq(first, &refreshed));
    assert_ne!(first[0].uri, refreshed[0].uri);
}

#[tokio::test]
async fn artists_only_lists_saved_artists_across_cursor_pages() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"saved1","name":"First Saved Artist"})],
        Some("saved1"),
    );
    cache_following(
        &catalog,
        Some("saved1"),
        vec![json!({"id":"saved2","name":"Second Saved Artist"})],
        None,
    );
    let catalog = Arc::new(catalog);
    catalog
        .remember(vec![track_from_json(&playlist_track(0)).unwrap()])
        .await;
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    assert_eq!(
        catalog.spotify_tags("Artist", "").await.unwrap(),
        ["First Saved Artist", "Second Saved Artist"]
    );
}
#[tokio::test]
async fn malformed_library_entries_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    let odd = || [json!(null), json!("text"), json!([1]), json!(7), json!({})];
    let mut artists: Vec<_> = odd().into();
    artists.push(json!({"id":"saved","name":"Saved Artist"}));
    cache_following(&catalog, None, artists, None);
    let mut albums: Vec<_> = odd().into();
    albums.push(json!({"album":{"id":"saved","name":"Saved Album"}}));
    let total = albums.len();
    cache_page(&catalog, "me/albums", 0, albums, total);
    let catalog = Arc::new(catalog);
    assert_eq!(
        catalog.artists().await.unwrap(),
        [("saved".into(), "Saved Artist".into())]
    );
    assert_eq!(catalog.saved_albums().await.unwrap().len(), total);
    assert_eq!(catalog.albums.lock().await.len(), 1);
}

#[tokio::test]
async fn artists_with_the_same_name_are_both_kept_and_repeated_cursors_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    let twins = vec![
        json!({"id":"one","name":"Twin"}),
        json!({"id":"two","name":"Twin"}),
    ];
    cache_following(&catalog, None, twins.clone(), Some("two"));
    cache_following(&catalog, Some("two"), twins, None);
    let catalog = Arc::new(catalog);
    assert_eq!(
        catalog.artists().await.unwrap(),
        [("one".into(), "Twin".into()), ("two".into(), "Twin".into())]
    );
    let items = catalog
        .library_items("path", "spotify:artist:one")
        .await
        .unwrap();
    assert!(items[0].saved);

    // An artist who was unfollowed in between sends the list back to its start.
    cache_following(&catalog, Some("two"), vec![json!(1)], Some("one"));
    cache_following(&catalog, Some("one"), vec![json!(1)], Some("two"));
    catalog.cache.lock().await.clear();
    let error = tokio::time::timeout(Duration::from_secs(5), catalog.artists())
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("did not advance"), "{error}");
}

#[tokio::test]
async fn releases_listed_without_songs_are_completed_for_an_artists_songs() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    *catalog.cooldown.get_mut() = Some(std::time::Instant::now() + Duration::from_secs(60));
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"artist1","name":"Playlist Artist"})],
        None,
    );
    let song = playlist_track(0);
    let mut album = song["album"].clone();
    album["rspc_partial"] = json!(true);
    cache_page(
        &catalog,
        "artists/artist1/albums",
        0,
        vec![
            album.clone(),
            json!({"id":"album2","name":"Unavailable","rspc_partial":true}),
        ],
        2,
    );
    album["rspc_partial"] = Value::Null;
    album["rspc_track_uris"] = json!([song["uri"]]);
    album["rspc_tracks"] = json!([song]);
    crate::paths::write_private_file_atomic(
        &catalog.disk(&catalog.cache_key("albums/album1", &[])),
        &serde_json::to_vec(&Cached::new(&album).unwrap()).unwrap(),
    )
    .unwrap();
    // One release must not cost a request for each of the others.
    let name = album["name"].as_str().unwrap();
    let catalog = Arc::new(catalog);
    let tracks = catalog.artist_release_tracks("Playlist Artist", name).await;
    assert_eq!(tracks.unwrap().len(), 1);
    assert!(catalog.artist_tracks("Playlist Artist").await.is_err());
}

#[tokio::test]
async fn clearing_the_cache_does_not_reset_the_versions_of_edited_pages() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    let catalog = Arc::new(catalog);
    catalog.invalidate_resource("me/tracks").await.unwrap();
    catalog.invalidate().await;
    let saved = std::fs::read(catalog.disk_root.join(VERSIONS)).unwrap();
    assert_eq!(
        serde_json::from_slice::<HashMap<String, u64>>(&saved).unwrap(),
        *catalog.versions.lock().unwrap()
    );
    assert_eq!(catalog.versions.lock().unwrap()["me/tracks"], 1);
}

#[tokio::test]
async fn a_failed_edit_has_the_playlist_requested_again_without_losing_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    let mix = json!({"id":"mix","name":"Mix"});
    cache_page(&catalog, "me/playlists", 0, vec![mix], 1);
    let path = "playlists/mix/tracks";
    let row = json!({"item":playlist_track(0)});
    cache_page(&catalog, path, 0, vec![row], 1);
    let catalog = Arc::new(catalog);
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
    // Tests have no connection to Spotify.
    assert!(catalog.playlist_remove("Mix", 0, 1).await.is_err());
    let query = [("limit", "100".into()), ("offset", "0".into())];
    let key = catalog.cache_key(path, &query);
    assert_eq!(catalog.cache.lock().await.get(&key).unwrap().fetched, 0);
    assert!(catalog.playlist_views.lock().await.is_empty());
    assert!(catalog.playlists.lock().await.is_none());
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
}

/// Run `read` with an answer that Spotify gave before `path` was edited.
async fn read_during_an_edit<T: Send + 'static>(
    catalog: &Arc<Catalog>,
    (path, query, answer): (&str, &[(&str, String)], Value),
    read: impl Future<Output = Result<T>> + Send + 'static,
) -> T {
    let key = catalog.cache_key(path, query);
    let gate = catalog.request_gate(&key).await;
    let request = gate.lock().await;
    let reader = tokio::spawn(read);
    while Arc::strong_count(&gate) < 2 {
        tokio::task::yield_now().await;
    }
    catalog
        .refresh_library(path, None::<std::iter::Empty<_>>)
        .await
        .unwrap();
    let answer = Arc::new(Cached::new(&answer).unwrap());
    catalog.cache.lock().await.insert(key, answer);
    drop(request);
    reader.await.unwrap().unwrap()
}

#[tokio::test]
async fn lists_requested_before_an_edit_are_not_kept_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    let catalog = Arc::new(catalog);
    let query = [("limit", "100".into()), ("offset", "0".into())];
    let answer = json!({"items":[{"id":"old","name":"Old"}],"total":1});
    let reader = Arc::clone(&catalog);
    let read = async move { reader.playlist_names().await };
    let names = read_during_an_edit(&catalog, ("me/playlists", &query, answer), read).await;
    assert_eq!(names["Old"], "old");
    assert!(catalog.playlists.lock().await.is_none());

    let answer = json!({"artists":{"items":[{"id":"old","name":"Old"}],"next":null}});
    let reader = Arc::clone(&catalog);
    let read = async move { reader.spotify_tags("Artist", "").await };
    let names = read_during_an_edit(&catalog, ("me/following", &query[..1], answer), read).await;
    assert_eq!(names, ["Old"]);
    assert!(catalog.tag_cache.lock().await.is_empty());
}

fn cache_following(catalog: &Catalog, after: Option<&str>, items: Vec<Value>, next: Option<&str>) {
    let mut query = vec![("limit", "100".to_owned())];
    if let Some(after) = after {
        query.push(("after", after.to_owned()));
    }
    let entry = Cached::new(&json!({"artists":{"items":items,"next":next.map(|_|"internal://following"),"cursors":{"after":next}}})).unwrap();
    crate::paths::write_private_file_atomic(
        &catalog.disk(&format!("me/following|{query:?}")),
        &serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
}
#[tokio::test]
async fn playlist_edits_preserve_duplicates_and_do_not_change_the_queue() {
    let catalog = Arc::new(Catalog::new(true));
    catalog.playlist_save("Copy", demo_tracks()).await.unwrap();
    let before = chrono::Utc::now();
    catalog
        .playlist_add("Copy", "spotify:track:demo1", Some(1))
        .await
        .unwrap();
    let added = catalog.playlist_tracks("Copy").await.unwrap();
    assert!(added[1].added_at.is_some_and(|date| date >= before));
    assert_eq!(added[0].added_at, demo_tracks()[0].added_at);
    catalog.playlist_remove("Copy", 0, 1).await.unwrap();
    catalog.playlist_move("Copy", 0, 1, 2).await.unwrap();
    let tracks = catalog.playlist_tracks("Copy").await.unwrap();
    assert_eq!(
        tracks.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["Second Window", "After Hours", "Morning Light"]
    );
    assert_eq!(catalog.playlist_tracks("Demo Mix").await.unwrap().len(), 3);
    assert!(
        catalog
            .playlist_add("Copy", "mpd:file.flac", None)
            .await
            .is_err()
    );
    assert!(catalog.playlist_remove("Copy", 3, 4).await.is_err());
    assert!(catalog.playlist_save("Copy", vec![]).await.is_err());
    catalog.playlist_rename("Copy", "Renamed").await.unwrap();
    catalog.playlist_clear("Renamed").await.unwrap();
    assert!(catalog.playlist_tracks("Renamed").await.unwrap().is_empty());
    catalog.playlist_delete("Renamed").await.unwrap();
    assert!(catalog.playlist_tracks("Renamed").await.is_err());
}
pub(super) fn cache_page(
    catalog: &Catalog,
    path: &str,
    offset: usize,
    items: Vec<Value>,
    total: usize,
) {
    let query = [("limit", "100".to_owned()), ("offset", offset.to_string())];
    let key = catalog.cache_key(path, &query);
    let entry = Cached::new(&json!({"items":items,"total":total,"next":null})).unwrap();
    crate::paths::write_private_file_atomic(
        &catalog.disk(&key),
        &serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
}
pub(super) fn playlist_track(index: usize) -> Value {
    json!({"uri":format!("spotify:track:fixture{index}"),"id":format!("fixture{index}"),
        "name":format!("Playlist song {index}"),"duration_ms":180000,"track_number":index+1,
        "artists":[{"id":"artist1","name":"Playlist Artist"}],
        "album":{"id":"album1","name":"Playlist Album"}})
}
#[tokio::test]
async fn cached_playlist_items_populate_the_mpd_browser_across_pages() {
    // Exercise the real, non-demo catalog reader. Every page is on disk,
    // so no account/session/network or user cache is involved.
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    cache_page(
        &catalog,
        "me/playlists",
        0,
        vec![json!({"id":"fixture-playlist","name":"Regression Mix"})],
        1,
    );
    cache_page(&catalog, "playlists/fixture-playlist/tracks", 0,
        (0..100).map(|i| json!({"added_at":"2026-01-01T00:00:00Z","item":playlist_track(i),"is_local":false})).collect(), 103);
    cache_page(
        &catalog,
        "playlists/fixture-playlist/tracks",
        100,
        vec![
            json!({"item":playlist_track(100)}),
            json!({"item":null}),
            json!({"item":playlist_track(0)}),
        ],
        103,
    );
    let catalog = Arc::new(catalog);
    let tracks = catalog.playlist_tracks("Regression Mix").await.unwrap();
    assert_eq!(tracks.len(), 102);
    assert_eq!(tracks[0].name, "Playlist song 0");
    assert_eq!(tracks[100].name, "Playlist song 100");
    assert_eq!(
        tracks[101].uri, tracks[0].uri,
        "playlist duplicates must be retained"
    );
    assert_eq!(tracks[0].artists, ["Playlist Artist"]);
    assert_eq!(tracks[0].album, "Playlist Album");
    let positions = catalog.playlist_positions("Regression Mix").await.unwrap();
    assert_eq!(
        positions.last().unwrap().0,
        102,
        "visible playlist rows must map back to original Spotify positions"
    );

    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let mut engine = super::super::engine::Engine::new(true, dir.path().join("queue.json"), tx)
        .await
        .unwrap();
    Arc::get_mut(&mut engine).unwrap().catalog = catalog;
    for args in [
        vec!["listplaylistinfo", "Regression Mix"],
        vec!["lsinfo", "Playlists/Regression Mix"],
    ] {
        let args: Vec<_> = args.into_iter().map(str::to_owned).collect();
        let reply = String::from_utf8(
            super::super::protocol::execute(&engine, &args)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            reply.lines().filter(|l| l.starts_with("file: ")).count(),
            102
        );
        assert!(reply.contains("Title: Playlist song 100\n"));
    }
    let range = vec![
        "listplaylistinfo".into(),
        "Regression Mix".into(),
        "99:102".into(),
    ];
    let reply = String::from_utf8(
        super::super::protocol::execute(&engine, &range)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reply.lines().filter(|l| l.starts_with("file: ")).count(), 3);
    assert!(reply.contains("Title: Playlist song 99\n"));
    assert!(reply.contains("Title: Playlist song 100\n"));
    super::super::protocol::execute(&engine, &["load".into(), "Regression Mix".into()])
        .await
        .unwrap();
    assert_eq!(engine.player.lock().await.queue.entries.len(), 105);
}
#[tokio::test]
async fn cached_legacy_track_envelopes_remain_supported() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().to_owned();
    cache_page(
        &catalog,
        "me/playlists",
        0,
        vec![json!({"id":"legacy","name":"Legacy Mix"})],
        1,
    );
    cache_page(
        &catalog,
        "playlists/legacy/tracks",
        0,
        vec![
            json!({"track":playlist_track(0)}),
            json!({"item":null,"track":playlist_track(1)}),
            json!({"item":null,"track":null}),
        ],
        3,
    );
    let tracks = Arc::new(catalog)
        .playlist_tracks("Legacy Mix")
        .await
        .unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[0].name, "Playlist song 0");
    assert_eq!(tracks[1].name, "Playlist song 1");
}
#[tokio::test]
async fn disk_cache_serves_concurrent_reads_without_a_spotify_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().to_owned();
    let catalog = Arc::new(catalog);
    let query = [("offset", "0".to_owned())];
    let key = format!("me/albums|{query:?}");
    let entry =
        Cached::new(&json!({"items":[{"album":{"name":"Cached album"}}],"total":1})).unwrap();
    crate::paths::write_private_file_atomic(
        &catalog.disk(&key),
        &serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    let requests = (0..20).map(|_| {
        let c = Arc::clone(&catalog);
        async move { c.get("me/albums", &[("offset", "0".into())]).await.unwrap() }
    });
    for value in futures::future::join_all(requests).await {
        assert_eq!(value["total"], 1);
    }
    catalog.invalidate().await;
    assert!(!catalog.disk(&key).exists());
    assert!(catalog.get("me/albums", &query).await.is_err());
}

#[tokio::test]
async fn artist_index_reads_one_page_without_resolving_any_track_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_following(
        &catalog,
        None,
        vec![json!({"id":"composer", "name":"Composer"})],
        None,
    );
    let albums: Vec<_> = (0..100).map(|index| json!({
        "id":format!("album{index}"), "name":format!("Release {index}"), "release_date":"2000",
        "rspc_track_uris":[format!("spotify:track:uncached{index}")]
    })).collect();
    let query = [("limit", "100".to_owned()), ("offset", "0".to_owned())];
    let key = catalog.cache_key("artists/composer/albums", &query);
    let cached =
        Cached::new(&json!({"items":albums,"next":"internal://more","total":700})).unwrap();
    crate::paths::write_private_file_atomic(
        &catalog.disk(&key),
        &serde_json::to_vec(&cached).unwrap(),
    )
    .unwrap();
    let catalog = Arc::new(catalog);
    // Missing pages and tracks fail immediately: only the first index page exists.
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let page = catalog.artist_album_page("Composer", 0).await.unwrap();
    assert_eq!(page.albums.len(), 100);
    assert_eq!(page.next, Some(100));
    assert_eq!(page.total, Some(700));
    let info = catalog.selection_info("artist", "Composer").await.unwrap();
    assert!(
        info.contains(&("Releases".into(), "700".into())),
        "Artist info must use the reported total without requesting every page"
    );
    assert_eq!(catalog.tracks.lock().await.len(), 0);
    assert_eq!(catalog.albums.lock().await.len(), 100);
    catalog.cache.lock().await.clear();
    std::fs::remove_dir_all(&catalog.disk_root).unwrap();
    assert_eq!(
        catalog
            .artist_album_page("Composer", 0)
            .await
            .unwrap()
            .albums
            .len(),
        100
    );
    assert!(catalog.artist_album_page("Composer", 1).await.is_err());
    catalog
        .invalidate_artist_view("artists/composer/albums")
        .await;
    assert!(catalog.artist_pages.lock().await.is_empty());
}

#[tokio::test]
async fn artist_scoped_album_excludes_other_performers_without_refetching_the_album() {
    let catalog = Arc::new(Catalog::new(false));
    let mut a = demo_tracks().remove(0);
    a.uri = Some("spotify:track:a".into());
    a.artists = vec!["Composer".into()];
    let mut b = a.clone();
    b.uri = Some("spotify:track:b".into());
    b.artists = vec!["Other performer".into()];
    catalog.remember(vec![a.clone(), b]).await;
    catalog.albums.lock().await.insert(
        "compilation".into(),
        json!({"rspc_track_uris":["spotify:track:a","spotify:track:b"]}),
    );
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let tracks = catalog
        .resolve("rspc://artist-album/spotify/compilation?artist=Composer")
        .await
        .unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].uri, a.uri);
}

#[tokio::test]
async fn prefetching_new_detail_pages_does_not_reset_library_browsers() {
    let dir = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = dir.path().join("catalog");
    let catalog = Arc::new(catalog);
    catalog
        .cache_response(0, "detail", "artists/artist/albums", json!({"items":[1]}))
        .await;
    assert_eq!(catalog.content_revision.load(Ordering::Relaxed), 0);
    catalog
        .cache_response(0, "root", "me/following", json!({"artists":[]}))
        .await;
    assert_eq!(catalog.content_revision.load(Ordering::Relaxed), 1);
    catalog
        .cache_response(0, "detail", "artists/artist/albums", json!({"items":[2]}))
        .await;
    assert_eq!(catalog.content_revision.load(Ordering::Relaxed), 2);
    catalog
        .cache_response(0, "detail", "artists/artist/albums", json!({"items":[2]}))
        .await;
    assert_eq!(catalog.content_revision.load(Ordering::Relaxed), 2);
    tokio::task::yield_now().await;
    drop(catalog.disk_writes.lock().await);
}

#[tokio::test]
async fn album_recency_uses_library_dates_and_never_playlist_dates() {
    let directory = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = directory.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    let raw = playlist_track(0);
    let mut album = raw["album"].clone();
    album["uri"] = json!("spotify:album:album1");
    album["rspc_track_uris"] = json!([raw["uri"]]);
    cache_page(
        &catalog,
        "me/albums",
        0,
        vec![json!({"album":album,"added_at":"2026-01-02T00:00:00Z"})],
        1,
    );
    cache_page(
        &catalog,
        "me/tracks",
        0,
        vec![json!({"track":raw,"added_at":"2026-01-01T00:00:00Z"})],
        1,
    );
    let catalog = Arc::new(catalog);
    let mut cached = track_from_json(&raw).unwrap();
    cached.added_at = Some("2099-01-01T00:00:00Z".parse().unwrap());
    catalog.remember(vec![cached]).await;
    *catalog.cooldown.lock().await = Some(std::time::Instant::now() + Duration::from_secs(60));
    let tracks = catalog
        .album_tracks_many(std::slice::from_ref(&album))
        .await
        .unwrap();
    assert_eq!(
        tracks[0].added_at, None,
        "playlist metadata must not leak into album recency"
    );
    catalog.saved_albums().await.unwrap();
    let tracks = catalog
        .album_tracks_many(std::slice::from_ref(&album))
        .await
        .unwrap();
    assert_eq!(
        tracks[0].added_at.unwrap().to_rfc3339(),
        "2026-01-02T00:00:00+00:00"
    );
    catalog.liked().await.unwrap();
    let tracks = catalog
        .album_tracks_many(std::slice::from_ref(&album))
        .await
        .unwrap();
    assert_eq!(
        tracks[0].added_at.unwrap().to_rfc3339(),
        "2026-01-01T00:00:00+00:00"
    );
    catalog.set_library_dates("spotify:track:", []).await;
    let tracks = catalog.album_tracks_many(&[album]).await.unwrap();
    assert_eq!(
        tracks[0].added_at.unwrap().to_rfc3339(),
        "2026-01-02T00:00:00+00:00"
    );
}

#[tokio::test]
async fn playlist_save_modes_preserve_validation_before_replacing_tracks() {
    for demo in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let mut catalog = Catalog::new(demo);
        catalog.disk_root = directory.path().join("catalog");
        let catalog = Arc::new(catalog);
        for mode in ["create", "replace", "append"] {
            for uri in [None, Some("mpd:local.flac")] {
                let track = TrackInfo {
                    uri: uri.map(str::to_owned),
                    ..TrackInfo::default()
                };
                assert!(
                    catalog
                        .playlist_save_with_mode("Demo Mix", vec![track], mode)
                        .await
                        .is_err()
                );
            }
        }
        if !demo {
            assert!(
                catalog
                    .playlist_save_with_mode(
                        "Demo Mix",
                        vec![TrackInfo {
                            uri: Some("spotify:track:not-a-valid-id".into()),
                            ..TrackInfo::default()
                        }],
                        "replace"
                    )
                    .await
                    .is_err()
            );
        } else {
            assert_eq!(
                catalog.playlist_tracks("Demo Mix").await.unwrap(),
                demo_tracks()
            );
        }
        let error = catalog
            .playlist_save_with_mode("", vec![], "invalid")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "invalid playlist save mode");
    }
    let catalog = Arc::new(Catalog::new(true));
    for uri in [
        "spotify:track:demo1",
        "mpd:spotify:track:demo1",
        "mpd:bad\npath",
    ] {
        let track = TrackInfo {
            uri: Some(uri.into()),
            ..TrackInfo::default()
        };
        for mode in ["create", "replace", "append"] {
            assert!(
                catalog
                    .playlist_save_with_mode("Local Playlists/Copy", vec![track.clone()], mode)
                    .await
                    .is_err()
            );
        }
    }
}

#[tokio::test]
async fn playlist_save_modes_require_existing_spotify_targets_without_a_session() {
    let directory = tempfile::tempdir().unwrap();
    let mut catalog = Catalog::new(false);
    catalog.disk_root = directory.path().join("catalog");
    catalog.versions.get_mut().unwrap().clear();
    cache_page(
        &catalog,
        "me/playlists",
        0,
        vec![json!({"id":"existing", "name":"Existing"})],
        1,
    );
    let catalog = Arc::new(catalog);
    assert_eq!(
        catalog
            .playlist_save("Existing", vec![])
            .await
            .unwrap_err()
            .to_string(),
        "playlist already exists"
    );
    for mode in ["replace", "append"] {
        assert_eq!(
            catalog
                .playlist_save_with_mode("Missing", vec![], mode)
                .await
                .unwrap_err()
                .to_string(),
            "playlist not found"
        );
    }
}

#[tokio::test]
async fn playlist_save_modes_write_local_playlists_without_touching_the_mpd_queue() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};

    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufStream::new(stream);
        stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
        stream.flush().await.unwrap();
        for (expected, response) in [
            ("listplaylists", "OK\n"),
            ("playlistadd \"Copy\" \"first.flac\"", "OK\n"),
            ("playlistadd \"Copy\" \"second.flac\"", "OK\n"),
            ("listplaylists", "playlist: Copy\nOK\n"),
            ("listplaylists", "playlist: Copy\nOK\n"),
            ("playlistadd \"Copy\" \"second.flac\"", "OK\n"),
            ("listplaylists", "playlist: Copy\nOK\n"),
            ("playlistclear \"Copy\"", "OK\n"),
            ("listplaylists", "playlist: Copy\nOK\n"),
            ("listplaylists", "OK\n"),
            ("listplaylists", "OK\n"),
        ] {
            loop {
                let mut command = String::new();
                stream.read_line(&mut command).await.unwrap();
                assert!(!command.is_empty(), "missing command: {expected}");
                if command.trim_end() == "ping" {
                    stream.write_all(b"OK\n").await.unwrap();
                    stream.flush().await.unwrap();
                    continue;
                }
                assert_eq!(command.trim_end(), expected);
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
                break;
            }
        }
    });
    let mut catalog = Catalog::new(true);
    Arc::get_mut(&mut catalog.local).unwrap().settings.address =
        address.to_string_lossy().into_owned();
    let catalog = Arc::new(catalog);
    let first = TrackInfo {
        uri: Some("mpd:first.flac".into()),
        ..TrackInfo::default()
    };
    let second = TrackInfo {
        uri: Some("mpd:second.flac".into()),
        ..TrackInfo::default()
    };
    let name = "Local Playlists/Copy";
    let operations = async {
        catalog
            .playlist_save(name, vec![first, second.clone()])
            .await
            .unwrap();
        assert!(catalog.playlist_save(name, vec![]).await.is_err());
        catalog
            .playlist_save_with_mode(name, vec![second], "append")
            .await
            .unwrap();
        catalog
            .playlist_save_with_mode(name, vec![], "replace")
            .await
            .unwrap();
        catalog
            .playlist_save_with_mode(name, vec![], "append")
            .await
            .unwrap();
        for mode in ["replace", "append"] {
            assert_eq!(
                catalog
                    .playlist_save_with_mode("Local Playlists/Missing", vec![], mode)
                    .await
                    .unwrap_err()
                    .to_string(),
                "playlist not found"
            );
        }
        server.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), operations)
        .await
        .unwrap();
}
