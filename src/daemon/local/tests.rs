use super::*;
use crate::daemon::catalog::PlaylistEdit;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream},
    net::UnixListener,
    task::JoinHandle,
};

/// A server that expects these commands and answers them. An answer without an
/// end closes the connection, and the next one is a new connection.
fn server(
    script: &'static [(&'static str, &'static [u8])],
) -> (tempfile::TempDir, Library, JoinHandle<()>) {
    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = UnixListener::bind(&address).unwrap();
    let library = Library::default();
    library.settings.lock().address = Some(address.to_str().unwrap().into());
    let server = tokio::spawn(async move {
        let mut connection: Option<BufStream<_>> = None;
        for (expected, answer) in script {
            let mut stream = match connection.take() {
                Some(stream) => stream,
                None => {
                    let mut stream = BufStream::new(listener.accept().await.unwrap().0);
                    stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
                    stream.flush().await.unwrap();
                    stream
                }
            };
            for expected in expected.split('\n') {
                let mut command = String::new();
                stream.read_line(&mut command).await.unwrap();
                assert_eq!(command.trim_end(), expected);
            }
            stream.write_all(answer).await.unwrap();
            stream.flush().await.unwrap();
            if answer.ends_with(b"OK\n") || answer.starts_with(b"ACK") {
                connection = Some(stream);
            }
        }
    });
    (directory, library, server)
}

#[tokio::test]
async fn reads_are_repeated_but_changes_are_not() {
    let (_directory, library, server) = server(&[
        ("ping", b"OK\n"),
        // The connection was closed in the meantime.
        ("listallinfo \"a\"", b""),
        ("listallinfo \"a\"", b"file: a.flac\nOK\n"),
        ("ping", b""),
        ("playlistadd \"mix\" \"a.flac\"", b"OK\n"),
        ("ping", b"OK\n"),
        ("playlistadd \"mix\" \"a.flac\"", b""),
    ]);
    library.read("ping").await.unwrap();
    assert_eq!(library.files_in("a").await.unwrap().len(), 1);
    let add = || library.edit_playlist("mix", PlaylistEdit::Add(vec!["mpd:a.flac".into()]));
    add().await.unwrap();
    let error = add().await.unwrap_err();
    assert!(error.to_string().contains("Check whether it was made"));
    server.await.unwrap();
}
#[tokio::test]
async fn a_refused_command_keeps_the_connection() {
    let (_directory, library, server) = server(&[
        (
            "albumart \"a.flac\" 0",
            b"ACK [50@0] {albumart} No file exists\n",
        ),
        (
            "readpicture \"a.flac\" 0",
            b"size: 6\ntype: image/png\nbinary: 4\n\nOK\n\nOK\n",
        ),
        ("readpicture \"a.flac\" 4", b"size: 6\nbinary: 2\nab\nOK\n"),
        ("config", b"music_directory: /srv/music\nOK\n"),
    ]);
    assert_eq!(library.cover("a.flac").await.unwrap(), b"\nOK\nab");
    let directory = Some(PathBuf::from("/srv/music"));
    assert_eq!(library.music_directory().await, directory);
    assert_eq!(library.music_directory().await, directory);
    server.await.unwrap();
}

#[tokio::test]
async fn playlists_are_created_with_all_songs_or_none() {
    let (_directory, library, server) = server(&[
        ("listplaylists", b"playlist: Old\nOK\n"),
        ("listplaylists", b"playlist: Old\nOK\n"),
        ("ping", b"OK\n"),
        (
            "command_list_begin\nplaylistadd \"New\" \"a.flac\"\nplaylistadd \"New\" \"file:///b.flac\"\ncommand_list_end",
            b"OK\n",
        ),
        ("ping", b"OK\n"),
        ("playlistdelete \"New\" 1:", b"OK\n"),
        ("ping", b"OK\n"),
        ("playlistmove \"New\" 0:2 3", b"OK\n"),
        ("ping", b"OK\n"),
        ("rename \"New\" \"Newer\"", b"OK\n"),
    ]);
    let songs = ["mpd:a.flac".into(), "mpd:/b.flac".into()];
    assert!(
        library
            .create_playlist("New", &["spotify:track:a".into()])
            .await
            .is_err()
    );
    assert!(library.create_playlist("Old", &songs).await.is_err());
    library.create_playlist("New", &songs).await.unwrap();
    for edit in [
        PlaylistEdit::Remove(1..usize::MAX),
        PlaylistEdit::Move { songs: 0..2, to: 3 },
        PlaylistEdit::Rename(format!("{PLAYLISTS}Newer")),
    ] {
        library.edit_playlist("New", edit).await.unwrap();
    }
    server.await.unwrap();
}

