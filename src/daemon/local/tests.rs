use super::{wire::*, *};
use crate::playback::AudioEvent;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream},
    net::UnixStream,
    sync::mpsc,
};

struct FakeMpd {
    _dir: tempfile::TempDir,
    address: PathBuf,
    listener: Option<tokio::net::UnixListener>,
}

impl FakeMpd {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let address = dir.path().join("mpd.sock");
        let listener = tokio::net::UnixListener::bind(&address).unwrap();
        Self {
            _dir: dir,
            address,
            listener: Some(listener),
        }
    }

    fn settings(&self) -> Settings {
        Settings {
            address: self.address.to_string_lossy().into_owned(),
            ..Settings::default()
        }
    }

    fn library(&self) -> Library {
        Library::with_settings(self.settings())
    }

    fn serve(
        &mut self,
        commands: Vec<(&'static str, &'static str)>,
    ) -> tokio::task::JoinHandle<()> {
        scripted_peer(self.listener.take().unwrap(), commands)
    }
}

fn scripted_peer(
    listener: tokio::net::UnixListener,
    commands: Vec<(&'static str, &'static str)>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufStream::new(stream);
        stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
        stream.flush().await.unwrap();
        for (expected, response) in commands {
            let mut command = String::new();
            stream.read_line(&mut command).await.unwrap();
            assert_eq!(command.trim_end(), expected);
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }
    })
}

#[tokio::test]
async fn response_limit_enforced_on_lines_and_binary() {
    for data in [b"an unterminated line".as_slice(), b"binary: 3\nabc\n"] {
        let (client, mut peer) = UnixStream::pair().unwrap();
        peer.write_all(data).await.unwrap();
        drop(peer);
        let mut wire = Wire::new(Box::new(client));
        let error = wire.read_response(13).await.unwrap_err();
        assert_eq!(error.to_string(), "MPD response is too large");
    }

    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.write_all(b"binary: 3\nabc\nOK\n").await.unwrap();
    let mut wire = Wire::new(Box::new(client));
    assert_eq!(wire.read_response(14).await.unwrap(), b"binary: 3\nabc\n");
}

#[tokio::test]
async fn reads_reconnect_but_writes_are_not_replayed() {
    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let library = Library::with_settings(Settings {
        address: address.to_string_lossy().into_owned(),
        ..Settings::default()
    });
    let (client, server) = UnixStream::pair().unwrap();
    drop(server);
    *library.wire.lock().await = Some(Wire::new(Box::new(client)));
    let server = scripted_peer(listener, vec![("lsinfo \"\"", "file: fixture.flac\nOK\n")]);
    assert_eq!(
        library.request("lsinfo \"\"").await.unwrap(),
        b"file: fixture.flac\n"
    );
    server.await.unwrap();
    std::fs::remove_file(&address).unwrap();
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let applied = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        let mut command = String::new();
        server.read_line(&mut command).await.unwrap();
        assert_eq!(command, "ping\n");
        server.write_all(b"OK\n").await.unwrap();
        server.flush().await.unwrap();
        command.clear();
        server.read_line(&mut command).await.unwrap();
        assert_eq!(command, "playlistadd \"mix\" \"fixture.flac\"\n");
    });
    *library.wire.lock().await = Some(Wire::new(Box::new(client)));
    assert!(
        library
            .write("playlistadd \"mix\" \"fixture.flac\"")
            .await
            .unwrap_err()
            .to_string()
            .contains("Check whether it was made")
    );
    applied.await.unwrap();
    assert!(library.wire.lock().await.is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );
    let (client, server) = UnixStream::pair().unwrap();
    drop(server);
    *library.wire.lock().await = Some(Wire::new(Box::new(client)));
    let server = scripted_peer(
        listener,
        vec![("playlistadd \"mix\" \"fixture.flac\"", "OK\n")],
    );
    library
        .write("playlistadd \"mix\" \"fixture.flac\"")
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn a_refused_library_request_keeps_the_connection() {
    let mut mpd = FakeMpd::new();
    let library = mpd.library();
    let server = mpd.serve(vec![
        (
            "albumart \"plain.flac\" 0",
            "ACK [50@0] {albumart} No file exists\n",
        ),
        ("config", "music_directory: /srv/music\nOK\n"),
    ]);
    let artwork = library.artwork("albumart", "plain.flac", 0, DEFAULT_BINARY_LIMIT);
    assert!(artwork.await.unwrap_err().is::<CommandFailure>());
    assert!(library.wire.lock().await.is_some());
    assert_eq!(
        library.music_directory().await,
        Some(PathBuf::from("/srv/music"))
    );
    server.await.unwrap();
}

