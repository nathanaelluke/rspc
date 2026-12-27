//! Tests of the catalog as a whole. Replies come from the disk cache, because
//! nothing here is signed in.
use super::{
    find::prefer_local_tracks,
    replies::{Reply, VERSIONS},
    *,
};
use crate::{
    daemon::{engine::Engine, protocol},
    model::ArtistRef,
    spotify::{
        CollectionEdit, demo,
        reads::{
            AlbumById, ArtistAlbums, FollowedArtists, FollowedPeople, List, PAGE_SIZE, PageOf,
            Playlists, PublicPlaylists, Read, SavedAlbums, SongList, Tracks,
        },
        records::{Album, Page, Playlist, Profile},
    },
};
use std::{sync::atomic::Ordering, time::Duration};

pub(super) const DAY: u64 = 24 * 60 * 60;

/// A catalog that is signed out, with an empty cache.
pub(super) fn offline() -> (tempfile::TempDir, Arc<Catalog>) {
    let dir = tempfile::tempdir().unwrap();
    let account = Account::spotify(None);
    let catalog = Catalog::new(account, Some(dir.path().join("cache/account")));
    (dir, Arc::new(catalog))
}
async fn open(catalog: &Arc<Catalog>, path: &str) -> Contents {
    let folder = Folder::parse(path).unwrap().unwrap();
    catalog.open(&folder).await.unwrap()
}
fn demo_catalog() -> Arc<Catalog> {
    Arc::new(Catalog::new(Account::demo(), None))
}

impl Catalog {
    pub(super) fn seed<R: Read>(&self, read: &R, reply: &R::Reply) {
        self.seed_old(read, reply, 0);
    }
    pub(super) fn seed_old<R: Read>(&self, read: &R, reply: &R::Reply, age: u64) {
        let mut reply = Reply::new(reply).unwrap();
        reply.fetched -= age;
        self.replies.seed(read, &self.settings.lock().rules, &reply);
    }
    /// Put a whole list into the cache.
    pub(super) fn seed_list<L: List>(&self, list: L, items: &[L::Item]) {
        self.seed_old_list(list, items, 0);
    }
    pub(super) fn seed_old_list<L: List>(&self, list: L, items: &[L::Item], age: u64) {
        for offset in (0..items.len().max(1)).step_by(PAGE_SIZE) {
            let page = items.iter().skip(offset).take(PAGE_SIZE);
            let page = Page {
                items: page.cloned().collect(),
                total: items.len(),
            };
            let list = list.clone();
            self.seed_old(&PageOf { list, offset }, &page, age);
        }
    }
    pub(super) fn seed_songs(&self, list: SongList, songs: &[TrackInfo]) {
        let songs: Vec<_> = songs.iter().cloned().map(Some).collect();
        self.seed_list(list, &songs);
    }
    pub(super) async fn forget_files(&self) {
        self.replies.forget_memory().await;
        std::fs::remove_dir_all(self.replies.directory().unwrap()).unwrap();
    }
}

pub(super) fn playlist_songs(id: &str) -> SongList {
    SongList::Playlist(id.into())
}
pub(super) fn song(index: u32) -> TrackInfo {
    TrackInfo {
        uri: Some(format!("spotify:track:song{index}")),
        id: Some(format!("song{index}")),
        name: format!("Song {index}"),
        duration_ms: 180_000,
        artists: vec!["Some Artist".into()],
        artist_refs: vec![credit("artist1", "Some Artist")],
        album: "Some Album".into(),
        album_id: Some("album1".into()),
        track_number: index + 1,
        ..TrackInfo::default()
    }
}
pub(super) fn credit(id: &str, name: &str) -> ArtistRef {
    ArtistRef {
        id: Some(id.into()),
        name: name.into(),
    }
}
fn by(track: TrackInfo, id: &str, name: &str) -> TrackInfo {
    TrackInfo {
        artists: vec![name.into()],
        artist_refs: vec![credit(id, name)],
        ..track
    }
}
/// The album of the first of these songs.
pub(super) fn album_of(songs: &[&TrackInfo]) -> Album {
    Album {
        id: songs[0].album_id.clone().unwrap(),
        name: songs[0].album.clone(),
        artists: songs[0].artist_refs.clone(),
        release_date: "2000".into(),
        track_uris: songs.iter().filter_map(|song| song.uri.clone()).collect(),
        ..Album::default()
    }
}
pub(super) fn profile(id: &str, name: &str) -> Profile {
    Profile {
        id: id.into(),
        name: name.into(),
    }
}
pub(super) fn playlist(id: &str, name: &str) -> Playlist {
    Playlist {
        id: id.into(),
        name: name.into(),
        ..Playlist::default()
    }
}
fn uris(tracks: &[TrackInfo]) -> Vec<&str> {
    tracks
        .iter()
        .filter_map(|track| track.uri.as_deref())
        .collect()
}

#[tokio::test]
async fn search_falls_back_to_loaded_songs() {
    let (_dir, catalog) = offline();
    for list in [SongList::Liked, playlist_songs("public")] {
        catalog.seed_songs(list.clone(), &[song(1), song(2)]);
        catalog.songs(&list).await.unwrap();
    }
    let query = "(Title contains 'SONG 2') AND (Artist contains 'some')";
    let query = filter::parse(query).unwrap();
    let tracks = catalog.spotify_find(&query, true).await.unwrap();
    assert_eq!(uris(&tracks), ["spotify:track:song2"]);
    assert!(catalog.notice().unwrap().contains("already loaded"));
    let missing = filter::parse("(Title contains 'absent')").unwrap();
    assert!(catalog.spotify_find(&missing, true).await.is_err());
}