#[tokio::test]
async fn songs_are_only_loaded_again_after_a_change_of_files() {
    const FILES: &[(&str, &[u8])] =
        &[("idle database stored_playlist", b"changed: database\nOK\n")];
    const PLAYLISTS: &[(&str, &[u8])] = &[(
        "idle database stored_playlist",
        b"changed: stored_playlist\nOK\n",
    )];
    for (script, expected) in [(FILES, true), (PLAYLISTS, false)] {
        let (_directory, library, _server) = server(script);
        *library.songs.lock().await = Some((Instant::now(), Some(Arc::default())));
        let (tx, mut changes) = tokio::sync::mpsc::unbounded_channel();
        let watch = library.watch(|files| tx.send(files).unwrap());
        tokio::select! {
            () = watch => unreachable!(),
            files = changes.recv() => assert_eq!(files, Some(expected)),
        }
        assert_eq!(library.songs.lock().await.is_none(), expected);
    }
}

#[test]
fn tags_have_their_place() {
    let songs = songs(
        "directory: Album\nTitle: Not a song\nfile: Album/song.flac\nLast-Modified: 2020\n\
         Artist: First\nArtist: Second\nTitle: Local Song\nTitle: Other\nAlbum: Album\nTrack: 2/10\n\
         Genre: Jazz\nGenre: Fusion\nDate: 2020\nTime: 120\nduration: 120.250\nComposer: One\n\
         file: https://example.test/radio\nName: Station\n",
    );
    let [song, radio] = songs.as_slice() else {
        panic!("{songs:?}")
    };
    assert_eq!(song.uri.as_deref(), Some("mpd:Album/song.flac"));
    assert_eq!(song.name, "Local Song");
    assert_eq!(song.artists, ["First", "Second"]);
    assert_eq!(song.genres, ["Jazz", "Fusion"]);
    assert_eq!((song.duration_ms, song.track_number), (120_250, 2));
    assert_eq!(song.release_date.as_deref(), Some("2020"));
    assert!(song.tags.contains(&("Composer".into(), "One".into())));
    assert!(song.is_local && !radio.is_local);
    assert_eq!(radio.name, "radio");
}

#[test]
fn arguments_cannot_contain_other_commands() {
    let name = "音楽/A \"song\"\\mix.flac";
    let command = format!("add {}", quote(name).unwrap());
    assert_eq!(words(&command).unwrap(), ["add", name]);
    for invalid in ["file\nclear", "file\rstop", "file\0"] {
        assert!(quote(invalid).is_err());
    }
}

#[test]
fn the_music_directory_is_read_from_mpds_config() {
    let config = "# music_directory \"/no\"\ndb_file \"~/db\"\n music_directory\t\"/My \\\"Music\\\"\" # yes\n";
    assert_eq!(music_directory_in(config).as_deref(), Some("/My \"Music\""));
    assert_eq!(
        music_directory_in("music_directory /srv/music").as_deref(),
        Some("/srv/music")
    );
    assert_eq!(music_directory_in("music_directory_extra /srv\n"), None);
    for address in [
        "/tmp/mpd.sock",
        "127.0.0.1:6600",
        "[::1]:6600",
        "localhost:6600",
    ] {
        assert!(is_here(address));
    }
    for address in [
        "",
        "musicbox:6600",
        "localhost.example:6600",
        "192.0.2.1:6600",
    ] {
        assert!(!is_here(address));
    }
}