#[tokio::test]
async fn library_listing_is_dropped_only_after_changes() {
    for (reply, files_changed) in [
        ("changed: database\nOK\n", true),
        ("changed: update\nOK\n", true),
        ("changed: stored_playlist\nOK\n", false),
        ("changed: stored_playlist\nchanged: database\nOK\n", true),
    ] {
        let mut mpd = FakeMpd::new();
        let library = Arc::new(mpd.library());
        *library.cached.lock().await = Some((Instant::now(), Arc::default()));
        let idle = "idle database stored_playlist update";
        let server = mpd.serve(vec![(idle, reply)]);
        let (tx, mut updates) = mpsc::unbounded_channel();
        library.watch(tx);
        let update = tokio::time::timeout(Duration::from_secs(3), updates.recv())
            .await
            .unwrap()
            .unwrap();
        let AudioEvent::LibraryChanged { files } = update.event else {
            panic!("expected a library change");
        };
        assert_eq!(files, files_changed, "{reply}");
        assert_eq!(library.cached.lock().await.is_none(), files_changed);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn file_url_rejects_injected_newlines() {
    let directory = tempfile::tempdir().unwrap();
    let library = Library::with_settings(Settings::none());
    let path = directory.path().join("one\nTitle: two.flac");
    std::fs::write(&path, b"").unwrap();
    let url = url::Url::from_file_path(&path).unwrap();
    let error = library.resolve(url.as_str()).await.unwrap_err();
    assert_eq!(error.to_string(), "invalid MPD argument");
}

#[tokio::test]
async fn interrupted_artwork_reads_restart_the_chunk() {
    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let library = Library::with_settings(Settings {
        address: address.to_string_lossy().into_owned(),
        ..Settings::default()
    });
    let (client, peer) = UnixStream::pair().unwrap();
    *library.wire.lock().await = Some(Wire::new(Box::new(client)));
    let partial = tokio::spawn(async move {
        let mut peer = BufStream::new(peer);
        let mut command = String::new();
        peer.read_line(&mut command).await.unwrap();
        assert_eq!(command, "binarylimit 262144\n");
        peer.write_all(b"OK\n").await.unwrap();
        peer.flush().await.unwrap();
        command.clear();
        peer.read_line(&mut command).await.unwrap();
        assert_eq!(command, "readpicture \"fixture.flac\" 0\n");
        peer.write_all(b"size: 4\nbinary: 4\nab").await.unwrap();
        peer.flush().await.unwrap();
    });
    let server = scripted_peer(
        listener,
        vec![
            (
                "binarylimit 262144",
                "ACK [5@0] {} unknown command \"binarylimit\"\n",
            ),
            (
                "readpicture \"fixture.flac\" 0",
                "size: 4\nbinary: 4\nabcd\nOK\n",
            ),
            (
                "readpicture \"fixture.flac\" 2",
                "size: 4\nbinary: 2\ncd\nOK\n",
            ),
        ],
    );
    assert_eq!(
        library
            .artwork("readpicture", "fixture.flac", 0, 262144)
            .await
            .unwrap(),
        b"size: 4\nbinary: 4\nabcd\n"
    );
    assert_eq!(
        library
            .artwork("readpicture", "fixture.flac", 2, 262144)
            .await
            .unwrap(),
        b"size: 4\nbinary: 2\ncd\n"
    );
    partial.await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn cancelled_commands_leave_no_late_reply() {
    let (client, server) = UnixStream::pair().unwrap();
    let (partial_tx, partial_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        let mut command = String::new();
        server.read_line(&mut command).await.unwrap();
        assert_eq!(command, "ping\n");
        server.write_all(b"OK").await.unwrap();
        server.flush().await.unwrap();
        partial_tx.send(()).unwrap();
        release_rx.await.unwrap();
        server.write_all(b"\n").await.unwrap();
        server.flush().await.unwrap();
        command.clear();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), server.read_line(&mut command))
                .await
                .is_err()
        );
    });
    let mut wire = Wire::new(Box::new(client));
    tokio::select! {
        result = wire.command("ping") => panic!("command completed before its reply: {result:?}"),
        result = partial_rx => result.unwrap(),
    }
    release_tx.send(()).unwrap();
    assert!(disconnected(&wire.command("status").await.unwrap_err()));
    task.await.unwrap();
}