#[tokio::test]
async fn followed_people_are_shown_without_the_saved_playlists() {
    let (_dir, catalog) = offline();
    catalog.seed(&FollowedPeople, &vec![profile("alice", "Alice")]);
    let people = open(&catalog, "People").await.directories;
    assert_eq!(people, ["People/profile/alice/Alice"]);
}

#[tokio::test]
async fn the_library_has_liked_songs_even_if_albums_cannot_be_loaded() {
    let (_dir, catalog) = offline();
    catalog.seed_songs(SongList::Liked, &[song(0)]);
    catalog.seed_list(SavedAlbums, &[album_of(&[&song(1)])]);
    let tracks = catalog.library_tracks().await.unwrap();
    assert_eq!(uris(&tracks), ["spotify:track:song0"]);
}

#[tokio::test]
async fn the_library_has_each_song_once() {
    let (_dir, catalog) = offline();
    let (liked, other) = (song(0), song(1));
    catalog.seed_songs(SongList::Liked, std::slice::from_ref(&liked));
    catalog.seed_list(SavedAlbums, &[album_of(&[&liked, &other, &liked])]);
    catalog.remember(vec![liked, other]).await;
    let tracks = catalog.library_tracks().await.unwrap();
    assert_eq!(
        uris(&tracks),
        ["spotify:track:song0", "spotify:track:song1"]
    );
}

#[test]
fn songs_on_different_discs_are_not_copies() {
    let spotify = TrackInfo {
        name: "Intro".into(),
        album: "Concert".into(),
        artists: vec!["Artist".into()],
        duration_ms: 60_000,
        track_number: 1,
        disc_number: 2,
        ..song(0)
    };
    let local = crate::daemon::local::tracks(
        b"file: Concert/Disc1/01.flac\nTitle: Intro\nAlbum: Concert\nArtist: Artist\nTrack: 1\nDisc: 1/2\nduration: 60\n",
    );
    let merged = |disc_number| {
        let spotify = TrackInfo {
            disc_number,
            ..spotify.clone()
        };
        prefer_local_tracks(vec![spotify], local.clone())
    };
    assert_eq!(merged(2).len(), 2);
    assert_eq!(merged(1), local);
    // Spotify does not always say.
    assert_eq!(merged(0), local);
}

#[test]
fn local_copies_replace_songs_on_spotify() {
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
    let changes: [fn(&mut TrackInfo); 10] = [
        |track| track.album = "Other release".into(),
        |track| track.artists = vec!["Other artist".into()],
        |track| track.duration_ms = 110_000,
        |track| track.track_number = 2,
        |track| track.is_playable = false,
        |track| track.duration_ms = 0,
        |track| track.name.push_str("(live)"),
        |track| track.artists = vec![" ".into()],
        |track| track.album.clear(),
        |track| {
            track.uri = Some("mpd:https://example.test/stream".into());
            track.is_local = false;
        },
    ];
    for change in changes {
        let mut different = local.clone();
        change(&mut different);
        assert_eq!(
            prefer_local_tracks(vec![spotify.clone()], vec![different.clone()]),
            vec![spotify.clone(), different]
        );
    }
    let renamed = |track: &TrackInfo, name: &str| TrackInfo {
        name: name.into(),
        ..track.clone()
    };
    let spotify_only = renamed(&spotify, "Spotify only");
    let local_only = renamed(&local, "Local only");
    assert_eq!(
        prefer_local_tracks(
            vec![spotify_only.clone(), spotify.clone()],
            vec![local.clone(), local_only.clone()]
        ),
        vec![spotify_only, local.clone(), local_only],
    );
    let twice = |track: &TrackInfo| vec![track.clone(), track.clone()];
    assert_eq!(
        prefer_local_tracks(twice(&spotify), vec![]),
        twice(&spotify)
    );
    assert_eq!(prefer_local_tracks(vec![], twice(&local)), twice(&local));
}

#[tokio::test]
async fn liking_songs_does_not_change_playlists() {
    let catalog = demo_catalog();
    let original = catalog.liked().await.unwrap();
    let uri = original[1].uri.clone().unwrap();
    let edit = |edit| {
        let catalog = Arc::clone(&catalog);
        let uris = [uri.clone(), uri.clone()];
        async move { catalog.edit_liked(&uris, edit).await.unwrap() }
    };
    assert_eq!(edit(CollectionEdit::Remove).await, (0, 1));
    assert_eq!(catalog.liked().await.unwrap().len(), 2);
    let before = chrono::Utc::now();
    assert_eq!(edit(CollectionEdit::Add).await, (1, 0));
    assert_eq!(edit(CollectionEdit::Add).await, (0, 0));
    let liked = catalog.liked().await.unwrap();
    assert_eq!(liked[0].uri, original[1].uri);
    assert!(liked[0].added_at.is_some_and(|date| date >= before));
    assert_eq!(catalog.playlist_tracks("Demo Mix").await.unwrap(), original);
    let file = ["mpd:file.flac".into()];
    let result = catalog.edit_liked(&file, CollectionEdit::Add).await;
    assert!(result.is_err());
}

#[test]
fn accounts_have_separate_caches() {
    let first = account_directory(Some("first-user"));
    assert_eq!(first, account_directory(Some("first-user")));
    assert_ne!(first, account_directory(Some("second-user")));
    assert!(!first.contains("first-user"));
    assert_ne!(account_directory(None), account_directory(None));
}

