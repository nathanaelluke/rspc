//! Tests of the catalog as a whole. Its replies come from the cache, because
//! nothing here is signed in.
use super::{
    find::prefer_local,
    requests::{for_gx, in_background},
    store::Key,
    *,
};
use crate::{
    model::ArtistRef,
    spotify::{
        CollectionEdit,
        reads::{PAGE_SIZE, Resource, SongList},
        records::{Page, Playlist, Profile},
    },
};
use serde::Serialize;
use std::time::Duration;

/// A catalog that is signed out, with an empty cache.
pub(super) fn offline() -> Arc<Catalog> {
    Arc::new(Catalog::new(Account::spotify(None), None))
}
fn demo() -> Arc<Catalog> {
    Arc::new(Catalog::new(Account::demo(), None))
}
async fn open(catalog: &Arc<Catalog>, path: &str) -> Contents {
    let folder = Folder::parse(path).unwrap().unwrap();
    catalog.open(&folder).await.unwrap()
}
async fn find(catalog: &Arc<Catalog>, query: &str) -> Vec<TrackInfo> {
    let filters = filter::parse(query, false).unwrap();
    catalog.spotify_find(&filters, false).await.unwrap()
}

impl Catalog {
    /// Put a reply into the cache.
    pub(super) fn seed(&self, resource: &Resource, offset: usize, reply: &impl Serialize) {
        self.seed_old(resource, offset, reply, 0);
    }
    fn seed_old(&self, resource: &Resource, offset: usize, reply: &impl Serialize, age: u64) {
        let key = Key::new(resource, offset, &self.settings.lock().rules);
        let reply = serde_json::to_string(reply).unwrap();
        let generation = self.store.generation();
        self.store.insert_at(now() - age, generation, &key, &reply);
    }
    pub(super) fn seed_list<T: Clone + Serialize>(&self, list: &Resource, items: &[T]) {
        for offset in (0..items.len().max(1)).step_by(PAGE_SIZE) {
            self.seed(list, offset, &Page::of(items, offset));
        }
    }
    pub(super) fn seed_songs(&self, list: SongList, songs: &[TrackInfo]) {
        self.seed_list(&Resource::Songs(list), songs);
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
fn by(song: TrackInfo, id: &str, name: &str) -> TrackInfo {
    TrackInfo {
        artists: vec![name.into()],
        artist_refs: vec![credit(id, name)],
        ..song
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
fn uris(songs: &[TrackInfo]) -> Vec<&str> {
    songs
        .iter()
        .filter_map(|song| song.uri.as_deref())
        .collect()
}

#[tokio::test]
async fn search_falls_back_to_loaded_songs() {
    let catalog = offline();
    catalog.remember(vec![song(1), song(2)]);
    let query = "(Title contains 'SONG 2') AND (Artist contains 'some')";
    let query = filter::parse(query, true).unwrap();
    let found = catalog.find(&query, true).await.unwrap();
    assert_eq!(uris(&found), ["spotify:track:song2"]);
    assert!(catalog.notice().unwrap().contains("already loaded"));
    assert!(offline().find(&query, true).await.is_err());
}

#[tokio::test]
async fn the_library_has_each_song_once() {
    let catalog = offline();
    let (liked, other) = (song(0), song(1));
    catalog.seed_songs(SongList::Liked, std::slice::from_ref(&liked));
    let library = async || catalog.resolve_recursively("").await.unwrap();
    // The albums cannot be loaded.
    assert_eq!(uris(&library().await), ["spotify:track:song0"]);
    catalog.seed_list(
        &Resource::SavedAlbums,
        &[album_of(&[&liked, &other, &liked])],
    );
    catalog.remember(vec![liked, other]);
    assert_eq!(
        uris(&library().await),
        ["spotify:track:song0", "spotify:track:song1"]
    );
}

#[test]
fn local_copies_replace_songs_on_spotify() {
    let spotify = TrackInfo {
        name: "Song of the Sisters".into(),
        artists: vec!["Hans Zimmer".into()],
        disc_number: 1,
        ..song(0)
    };
    let local = TrackInfo {
        uri: Some("mpd:Sketchbook/01.flac".into()),
        name: " Song  of the Sisters ".into(),
        artists: vec!["HANS ZIMMER".into()],
        duration_ms: spotify.duration_ms + 500,
        is_local: true,
        ..spotify.clone()
    };
    let twice = vec![spotify.clone(), spotify.clone()];
    assert_eq!(
        prefer_local(twice.clone(), vec![local.clone()]),
        std::slice::from_ref(&local)
    );
    assert_eq!(prefer_local(twice.clone(), vec![]), twice);
    let without_disc = TrackInfo {
        disc_number: 0,
        ..local.clone()
    };
    assert_eq!(
        prefer_local(vec![spotify.clone()], vec![without_disc.clone()]),
        [without_disc]
    );
    let changes: [fn(&mut TrackInfo); 10] = [
        |song| song.album = "Other release".into(),
        |song| song.artists = vec!["Other artist".into()],
        |song| song.duration_ms += 10_000,
        |song| song.track_number = 2,
        |song| song.disc_number = 2,
        |song| song.duration_ms = 0,
        |song| song.name.push_str("(live)"),
        |song| song.artists = vec![" ".into()],
        |song| song.album.clear(),
        |song| song.is_local = false,
    ];
    for change in changes {
        let mut other = local.clone();
        change(&mut other);
        let both = prefer_local(vec![spotify.clone()], vec![other.clone()]);
        assert_eq!(both, [spotify.clone(), other]);
    }
}

#[tokio::test]
async fn liking_songs_does_not_change_playlists() {
    let catalog = demo();
    let original = catalog.liked().await.unwrap();
    let uri = original[1].uri.clone().unwrap();
    let edit = async |edit| {
        catalog
            .edit_saved(&[uri.clone(), uri.clone()], edit)
            .await
            .unwrap()
    };
    assert_eq!(edit(CollectionEdit::Remove).await, (0, 1));
    assert_eq!(catalog.liked().await.unwrap().len(), 2);
    assert_eq!(edit(CollectionEdit::Add).await, (1, 0));
    assert_eq!(edit(CollectionEdit::Add).await, (0, 0));
    assert_eq!(catalog.liked().await.unwrap()[0].uri, original[1].uri);
    assert_eq!(catalog.playlist_tracks("Demo Mix").await.unwrap(), original);
    let file = ["mpd:file.flac".into()];
    assert!(
        catalog
            .edit_saved(&file, CollectionEdit::Add)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn songs_and_folders_tell_what_can_be_saved() {
    let catalog = offline();
    catalog.remember(vec![song(0)]);
    let items = async |path: &str| {
        let items = catalog.library_items(path).await.unwrap().into_iter();
        items.map(|item| (item.uri, item.saved)).collect::<Vec<_>>()
    };
    assert!(items("mpd:local.flac").await.is_empty());
    let album = ("spotify:album:album1".to_owned(), true);
    let artist = ("spotify:artist:artist1".to_owned(), true);
    // Albums do not need the list of artists.
    catalog.seed_list(&Resource::SavedAlbums, &[album_of(&[&song(0)])]);
    assert_eq!(
        items("Albums/Some Album").await,
        std::slice::from_ref(&album)
    );
    catalog.seed_list(
        &Resource::FollowedArtists,
        &[profile("artist1", "Some Artist")],
    );
    assert_eq!(
        items("Artists/Some Artist").await,
        std::slice::from_ref(&artist)
    );
    assert_eq!(items("spotify:track:song0").await, [album, artist]);
}

#[test]
fn entries_with_the_same_name_all_get_a_label() {
    let mut names = BTreeMap::new();
    for (name, id) in [
        ("Curator", "first"),
        ("Curator", "second"),
        ("Curator", "third"),
        ("Curator [second]", "fourth"),
    ] {
        insert_named(&mut names, name.into(), id.into());
    }
    assert_eq!(names.len(), 4);
}

#[tokio::test]
async fn profiles_list_public_playlists() {
    let catalog = offline();
    catalog.settings.lock().rules.exclude_playlists = vec!["Hidden".into()];
    let alice = vec![profile("alice", "Alice")];
    catalog.seed(&Resource::FollowedPeople, 0, &alice);
    assert_eq!(
        open(&catalog, "People").await.directories,
        ["People/profile/alice/Alice"]
    );
    let saved = Playlist {
        owner: "bob".into(),
        ..playlist("saved", "Workout")
    };
    catalog.seed_list(&Resource::Playlists, &[saved]);
    let people = open(&catalog, "People").await.directories;
    assert_eq!(people[1], "People/profile/bob/Curator of Workout");
    let public = vec![
        playlist("public1", "Public Mix"),
        playlist("hidden1", "Hidden"),
    ];
    catalog.seed(&Resource::PublicPlaylists("alice".into()), 0, &public);
    catalog.seed_songs(playlist_songs("public1"), &[song(0)]);
    let playlists = open(&catalog, &people[0]).await.directories;
    assert_eq!(playlists, ["People/playlist/public1/Public Mix"]);
    assert_eq!(open(&catalog, &playlists[0]).await.songs.len(), 1);
}

#[test]
fn excluded_playlists_are_part_of_the_cache_key() {
    let rules = crate::config::PlaylistExclusions {
        exclude_playlists: vec!["Old Mix".into()],
        ..Default::default()
    };
    let changes = |resource| {
        let key = |rules| Key::new(&resource, 0, rules).text;
        key(&rules) != key(&Default::default())
    };
    assert!(changes(Resource::Playlists));
    assert!(!changes(Resource::SavedAlbums));
}

#[tokio::test]
async fn album_and_artist_of_a_song_can_be_listed() {
    let catalog = offline();
    let album = album_of(&[&song(0), &song(1)]);
    catalog.seed_list::<Album>(&Resource::SavedAlbums, &[]);
    catalog.seed_list::<Profile>(&Resource::FollowedArtists, &[]);
    catalog.seed_list(
        &Resource::ArtistAlbums("artist1".into()),
        std::slice::from_ref(&album),
    );
    catalog.seed(&Resource::Album("album1".into()), 0, &album);
    catalog.remember(vec![song(0), song(1)]);
    assert_eq!(
        open(&catalog, "rspc://catalog/album/song0")
            .await
            .songs
            .len(),
        2
    );
    let releases = open(&catalog, "rspc://catalog/artist/song0/Some%20Artist")
        .await
        .directories;
    assert_eq!(
        releases,
        ["rspc://catalog/release/album1/2000 Some Album [album]"]
    );
    assert_eq!(open(&catalog, &releases[0]).await.songs.len(), 2);
    for folder in ["Albums", "Artists"] {
        assert!(
            open(&catalog, folder).await.directories.is_empty(),
            "{folder} are not saved"
        );
    }
}

#[tokio::test]
async fn only_saved_albums_are_in_the_library() {
    let catalog = offline();
    let saved = song(0);
    let guest = by(song(0), "guest", "Guest");
    catalog.seed_list(&Resource::SavedAlbums, &[album_of(&[&saved, &saved])]);
    let liked = TrackInfo {
        album: "Liked".into(),
        album_id: Some("liked".into()),
        ..song(1)
    };
    let same_name = TrackInfo {
        album_id: Some("sametitle".into()),
        ..song(2)
    };
    catalog.seed_songs(SongList::Liked, &[guest, liked, same_name]);
    catalog.liked().await.unwrap();
    assert_eq!(catalog.tags("Album").await.unwrap(), ["Some Album"]);
    // A song that an album has twice stays in it twice.
    assert_eq!(find(&catalog, "(Album == 'Some Album')").await.len(), 2);
    assert!(find(&catalog, "(Album == 'Liked')").await.is_empty());
    assert!(find(&catalog, "(AlbumArtist == 'Guest')").await.is_empty());
}

#[tokio::test]
async fn followed_artists_have_all_their_songs() {
    let catalog = offline();
    let artists = [
        ("b", "Second"),
        ("band", "The Band"),
        ("c", "Second"),
        ("b", "Second"),
    ];
    catalog.seed_list(
        &Resource::FollowedArtists,
        &artists.map(|(id, name)| profile(id, name)),
    );
    assert_eq!(
        catalog.tags("Artist").await.unwrap(),
        ["Second", "The Band"]
    );
    let songs = [song(0), song(1)].map(|song| by(song, "band", "The Band"));
    let album = album_of(&[&songs[0], &songs[1]]);
    catalog.seed_list(&Resource::ArtistAlbums("band".into()), &[album]);
    catalog.remember(songs.into());
    assert_eq!(find(&catalog, "(Artist == 'The Band')").await.len(), 2);
    assert!(find(&catalog, "(Artist == 'Unfollowed')").await.is_empty());
}

#[tokio::test]
async fn compilations_only_show_the_songs_of_the_artist() {
    let catalog = offline();
    let own = by(song(0), "composer", "Composer");
    catalog.keep_albums(&[album_of(&[&own, &song(1)])]);
    catalog.remember(vec![own, song(1)]);
    let uri = "rspc://artist-album/spotify/album1?artist=Composer";
    assert_eq!(
        uris(&catalog.resolve(uri).await.unwrap()),
        ["spotify:track:song0"]
    );
}

#[tokio::test]
async fn releases_come_in_pages_without_their_songs() {
    let catalog = offline();
    catalog.seed_list(
        &Resource::FollowedArtists,
        &[profile("composer", "Composer")],
    );
    let album = |index| Album {
        id: format!("album{index}"),
        ..album_of(&[&song(index)])
    };
    let list = Resource::ArtistAlbums("composer".into());
    let page = Page {
        items: (0..100).map(album).collect(),
        total: 700,
    };
    catalog.seed(&list, 0, &page);
    let page = catalog.artist_album_page("Composer", 0).await.unwrap();
    assert_eq!((page.albums.len(), page.next), (100, Some(100)));
    assert!(catalog.artist_album_page("Composer", 1).await.is_err());
    let info = catalog.selection_info("Artists/Composer").await.unwrap();
    assert_eq!(info[1], ("Releases".into(), "700".into()));
    assert!(catalog.tracks.lock().is_empty());
}

#[tokio::test]
async fn folders_count_what_is_in_them() {
    let catalog = demo();
    let info = catalog.selection_info("Playlists").await.unwrap();
    assert_eq!(info[1], ("Playlists".into(), "1".into()));
    assert!(
        catalog
            .selection_info("Playlists/Demo Mix")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        catalog
            .resolve_recursively("Playlists")
            .await
            .unwrap()
            .len(),
        3
    );
    assert!(catalog.resolve("Playlists").await.is_err());
}

#[tokio::test]
async fn album_songs_have_the_earliest_library_date() {
    let catalog = offline();
    let date = |text: &str| Some(text.parse().unwrap());
    let album = Album {
        added_at: date("2026-01-02T00:00:00Z"),
        ..album_of(&[&song(0)])
    };
    catalog.seed_list(&Resource::SavedAlbums, std::slice::from_ref(&album));
    let liked = TrackInfo {
        added_at: date("2026-01-01T00:00:00Z"),
        ..song(0)
    };
    catalog.seed_songs(SongList::Liked, std::slice::from_ref(&liked));
    // The date when a playlist got the song says nothing about the album.
    catalog.remember(vec![TrackInfo {
        added_at: date("2099-01-01T00:00:00Z"),
        ..song(0)
    }]);
    let shown = async || catalog.songs_on(vec![album.clone()]).await.unwrap()[0].added_at;
    assert_eq!(shown().await, None);
    catalog.saved_albums().await.unwrap();
    assert_eq!(shown().await, album.added_at);
    catalog.liked().await.unwrap();
    assert_eq!(shown().await, liked.added_at);
}

#[tokio::test]
async fn an_album_is_found_in_the_cache_even_if_some_songs_are_known() {
    let catalog = offline();
    let songs = [song(0), song(1), song(2)];
    let ids = ["song0", "song1", "song2"].map(str::to_owned);
    catalog.seed(&Resource::Tracks(ids.into()), 0, &songs);
    catalog.remember(vec![song(1)]);
    let album = album_of(&songs.each_ref());
    assert_eq!(catalog.songs_on(vec![album]).await.unwrap().len(), 3);
}

#[tokio::test]
async fn playlists_can_have_a_song_twice() {
    let catalog = demo();
    let songs = catalog.playlist_tracks("Demo Mix").await.unwrap();
    catalog
        .create_playlist("Copy", songs.clone())
        .await
        .unwrap();
    assert!(catalog.create_playlist("Copy", songs).await.is_err());
    let edit = async |edit| catalog.edit_playlist("Copy", edit).await;
    let names = async || {
        let songs = catalog.playlist_tracks("Copy").await.unwrap();
        songs
            .iter()
            .map(|song| song.name[..1].to_owned())
            .collect::<String>()
    };
    edit(PlaylistEdit::Add("spotify:track:demo1".into()))
        .await
        .unwrap();
    assert_eq!(names().await, "MSAM");
    edit(PlaylistEdit::Remove(0..1)).await.unwrap();
    edit(PlaylistEdit::Move { songs: 0..1, to: 2 })
        .await
        .unwrap();
    assert_eq!(names().await, "AMS");
    edit(PlaylistEdit::Move { songs: 1..3, to: 0 })
        .await
        .unwrap();
    assert_eq!(names().await, "MSA");
    assert!(
        edit(PlaylistEdit::Add("mpd:file.flac".into()))
            .await
            .is_err()
    );
    assert!(edit(PlaylistEdit::Remove(3..4)).await.is_err());
    assert!(edit(PlaylistEdit::Rename("Demo Mix".into())).await.is_err());
    edit(PlaylistEdit::Remove(0..usize::MAX)).await.unwrap();
    assert_eq!(names().await, "");
    edit(PlaylistEdit::Rename("Renamed".into())).await.unwrap();
    catalog
        .edit_playlist("Renamed", PlaylistEdit::Delete)
        .await
        .unwrap();
    assert_eq!(catalog.all_playlists().await.unwrap(), ["Demo Mix"]);
}

#[tokio::test]
async fn playlists_can_have_rows_that_are_not_shown() {
    let catalog = offline();
    catalog.seed_list(&Resource::Playlists, &[playlist("mix", "Mix")]);
    let mut rows: Vec<_> = (0..101).map(|index| Some(song(index))).collect();
    rows.extend([None, Some(song(0))]);
    catalog.seed_list(&Resource::Songs(playlist_songs("mix")), &rows);
    let songs = catalog.playlist_tracks("Mix").await.unwrap();
    assert_eq!((songs.len(), &songs[101]), (102, &songs[0]));
    let rows = catalog.rows("mix").await.unwrap();
    assert_eq!(rows[101], (102, "spotify:track:song0".into()));
}

#[tokio::test]
async fn what_an_edit_changes_is_loaded_again() {
    let catalog = offline();
    let list = playlist_songs("mix");
    catalog.seed_list(&Resource::Playlists, &[playlist("mix", "Mix")]);
    catalog.seed_songs(list.clone(), &[song(0)]);
    // This fails, because nobody is signed in. The playlist stays readable.
    assert!(
        catalog
            .edit_playlist("Mix", PlaylistEdit::Remove(0..1))
            .await
            .is_err()
    );
    let resource = Resource::Songs(list.clone());
    let key = Key::new(&resource, 0, &Default::default());
    let (_, age) = catalog.store.get(&key).unwrap();
    assert!(age > 1_000_000);
    assert_eq!(catalog.playlist_tracks("Mix").await.unwrap().len(), 1);
    catalog.edited(&resource, Ok(())).unwrap();
    assert!(catalog.playlist_tracks("Mix").await.is_err());
    catalog.seed_songs(list, &[song(1)]);
    assert_eq!(
        uris(&catalog.playlist_tracks("Mix").await.unwrap()),
        ["spotify:track:song1"]
    );
}

#[tokio::test(start_paused = true)]
async fn the_user_goes_before_background_work() {
    let pace = Pace::default();
    let mut waiting = Vec::new();
    for _ in 0..3 {
        waiting.push(in_background(pace.permit()).await.unwrap());
    }
    let blocked = tokio::time::timeout(Duration::from_secs(5), in_background(pace.permit()));
    assert!(blocked.await.is_err(), "one slot stays free");
    let user = pace.permit().await.unwrap();
    waiting.clear();
    let blocked = tokio::time::timeout(Duration::from_secs(5), in_background(pace.permit()));
    assert!(blocked.await.is_err(), "the user waits for something");
    drop(user);
    in_background(pace.permit()).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn gx_does_not_queue_up_behind_covers() {
    let pace = Arc::new(Pace::default());
    for _ in 0..100 {
        let pace = Arc::clone(&pace);
        tokio::spawn(in_background(async move {
            pace.permit().await.unwrap();
        }));
    }
    let start = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    for _ in 0..20 {
        for_gx(pace.permit()).await.unwrap();
    }
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn spotify_gets_a_break_when_it_asks_for_one() {
    let catalog = offline();
    catalog.pace.pause(Duration::from_secs(30));
    let error = catalog.liked().await.unwrap_err();
    assert!(
        error.to_string().contains("try again in 30 seconds"),
        "{error}"
    );
}

#[tokio::test]
async fn an_outdated_reply_is_shown_while_a_new_one_loads() {
    let catalog = offline();
    let page = Page::of(&[album_of(&[&song(0)])], 0);
    catalog.seed_old(&Resource::SavedAlbums, 0, &page, 86_400);
    assert_eq!(catalog.saved_albums().await.unwrap().len(), 1);
    assert_eq!(catalog.refreshing.lock().len(), 1);
}