#[tokio::test]
async fn complete_mpd_errors_leave_the_connection_usable() {
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        for (expected, response) in [
            (
                "lsinfo \"missing\"\n",
                "ACK [50@0] {lsinfo} No such directory\n",
            ),
            ("ping\n", "OK\n"),
        ] {
            let mut command = String::new();
            server.read_line(&mut command).await.unwrap();
            assert_eq!(command, expected);
            server.write_all(response.as_bytes()).await.unwrap();
            server.flush().await.unwrap();
        }
    });
    let mut wire = Wire::new(Box::new(client));
    let error = wire.command("lsinfo \"missing\"").await.unwrap_err();
    assert!(!disconnected(&error));
    assert!(error.to_string().contains("No such directory"));
    wire.command("ping").await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn truncated_mpd_errors_are_transport_failures() {
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        let mut command = String::new();
        server.read_line(&mut command).await.unwrap();
        assert_eq!(command, "ping\n");
        server
            .write_all(b"ACK [50@0] {ping} Not playing")
            .await
            .unwrap();
        server.flush().await.unwrap();
    });
    let mut wire = Wire::new(Box::new(client));
    assert!(disconnected(&wire.command("ping").await.unwrap_err()));
    assert!(disconnected(&wire.command("ping").await.unwrap_err()));
    task.await.unwrap();
}

#[test]
fn local_genres_survive_the_protocol() {
    let tracks = tracks(b"file: jazz.flac\nTitle: Fixture\nGenre: Jazz\nGenre: Fusion\n");
    assert_eq!(tracks[0].genres, ["Jazz", "Fusion"]);
    let filters = crate::daemon::filter::parse("(Genre == 'Fusion')").unwrap();
    assert!(crate::daemon::filter::matches(&tracks[0], &filters, false));
    let entry = crate::daemon::queue::Entry {
        id: 1,
        track: tracks[0].clone(),
    };
    let reply = crate::daemon::protocol::song(&entry, Some(0));
    assert!(reply.contains("Genre: Jazz\nGenre: Fusion\n"));
}

#[test]
fn mpd_quote_roundtrips_and_blocks_injection() {
    let name = "音楽/A \"song\"\\mix.flac";
    let args = super::super::protocol::words(&format!("addid {}", quote(name).unwrap())).unwrap();
    assert_eq!(args, ["addid", name]);
    for invalid in ["file\nclear", "file\rstop", "file\0"] {
        assert!(quote(invalid).is_err());
    }
}

#[test]
fn mpd_metadata_keeps_artists_and_uri_prefix() {
    let songs = tracks(b"directory: Album\nfile: Album/song.flac\nArtist: First\nArtist: Second\nTitle: Local Song\nAlbum: Album\nTrack: 2/10\nDate: 2020\nTime: 120\nduration: 120.250\nfile: https://example.test/radio\nName: Station\n");
    assert_eq!(songs.len(), 2);
    assert_eq!(songs[0].uri.as_deref(), Some("mpd:Album/song.flac"));
    assert_eq!(songs[0].artists, ["First", "Second"]);
    assert_eq!(songs[0].duration_ms, 120250);
    assert_eq!(songs[0].track_number, 2);
    assert_eq!(songs[0].release_date.as_deref(), Some("2020"));
    assert!(songs[0].is_local);
    assert!(!songs[1].is_local);
    assert_eq!(songs[1].duration_ms, 0);
}

#[test]
fn mpd_settings_ignore_unrelated_ron_fields() {
    let text = r##"#![enable(implicit_some)]
#![enable(unwrap_newtypes)]
#![enable(unwrap_variant_newtypes)]
(address:"/tmp/mpd.sock", password:Some("fixture"), theme:Some("gray"),tabs:[(name:"Queue",pane:Split(direction:Horizontal,panes:[(size:"100%",pane:Pane(Queue))]))])"##;
    let settings: Settings = ron::from_str(text).unwrap();
    assert_eq!(settings.address, "/tmp/mpd.sock");
    assert_eq!(settings.password.as_deref(), Some("fixture"));
    let settings: Settings = ron::from_str("(theme:Some(\"gray\"))").unwrap();
    assert_eq!(settings.address, "127.0.0.1:6600");
}

#[tokio::test]
async fn binary_artwork_preserves_trailing_response() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        server
            .write_all(b"size: 3\nbinary: 3\n\x00\xff\n\nOK\nvolume: 40\nOK\n")
            .await
            .unwrap();
    });
    let mut wire = Wire::new(Box::new(client));
    assert_eq!(
        wire.response().await.unwrap(),
        b"size: 3\nbinary: 3\n\x00\xff\n\n"
    );
    assert_eq!(wire.response().await.unwrap(), b"volume: 40\n");
    task.await.unwrap();
}