#[tokio::test]
async fn albums_and_artists_of_a_song_need_an_id() {
    let catalog = demo_catalog();
    let uri = "spotify:track:new";
    let track = TrackInfo {
        uri: Some(uri.into()),
        album_id: Some("newalbum".into()),
        artist_refs: vec![
            credit("newartist", "An artist"),
            ArtistRef {
                id: None,
                name: "Somebody else".into(),
            },
        ],
        ..song(0)
    };
    let local = TrackInfo {
        uri: Some("mpd:local.flac".into()),
        is_local: true,
        ..track.clone()
    };
    catalog.remember(vec![track, local]).await;
    let items = catalog
        .library_items(SelectionKind::Track, uri)
        .await
        .unwrap();
    let items: Vec<_> = items.iter().map(|item| (&*item.uri, item.saved)).collect();
    assert_eq!(
        items,
        [
            ("spotify:album:newalbum", false),
            ("spotify:artist:newartist", false)
        ]
    );
    let local = catalog
        .library_items(SelectionKind::Track, "mpd:local.flac")
        .await;
    assert!(local.unwrap().is_empty());
}

#[tokio::test]
async fn items_only_load_the_collection_they_can_be_in() {
    let (_dir, albums) = offline();
    albums.seed_list(SavedAlbums, &[album_of(&[&song(0)])]);
    let (_dir, artists) = offline();
    artists.seed_list(FollowedArtists, &[profile("artist1", "Some Artist")]);
    for (catalog, kind, name, uri) in [
        (
            albums,
            SelectionKind::Album,
            "Some Album",
            "spotify:album:album1",
        ),
        (
            artists,
            SelectionKind::Artist,
            "Some Artist",
            "spotify:artist:artist1",
        ),
    ] {
        let items = catalog.library_items(kind, name).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].uri, uri);
        assert!(items[0].saved);
    }
}

#[test]
fn entries_with_the_same_name_all_get_a_label() {
    let mut names = BTreeMap::new();
    for (name, id) in [
        ("Curator", "abcdefgh一"),
        ("Curator", "abcdefg二"),
        ("Curator", "abcdefgh三"),
        ("Curator [abcdefg二]", "fourth"),
    ] {
        insert_named(&mut names, name.into(), id.into());
    }
    let mut ids: Vec<_> = names.into_values().collect();
    ids.sort();
    assert_eq!(ids, ["abcdefgh一", "abcdefgh三", "abcdefg二", "fourth"]);
}

#[tokio::test]
async fn an_old_reply_is_not_saved_after_clearing_the_cache() {
    let (_dir, catalog) = offline();
    catalog.remember(vec![song(0)]).await;
    catalog.keep_albums(vec![album_of(&[&song(0)])]).await;
    let read = Tracks(vec!["song0".into()]);
    let key = catalog.replies.key(&read, &Default::default());
    let writing = catalog.replies.writing.lock().await;
    let (replies, saved_key) = (Arc::clone(&catalog.replies), key.clone());
    let reply = Arc::new(Reply::new(&vec![song(0)]).unwrap());
    let saving = tokio::spawn(async move { replies.save(&saved_key, 0, reply).await });
    let cleared = Arc::clone(&catalog);
    let clearing = tokio::spawn(async move { cleared.invalidate().await });
    while catalog.replies.generation() == 0 {
        tokio::task::yield_now().await;
    }
    drop(writing);
    saving.await.unwrap().unwrap();
    clearing.await.unwrap();
    assert_eq!(catalog.tracks.lock().await.len(), 0);
    assert!(catalog.views.albums.lock().await.is_empty());
    assert!(!catalog.replies.file(&key).exists());
}

#[tokio::test]
async fn profiles_list_public_playlists() {
    let (_dir, catalog) = offline();
    catalog.settings.lock().rules.exclude_playlists = vec!["Hidden".into()];
    let saved = Playlist {
        owner: "bob".into(),
        ..playlist("saved", "Workout")
    };
    catalog.seed_list(Playlists, &[saved]);
    catalog.seed(&FollowedPeople, &vec![profile("alice", "Alice")]);
    let public = vec![
        playlist("public1", "Public Mix"),
        playlist("hidden1", "Hidden"),
    ];
    catalog.seed(&PublicPlaylists("alice".into()), &public);
    catalog.seed(&PublicPlaylists("bob".into()), &Vec::new());
    catalog.seed_songs(playlist_songs("public1"), &[song(0)]);

    let people = open(&catalog, "People").await.directories;
    assert_eq!(
        people,
        [
            "People/profile/alice/Alice",
            "People/profile/bob/Curator of Workout"
        ]
    );
    let playlists = open(&catalog, &people[0]).await.directories;
    assert_eq!(playlists, ["People/playlist/public1/Public Mix"]);
    assert!(open(&catalog, &people[1]).await.directories.is_empty());
    let songs = open(&catalog, &playlists[0]).await.songs;
    assert_eq!(songs.len(), 1);
}

#[tokio::test]
async fn excluded_playlists_are_part_of_the_cache_key() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config.ron");
    let write = |text: &str, seconds| {
        std::fs::write(&config, text).unwrap();
        let time = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
        let file = std::fs::File::open(&config).unwrap();
        file.set_modified(time).unwrap();
    };
    write("(spotify:(exclude_folders:[\"archive\"]),)", 5);
    let (_dir, catalog) = offline();
    let configured = catalog.settings.lock().configure(Some(config.clone()));
    configured.unwrap();
    let keys = || {
        let rules = catalog.settings.lock().rules.clone();
        let playlists = PageOf {
            list: Playlists,
            offset: 0,
        };
        let albums = PageOf {
            list: SavedAlbums,
            offset: 0,
        };
        let replies = &catalog.replies;
        (
            replies.key(&playlists, &rules),
            replies.key(&albums, &rules),
        )
    };
    let before = keys();
    catalog.seed_list(Playlists, &[]);
    catalog.playlist_names().await.unwrap();
    write("(spotify:(exclude_playlists:[\"Old Mix\"]),)", 10);
    assert!(catalog.reload_settings().await.unwrap());
    let after = keys();
    assert_ne!(after.0, before.0);
    assert_eq!(after.1, before.1);
    assert!(catalog.views.playlists.fresh(&()).await.is_none());
}

#[tokio::test]
async fn album_and_artist_of_a_song_can_be_listed() {
    let (_dir, catalog) = offline();
    let songs = [song(0), song(1)];
    let album = album_of(&[&songs[0], &songs[1]]);
    catalog.seed_list(SavedAlbums, &[]);
    catalog.seed_list(FollowedArtists, &[]);
    catalog.seed_list(ArtistAlbums("artist1".into()), std::slice::from_ref(&album));
    catalog.seed(&AlbumById("album1".into()), &album);
    catalog.remember(songs.into()).await;
    let tracks = open(&catalog, "rspc://catalog/album/song0").await.songs;
    assert_eq!(tracks.len(), 2);
    let directories = open(&catalog, "rspc://catalog/artist/song0/Some%20Artist")
        .await
        .directories;
    assert_eq!(
        directories,
        ["rspc://catalog/release/album1/2000 Some Album [album]"]
    );
    let tracks = open(&catalog, &directories[0]).await.songs;
    assert_eq!(tracks.len(), 2);
    for tag in ["Album", "AlbumArtist", "Artist"] {
        let tags = catalog.spotify_tags(tag, "", &[]).await.unwrap();
        assert!(tags.is_empty(), "{tag} has something that is not saved");
    }
}

#[tokio::test]
async fn album_artists_and_guests_are_told_apart() {
    let (_dir, catalog) = offline();
    let track = TrackInfo {
        album_artists: vec!["Various Artists".into()],
        ..by(song(0), "guest", "Guest Performer")
    };
    let album = Album {
        artists: vec![credit("various", "Various Artists")],
        ..album_of(&[&track, &track])
    };
    catalog.seed_list(ArtistAlbums("guest".into()), std::slice::from_ref(&album));
    catalog.seed_list(SavedAlbums, &[album]);
    catalog.seed_songs(SongList::Liked, std::slice::from_ref(&track));
    catalog.seed_list(FollowedArtists, &[profile("guest", "Guest Performer")]);
    catalog.remember(vec![track]).await;
    let by_guest = "(Artist == 'Guest Performer')";
    for (tag, query, expected) in [
        ("AlbumArtist", "", "Various Artists"),
        ("Artist", "", "Guest Performer"),
        ("Album", by_guest, "Some Album"),
    ] {
        assert_eq!(catalog.tags(tag, query).await.unwrap(), [expected]);
    }
    let find = |query: &str| {
        let (catalog, query) = (Arc::clone(&catalog), filter::parse(query).unwrap());
        async move { catalog.spotify_find(&query, false).await.unwrap() }
    };
    // Songs that an album has twice stay in it twice.
    let tracks = find("(AlbumArtist == 'Various Artists')").await;
    assert_eq!(tracks.len(), 2);
    assert!(find("(AlbumArtist == 'Guest Performer')").await.is_empty());
    let entry = crate::daemon::queue::Entry {
        id: 1,
        track: tracks[0].clone(),
    };
    let reply = protocol::song(&entry, None);
    assert!(reply.contains("Artist: Guest Performer\n"));
    assert!(reply.contains("AlbumArtist: Various Artists\n"));
}

#[tokio::test]
async fn albums_and_their_artists_have_to_be_saved() {
    let (_dir, catalog) = offline();
    let saved = song(0);
    let album = Album {
        artists: vec![credit("saved", "Saved Album Artist")],
        ..album_of(&[&saved])
    };
    catalog.seed_list(SavedAlbums, &[album]);
    let liked = TrackInfo {
        album: "Liked-only Album".into(),
        album_id: Some("notsaved".into()),
        album_artists: vec!["Liked-only Artist".into()],
        ..song(1)
    };
    let same_name = TrackInfo {
        album_id: Some("sametitle".into()),
        ..song(2)
    };
    let saved = TrackInfo {
        album_artists: vec!["Saved Album Artist".into()],
        ..saved
    };
    catalog.seed_songs(SongList::Liked, &[saved, liked, same_name]);
    catalog.liked().await.unwrap();
    let artists = catalog.spotify_tags("AlbumArtist", "", &[]).await.unwrap();
    assert_eq!(artists, ["Saved Album Artist"]);
    let albums = catalog.spotify_tags("Album", "", &[]).await.unwrap();
    assert_eq!(albums, ["Some Album"]);
    for (query, count) in [
        ("(AlbumArtist == 'Saved Album Artist')", 1),
        ("(Album == 'Some Album')", 1),
        ("(Album == 'Liked-only Album')", 0),
        ("(AlbumArtist == 'Liked-only Artist')", 0),
    ] {
        let filters = filter::parse(query).unwrap();
        let tracks = catalog.spotify_find(&filters, false).await.unwrap();
        assert_eq!(tracks.len(), count, "{query}");
    }
}