#[tokio::test]
async fn oversized_binary_chunk_rejected_early() {
    let (client, mut server) = UnixStream::pair().unwrap();
    server.write_all(b"binary: 1073741824\n").await.unwrap();
    let mut wire = Wire::new(Box::new(client));
    assert!(
        wire.response()
            .await
            .unwrap_err()
            .to_string()
            .contains("too large")
    );
}

#[test]
fn rspc_config_overrides_fallback_mpd_server() {
    let mut settings: Settings =
        ron::from_str("(address:\"/tmp/mpd.sock\",password:Some(\"fixture\"))").unwrap();
    settings.apply(&MpdSettings::default());
    assert_eq!(settings.address, "/tmp/mpd.sock");
    assert_eq!(settings.password.as_deref(), Some("fixture"));
    settings.apply(&MpdSettings {
        address: Some("music:6600".into()),
        music_directory: Some("/music".into()),
        ..Default::default()
    });
    assert_eq!(settings.address, "music:6600");
    assert_eq!(settings.password, None);
    assert_eq!(
        settings.music_directory.as_deref(),
        Some(Path::new("/music"))
    );
    settings.apply(&MpdSettings {
        address: Some("other:6600".into()),
        password: Some("other-secret".into()),
        ..Default::default()
    });
    assert_eq!(settings.password.as_deref(), Some("other-secret"));
    settings.apply(&MpdSettings {
        address: Some("other:6600".into()),
        ..Default::default()
    });
    assert_eq!(settings.password.as_deref(), Some("other-secret"));
    settings.apply(&MpdSettings {
        password: Some("replacement".into()),
        ..Default::default()
    });
    assert_eq!(settings.password.as_deref(), Some("replacement"));
}

#[test]
fn all_mpd_tags_are_forwarded() {
    let tracks = tracks(
        b"file: a.flac\nLast-Modified: 2020-01-02T03:04:05Z\nFormat: 44100:16:2\nTitle: A\n\
        OriginalDate: 1970\nComposer: One\nComposer: Two\nduration: 3.5\nPos: 4\nId: 9\n",
    );
    let track = &tracks[0];
    assert_eq!(track.tag("originaldate").collect::<Vec<_>>(), ["1970"]);
    let entry = crate::daemon::queue::Entry {
        id: 1,
        track: track.clone(),
    };
    let reply = crate::daemon::protocol::song(&entry, None);
    for line in [
        "Last-Modified: 2020-01-02T03:04:05Z",
        "Format: 44100:16:2",
        "OriginalDate: 1970",
        "Composer: One",
        "Composer: Two",
    ] {
        assert!(reply.lines().any(|found| found == line), "{reply}");
    }
    for field in ["Album:", "Date:", "Track:", "Pos:", "Id:"] {
        assert!(!reply.contains(&format!("\n{field}")), "{reply}");
    }
    let found = |query| {
        crate::daemon::filter::matches(track, &crate::daemon::filter::parse(query).unwrap(), false)
    };
    assert!(found("(composer == 'Two')") && found("(originaldate == '1970')"));
    assert!(!found("(composer == 'Three')"));
}

#[test]
fn mpd_conf_parser_extracts_music_directory_and_ignores_comments() {
    let conf = r#"
# music_directory "/ignored/comment"
db_file "~/.local/share/mpd/database"
music_directory   "/srv/My Music"
"#;
    assert_eq!(
        parse_mpd_conf_music_dir(conf),
        Some(PathBuf::from("/srv/My Music"))
    );
    assert_eq!(
        parse_mpd_conf_music_dir("# no music_directory here\n"),
        None
    );
}

#[test]
fn mpd_conf_discovery_requires_a_local_server_and_absolute_path() {
    for address in [
        "/tmp/mpd.sock",
        "127.0.0.1:6600",
        "[::1]:6600",
        "localhost:6600",
    ] {
        assert!(local_mpd(address));
    }
    for address in [
        "",
        "musicbox:6600",
        "localhost.example:6600",
        "192.0.2.1:6600",
    ] {
        assert!(!local_mpd(address));
    }
    for value in [
        "relative",
        "smb://host/share",
        "/truncated path",
        "\"/unfinished",
        "# missing",
        "\"/a\"junk",
    ] {
        assert_eq!(
            parse_mpd_conf_music_dir(&format!("music_directory {value}")),
            None
        );
    }
    assert_eq!(
        parse_mpd_conf_music_dir("music_directory /srv/music # library"),
        Some("/srv/music".into())
    );
    assert_eq!(
        parse_mpd_conf_music_dir(
            "music_directory_extra /wrong\n music_directory\t\"/a # b\" # note"
        ),
        Some("/a # b".into())
    );
}

#[tokio::test]
async fn mpd_storage_urls_are_not_local_paths() {
    let mut mpd = FakeMpd::new();
    let library = mpd.library();
    let server = mpd.serve(vec![(
        "config",
        "music_directory: smb://server/music\nOK\n",
    )]);
    assert_eq!(library.music_directory().await, None);
    server.await.unwrap();
}

#[tokio::test]
async fn remote_mpd_requires_an_explicit_local_mount() {
    let library = Library::with_settings(Settings {
        address: "musicbox:6600".into(),
        ..Settings::default()
    });
    assert_eq!(library.music_directory().await, None);
    library.settings.lock().music_directory = Some("/mnt/music".into());
    assert_eq!(library.music_directory().await, Some("/mnt/music".into()));
}

#[test]
fn mpd_conf_quoted_paths_must_be_complete() {
    for (value, expected) in [
        (
            r#""/Music/\"Live\" Shows" # archive"#,
            r#"/Music/"Live" Shows"#,
        ),
        (r#""/mnt/a\\b/音楽"  "#, r"/mnt/a\b/音楽"),
        (r##""/srv/ending\\"#note"##, "/srv/ending\\"),
        (r#""/a # b" # "more""#, "/a # b"),
        ("/srv/music\t# library", "/srv/music"),
    ] {
        let line = format!("music_directory {value}");
        assert_eq!(
            parse_mpd_conf_music_dir(&line),
            Some(expected.into()),
            "{line}"
        );
    }
    for value in [
        r#""/Music/\"Live\""#,
        r#""/escape\"#,
        r#""/music" "/other""#,
        r#""/music"trailing"#,
        r#""/music" trailing # still invalid"#,
        r#"/music""#,
        "/music library # missing quotes",
    ] {
        let line = format!("music_directory {value}");
        assert_eq!(parse_mpd_conf_music_dir(&line), None, "{line}");
    }
}

#[tokio::test]
async fn mpd_config_recovers_after_a_temporary_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let address = dir.path().join("mpd.sock");
    let library = Library::with_settings(Settings {
        address: address.to_string_lossy().into_owned(),
        ..Settings::default()
    });
    let fallback = async { parse_mpd_conf_music_dir("music_directory /guessed") };
    assert_eq!(
        library.music_directory_with(fallback).await,
        Some("/guessed".into())
    );
    assert!(library.discovered_music_dir.lock().is_none());

    let listener = tokio::net::UnixListener::bind(address).unwrap();
    let server = scripted_peer(listener, vec![("config", "music_directory: /actual\nOK\n")]);
    assert_eq!(library.music_directory().await, Some("/actual".into()));
    server.await.unwrap();
    assert_eq!(library.music_directory().await, Some("/actual".into()));
}

#[tokio::test]
async fn only_config_permission_and_unknown_command_acks_cache_the_fallback() {
    for (reply, durable) in [
        ("ACK [4@0] {config} permission denied\n", true),
        ("ACK [5@0] {} unknown command \"config\"\n", true),
        ("ACK [52@0] {config} server error\n", false),
    ] {
        let mut mpd = FakeMpd::new();
        let library = mpd.library();
        let server = mpd.serve(vec![("config", reply)]);
        let fallback = async { Some("/from-conf".into()) };
        assert_eq!(
            library.music_directory_with(fallback).await,
            Some("/from-conf".into())
        );
        assert_eq!(
            library.discovered_music_dir.lock().is_some(),
            durable,
            "{reply}"
        );
        server.await.unwrap();
    }
    let mut mpd = FakeMpd::new();
    let library = Library::with_settings(Settings {
        password: Some("test".into()),
        ..mpd.settings()
    });
    let server = mpd.serve(vec![(
        r#"password "test""#,
        "ACK [5@0] {} unknown command\n",
    )]);
    let fallback = async { Some("/from-conf".into()) };
    assert_eq!(
        library.music_directory_with(fallback).await,
        Some("/from-conf".into())
    );
    assert!(library.discovered_music_dir.lock().is_none());
    server.await.unwrap();
}