#[tokio::test]
async fn followed_artists_have_all_their_songs() {
    let (_dir, catalog) = offline();
    let songs = [song(0), song(1)].map(|song| by(song, "band", "The Band"));
    catalog.seed_list(SavedAlbums, &[]);
    catalog.seed_list(FollowedArtists, &[profile("band", "The Band")]);
    catalog.seed_songs(SongList::Liked, &songs[..1]);
    let album = album_of(&[&songs[0], &songs[1]]);
    catalog.seed_list(ArtistAlbums("band".into()), &[album]);
    catalog.remember(songs.into()).await;
    for (query, count) in [
        ("(Artist == 'The Band')", 2),
        ("(AlbumArtist == 'The Band')", 0),
        ("(Artist == 'Unfollowed')", 0),
    ] {
        let filters = filter::parse(query).unwrap();
        let tracks = catalog.spotify_find(&filters, false).await.unwrap();
        assert_eq!(tracks.len(), count, "{query}");
    }
    let filters = filter::parse("(Artist == 'The Band')").unwrap();
    let albums = catalog
        .spotify_tags("Album", "(Artist == 'The Band')", &filters)
        .await;
    assert_eq!(albums.unwrap(), ["Some Album"]);
    for tag in ["Album", "AlbumArtist"] {
        assert!(catalog.spotify_tags(tag, "", &[]).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn the_songs_of_an_artist_are_only_collected_once() {
    let (_dir, catalog) = offline();
    let seed = |song: TrackInfo| {
        catalog.seed_list(FollowedArtists, &[profile("artist1", "Some Artist")]);
        catalog.seed_list(ArtistAlbums("artist1".into()), &[album_of(&[&song])]);
        catalog.remember(vec![song])
    };
    seed(song(0)).await;
    let reads = (0..12).map(|_| catalog.artist_tracks("Some Artist"));
    let reads = futures::future::join_all(reads).await;
    let first = reads[0].as_ref().unwrap();
    assert_eq!(first.len(), 1);
    assert!(
        reads
            .iter()
            .all(|read| Arc::ptr_eq(first, read.as_ref().unwrap()))
    );
    catalog.forget_files().await;
    let again = catalog.artist_tracks("Some Artist").await.unwrap();
    assert!(Arc::ptr_eq(first, &again));
    catalog.invalidate().await;
    seed(song(1)).await;
    let refreshed = catalog.artist_tracks("Some Artist").await.unwrap();
    assert_eq!(uris(&refreshed), ["spotify:track:song1"]);
}

#[tokio::test]
async fn artists_are_sorted_and_only_the_followed_ones() {
    let (_dir, catalog) = offline();
    let artists = [
        ("b", "Second"),
        ("a", "First"),
        ("c", "Twin"),
        ("d", "Twin"),
        ("c", "Twin"),
    ];
    let artists = artists.map(|(id, name)| profile(id, name));
    catalog.seed_list(FollowedArtists, &artists);
    catalog.remember(vec![song(0)]).await;
    let found = catalog.artists().await.unwrap();
    let ids: Vec<_> = found.iter().map(|artist| &*artist.id).collect();
    assert_eq!(ids, ["a", "b", "c", "d"]);
    let tags = catalog.spotify_tags("Artist", "", &[]).await.unwrap();
    assert_eq!(tags, ["First", "Second", "Twin"]);
    let items = catalog
        .library_items(SelectionKind::Path, "spotify:artist:c")
        .await;
    assert!(items.unwrap()[0].saved);
}

#[tokio::test]
async fn artist_releases_load_songs_separately() {
    let (_dir, catalog) = offline();
    let known = song(0);
    let unknown = TrackInfo {
        album: "Other Album".into(),
        ..song(1)
    };
    catalog.seed_list(FollowedArtists, &[profile("artist1", "Some Artist")]);
    let albums = [album_of(&[&known]), album_of(&[&unknown])];
    catalog.seed_list(ArtistAlbums("artist1".into()), &albums);
    catalog.remember(vec![known]).await;
    let tracks = catalog
        .artist_release_tracks("Some Artist", "Some Album")
        .await;
    assert_eq!(tracks.unwrap().len(), 1);
    assert!(catalog.artist_tracks("Some Artist").await.is_err());
}

#[tokio::test]
async fn clearing_the_cache_keeps_the_versions() {
    let (_dir, catalog) = offline();
    let liked = Resource::Songs(SongList::Liked);
    catalog.forget(&liked).await.unwrap();
    catalog.invalidate().await;
    let directory = catalog.replies.directory().unwrap().clone();
    assert!(directory.join(VERSIONS).exists());
    let restarted = Replies::new(Some(directory));
    assert_eq!(restarted.version(&liked), 1);
}

#[tokio::test]
async fn a_failed_edit_requests_the_playlist_again() {
    let (_dir, catalog) = offline();
    catalog.seed_list(Playlists, &[playlist("mix", "Mix")]);
    let list = playlist_songs("mix");
    catalog.seed_songs(list.clone(), &[song(0)]);
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
    // This fails, because nobody is signed in.
    assert!(
        catalog
            .edit_playlist("Mix", PlaylistEdit::Remove((0..1).into()))
            .await
            .is_err()
    );
    let page = PageOf {
        list: list.clone(),
        offset: 0,
    };
    let key = catalog.replies.key(&page, &Default::default());
    assert_eq!(catalog.replies.in_memory(&key).await.unwrap().fetched, 0);
    assert_eq!(catalog.views.songs.len().await, 0);
    assert!(catalog.views.playlists.fresh(&()).await.is_none());
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
}

/// Run `task` with a reply that Spotify gave before the list was edited.
async fn read_during_an_edit<L: List, T: Send + 'static>(
    catalog: &Arc<Catalog>,
    (list, items): (L, Vec<L::Item>),
    task: impl Future<Output = Result<T>> + Send + 'static,
) -> T {
    let resource = list.resource();
    let read = PageOf { list, offset: 0 };
    let key = catalog.replies.key(&read, &Default::default());
    let gate = catalog.requests.get(&key).await;
    let request = gate.lock().await;
    let reader = tokio::spawn(task);
    while Arc::strong_count(&gate) < 2 {
        tokio::task::yield_now().await;
    }
    catalog.library_edited(&resource, &[]).await.unwrap();
    let total = items.len();
    let reply = Reply::new(&Page { items, total }).unwrap();
    let generation = catalog.replies.generation();
    let kept = catalog
        .replies
        .insert(generation, &key, Arc::new(reply))
        .await;
    assert!(kept.is_some());
    drop(request);
    reader.await.unwrap().unwrap()
}

#[tokio::test]
async fn lists_requested_before_an_edit_are_not_kept_after_it() {
    let (_dir, catalog) = offline();
    let reader = Arc::clone(&catalog);
    let list = (Playlists, vec![playlist("old", "Old")]);
    let read = async move { reader.playlist_names().await };
    let names = read_during_an_edit(&catalog, list, read).await;
    assert_eq!(names["Old"], "old");
    assert!(catalog.views.playlists.fresh(&()).await.is_none());

    let reader = Arc::clone(&catalog);
    let list = (FollowedArtists, vec![profile("old", "Old")]);
    let read = async move { reader.spotify_tags("Artist", "", &[]).await };
    let names = read_during_an_edit(&catalog, list, read).await;
    assert_eq!(names, ["Old"]);
    assert_eq!(catalog.views.tags.len().await, 0);
}

#[tokio::test]
async fn playlists_can_have_a_song_twice() {
    let catalog = demo_catalog();
    let add = |uri: &str, position| PlaylistEdit::Add {
        uri: uri.to_owned(),
        position,
    };
    let copy = |mode| catalog.playlist_save("Copy", demo::tracks(), mode);
    let before = chrono::Utc::now();
    copy(SaveMode::Create).await.unwrap();
    let uri = "spotify:track:demo1";
    catalog
        .edit_playlist("Copy", add(uri, Some(1)))
        .await
        .unwrap();
    let added = catalog.playlist_tracks("Copy").await.unwrap();
    assert_eq!(uris(&added)[..2], [uri, uri]);
    assert!(added[1].added_at.is_some_and(|date| date >= before));
    catalog
        .edit_playlist("Copy", PlaylistEdit::Remove((0..1).into()))
        .await
        .unwrap();
    catalog
        .edit_playlist(
            "Copy",
            PlaylistEdit::Move {
                songs: (0..1).into(),
                to: 2,
            },
        )
        .await
        .unwrap();
    let tracks = catalog.playlist_tracks("Copy").await.unwrap();
    let names: Vec<_> = tracks.iter().map(|track| &*track.name).collect();
    assert_eq!(names, ["Second Window", "After Hours", "Morning Light"]);
    assert_eq!(catalog.playlist_tracks("Demo Mix").await.unwrap().len(), 3);
    let file = catalog
        .edit_playlist("Copy", add("mpd:file.flac", None))
        .await;
    assert!(file.is_err());
    assert!(
        catalog
            .edit_playlist("Copy", PlaylistEdit::Remove((3..4).into()))
            .await
            .is_err()
    );
    assert!(copy(SaveMode::Create).await.is_err());
    copy(SaveMode::Append).await.unwrap();
    assert_eq!(catalog.playlist_tracks("Copy").await.unwrap().len(), 6);
    copy(SaveMode::Replace).await.unwrap();
    assert_eq!(catalog.playlist_tracks("Copy").await.unwrap().len(), 3);
    catalog
        .edit_playlist("Copy", PlaylistEdit::Rename("Renamed".into()))
        .await
        .unwrap();
    catalog
        .edit_playlist("Renamed", PlaylistEdit::Clear)
        .await
        .unwrap();
    assert!(catalog.playlist_tracks("Renamed").await.unwrap().is_empty());
    catalog
        .edit_playlist("Renamed", PlaylistEdit::Delete)
        .await
        .unwrap();
    assert!(catalog.playlist_tracks("Renamed").await.is_err());
}

#[tokio::test]
async fn long_playlists_with_gaps_reach_mpd_clients() {
    let (dir, catalog) = offline();
    catalog.seed_list(Playlists, &[playlist("mix", "Regression Mix")]);
    let mut rows: Vec<_> = (0..101).map(|index| Some(song(index))).collect();
    rows.extend([None, Some(song(0))]);
    catalog.seed_list(playlist_songs("mix"), &rows);
    let tracks = catalog.playlist_tracks("Regression Mix").await.unwrap();
    assert_eq!(tracks.len(), 102);
    assert_eq!(tracks[101], tracks[0]);
    let rows = catalog.rows("mix").await.unwrap();
    let last = (rows[101].position, rows[101].uri.as_str());
    assert_eq!(last, (102, "spotify:track:song0"));

    let (tx, _) = tokio::sync::mpsc::unbounded_channel();
    let mut engine = Engine::demo(dir.path().join("queue.json"), tx)
        .await
        .unwrap();
    Arc::get_mut(&mut engine).unwrap().catalog = catalog;
    let run = |args: &[&str]| {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let engine = &engine;
        async move {
            let reply = protocol::execute(engine, &args).await.unwrap();
            String::from_utf8(reply).unwrap()
        }
    };
    let files = |reply: &str| {
        reply
            .lines()
            .filter(|line| line.starts_with("file: "))
            .count()
    };
    for command in [
        ["listplaylistinfo", "Regression Mix"],
        ["lsinfo", "Playlists/Regression Mix"],
    ] {
        let reply = run(&command).await;
        assert_eq!(files(&reply), 102);
        assert!(reply.contains("Title: Song 100\n"));
    }
    let reply = run(&["listplaylistinfo", "Regression Mix", "99:102"]).await;
    assert_eq!(files(&reply), 3);
    assert!(reply.contains("Title: Song 99\n") && reply.contains("Title: Song 100\n"));
    run(&["load", "Regression Mix"]).await;
    assert_eq!(engine.player.lock().await.queue.entries.len(), 105);
}

#[tokio::test]
async fn saved_replies_can_be_read_in_parallel() {
    let (_dir, catalog) = offline();
    catalog.seed_list(SavedAlbums, &[album_of(&[&song(0)])]);
    let reads = (0..20).map(|_| catalog.all(SavedAlbums));
    for albums in futures::future::join_all(reads).await {
        assert_eq!(albums.unwrap().len(), 1);
    }
    catalog.invalidate().await;
    assert!(catalog.all(SavedAlbums).await.is_err());
}

#[tokio::test]
async fn a_page_of_releases_does_not_load_their_songs() {
    let (_dir, catalog) = offline();
    catalog.seed_list(FollowedArtists, &[profile("composer", "Composer")]);
    let releases: Vec<_> = (0..100)
        .map(|index| Album {
            id: format!("album{index}"),
            ..album_of(&[&song(index)])
        })
        .collect();
    // Only the first of several pages can be read.
    let list = ArtistAlbums("composer".into());
    let first = PageOf { list, offset: 0 };
    let page = Page {
        items: releases,
        total: 700,
    };
    catalog.seed(&first, &page);
    let page = catalog.artist_album_page("Composer", 0).await.unwrap();
    assert_eq!(page.albums.len(), 100);
    assert_eq!((page.next, page.total), (Some(100), Some(700)));
    let info = catalog
        .selection_info(SelectionKind::Artist, "Composer")
        .await
        .unwrap();
    assert!(info.contains(&("Releases".into(), "700".into())));
    assert_eq!(catalog.tracks.lock().await.len(), 0);
    assert_eq!(catalog.views.albums.lock().await.len(), 100);
    catalog.forget_files().await;
    let again = catalog.artist_album_page("Composer", 0).await.unwrap();
    assert_eq!(again.albums.len(), 100);
    assert!(catalog.artist_album_page("Composer", 1).await.is_err());
    let releases = Resource::ArtistAlbums("composer".into());
    catalog.views.forget(&releases).await;
    assert_eq!(catalog.views.artist_pages.len().await, 0);
}

#[tokio::test]
async fn compilations_only_show_the_songs_of_the_artist() {
    let (_dir, catalog) = offline();
    let own = by(song(0), "composer", "Composer");
    let other = song(1);
    catalog.keep_albums(vec![album_of(&[&own, &other])]).await;
    catalog.remember(vec![own, other]).await;
    let uri = "rspc://artist-album/spotify/album1?artist=Composer";
    let tracks = catalog.resolve(uri).await.unwrap();
    assert_eq!(uris(&tracks), ["spotify:track:song0"]);
}

#[tokio::test]
async fn the_interface_only_reloads_for_changes_it_shows() {
    let (_dir, catalog) = offline();
    let revision = || catalog.content_revision.load(Ordering::Relaxed);
    let releases = |total| (ArtistAlbums("artist".into()), total);
    async fn keep<L: List>(catalog: &Catalog, list: L, total: usize) {
        let read = PageOf { list, offset: 0 };
        let key = catalog.replies.key(&read, &Default::default());
        let items = Vec::new();
        let page = Page { items, total };
        catalog.keep_reply(0, &key, &read, &page).await;
    }
    // New details are only prepared for later.
    let (list, total) = releases(1);
    keep(&catalog, list, total).await;
    assert_eq!(revision(), 0);
    keep(&catalog, FollowedArtists, 0).await;
    assert_eq!(revision(), 1);
    for _ in 0..2 {
        let (list, total) = releases(2);
        keep(&catalog, list, total).await;
        assert_eq!(revision(), 2);
    }
}

#[tokio::test]
async fn album_songs_have_the_earliest_library_date() {
    let (_dir, catalog) = offline();
    let date = |text: &str| Some(text.parse().unwrap());
    let raw = song(0);
    let album = Album {
        added_at: date("2026-01-02T00:00:00Z"),
        ..album_of(&[&raw])
    };
    catalog.seed_list(SavedAlbums, std::slice::from_ref(&album));
    let liked = TrackInfo {
        added_at: date("2026-01-01T00:00:00Z"),
        ..raw.clone()
    };
    catalog.seed_songs(SongList::Liked, std::slice::from_ref(&liked));
    // The date when a playlist got the song says nothing about the album.
    let in_playlist = TrackInfo {
        added_at: date("2099-01-01T00:00:00Z"),
        ..raw
    };
    catalog.remember(vec![in_playlist]).await;
    let shown = || async {
        let tracks = catalog.songs_on(vec![album.clone()]).await.unwrap();
        tracks[0].added_at
    };
    assert_eq!(shown().await, None);
    catalog.saved_albums().await.unwrap();
    assert_eq!(shown().await, album.added_at);
    catalog.liked().await.unwrap();
    assert_eq!(shown().await, liked.added_at);
    catalog.views.set_added("spotify:track:", []).await;
    assert_eq!(shown().await, album.added_at);
}

#[tokio::test]
async fn invalid_songs_are_never_saved() {
    let modes = [SaveMode::Create, SaveMode::Replace, SaveMode::Append];
    let with_uri = |uri: Option<&str>| TrackInfo {
        uri: uri.map(str::to_owned),
        ..TrackInfo::default()
    };
    let catalog = demo_catalog();
    for mode in modes {
        for uri in [None, Some("mpd:local.flac"), Some("spotify:track:unknown")] {
            let tracks = vec![with_uri(uri)];
            let name = if mode == SaveMode::Create {
                "New"
            } else {
                "Demo Mix"
            };
            assert!(catalog.playlist_save(name, tracks, mode).await.is_err());
        }
        for uri in [
            "spotify:track:demo1",
            "mpd:spotify:track:demo1",
            "mpd:bad\npath",
        ] {
            let tracks = vec![with_uri(Some(uri))];
            let name = "Local Playlists/Copy";
            assert!(catalog.playlist_save(name, tracks, mode).await.is_err());
        }
    }
    let kept = catalog.playlist_tracks("Demo Mix").await.unwrap();
    assert_eq!(kept, demo::tracks());
}

#[tokio::test]
async fn saving_needs_the_right_kind_of_name() {
    let (_dir, catalog) = offline();
    catalog.seed_list(Playlists, &[playlist("existing", "Existing")]);
    for (name, mode, expected) in [
        ("Existing", SaveMode::Create, "playlist already exists"),
        ("Missing", SaveMode::Replace, "playlist not found"),
        ("Missing", SaveMode::Append, "playlist not found"),
        ("", SaveMode::Create, "empty playlist name"),
    ] {
        let error = catalog.playlist_save(name, vec![], mode).await;
        assert_eq!(error.unwrap_err().to_string(), expected);
    }
}

#[tokio::test]
async fn playlists_can_be_saved_in_mpd() {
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
            ("command_list_begin", ""),
            ("playlistadd \"Copy\" \"first.flac\"", ""),
            ("playlistadd \"Copy\" \"second.flac\"", ""),
            ("command_list_end", "OK\n"),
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
                let ping = command.trim_end() == "ping";
                if !ping {
                    assert_eq!(command.trim_end(), expected);
                }
                let reply = if ping { "OK\n" } else { response };
                if !reply.is_empty() {
                    stream.write_all(reply.as_bytes()).await.unwrap();
                    stream.flush().await.unwrap();
                }
                if !ping {
                    break;
                }
            }
        }
    });
    let catalog = demo_catalog();
    let address = address.to_string_lossy().into_owned();
    catalog.local.set_address(address);
    let file = |name: &str| TrackInfo {
        uri: Some(format!("mpd:{name}.flac")),
        ..TrackInfo::default()
    };
    let save = |name: &'static str, files: &[&str], mode| {
        let tracks = files.iter().map(|name| file(name)).collect();
        let catalog = Arc::clone(&catalog);
        async move { catalog.playlist_save(name, tracks, mode).await }
    };
    let copy = "Local Playlists/Copy";
    let missing = "Local Playlists/Missing";
    let operations = async {
        save(copy, &["first", "second"], SaveMode::Create)
            .await
            .unwrap();
        assert!(save(copy, &[], SaveMode::Create).await.is_err());
        save(copy, &["second"], SaveMode::Append).await.unwrap();
        save(copy, &[], SaveMode::Replace).await.unwrap();
        save(copy, &[], SaveMode::Append).await.unwrap();
        for mode in [SaveMode::Replace, SaveMode::Append] {
            let error = save(missing, &[], mode).await.unwrap_err();
            assert_eq!(error.to_string(), "playlist not found");
        }
        server.await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), operations)
        .await
        .unwrap();
}

#[tokio::test]
async fn outdated_view_is_served_while_refreshing() {
    let (_dir, catalog) = offline();
    catalog.seed_list(Playlists, &[playlist("mix", "Mix")]);
    let list = playlist_songs("mix");
    catalog.seed_songs(list.clone(), &[song(0)]);
    catalog.playlist_names().await.unwrap();
    let first = catalog.songs(&list).await.unwrap();
    catalog.forget_files().await;
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap(), *first);
    catalog.views.songs.outdate(&list).await;
    let shown = catalog.songs(&list).await.unwrap();
    assert!(Arc::ptr_eq(&first, &shown));
}

#[tokio::test]
async fn an_edited_playlist_is_read_again() {
    let (_dir, catalog) = offline();
    let list = playlist_songs("mix");
    catalog.seed_songs(list.clone(), &[song(0)]);
    let before = catalog.songs(&list).await.unwrap();
    catalog
        .forget(&Resource::Songs(list.clone()))
        .await
        .unwrap();
    catalog.seed_songs(list.clone(), &[song(1)]);
    let after = catalog.songs(&list).await.unwrap();
    assert_ne!(before[0].uri, after[0].uri);
}
