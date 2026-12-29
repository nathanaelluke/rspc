use super::{connection::*, reply::push_field, *};
use crate::{
    daemon::{Subsystem, catalog::SelectionKind, options::Mode, queue::Entry},
    fields::on_one_line,
    spotify::CollectionEdit,
};
use std::sync::Arc;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};

async fn try_run(engine: &Engine, command: &str) -> Result<Vec<u8>> {
    execute(engine, &words(command).unwrap()).await
}

async fn run(engine: &Engine, command: &str) -> Vec<u8> {
    try_run(engine, command).await.unwrap()
}

#[test]
fn oversized_position_returns_error() {
    assert!(range(&usize::MAX.to_string(), 3).is_err());
}

#[test]
fn replies_keep_unicode_and_escape_newlines() {
    for value in ["", "𝄞 Björk", "\r\nOK\0", "東京\0🎧\r\n", "a\nb\r"] {
        let mut reply = String::from("preceding\n");
        push_field(&mut reply, "Artist: ", value);
        assert_eq!(
            reply,
            format!("preceding\nArtist: {}\n", on_one_line(value))
        );
    }
}

#[test]
fn addition_dates_are_sent_as_standard_mpd_metadata() {
    let mut track = crate::spotify::demo::tracks().remove(0);
    track.added_at = Some("2026-11-01T10:00:00Z".parse().unwrap());
    let reply = song(&Entry { id: 1, track }, Some(0));
    assert!(reply.contains("Added: 2026-11-01T10:00:00+00:00\n"));
    assert!(reply.contains("Date: 2026-01-01\n"));
}

#[tokio::test]
async fn oversized_commands_are_rejected_early() {
    for idle in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::demo(
            dir.path().join("q.json"),
            tokio::sync::mpsc::unbounded_channel().0,
        )
        .await
        .unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        let task = tokio::spawn(serve(server, engine));
        let mut greeting = [0; 14];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"OK MPD 0.24.0\n");
        if idle {
            client.write_all(b"idle player\n").await.unwrap();
        }
        client
            .write_all(&vec![b'x'; MAX_COMMAND_BYTES + 1])
            .await
            .unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), task)
            .await
            .expect("unterminated command must still be bounded")
            .unwrap();
        assert!(result.unwrap_err().to_string().contains("command too long"));
    }
}

#[test]
fn command_list_limits_bytes_and_count() {
    let mut list = CommandList {
        separators: false,
        bytes: 0,
        commands: Vec::new(),
    };
    for _ in 0..MAX_COMMAND_LIST_BYTES / MAX_COMMAND_BYTES {
        list.push(Ok(vec!["ping".into()]), MAX_COMMAND_BYTES)
            .unwrap();
    }
    assert!(list.commands.len() < MAX_COMMAND_LIST_LENGTH);
    assert!(list.push(Ok(vec!["ping".into()]), 1).is_err());
    assert_eq!(list.bytes, MAX_COMMAND_LIST_BYTES);
}

async fn fixture() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(
        dir.path().join("q.json"),
        tokio::sync::mpsc::unbounded_channel().0,
    )
    .await
    .unwrap();
    (dir, engine)
}

#[tokio::test]
async fn invalid_queue_destinations_leave_the_queue_intact() {
    let (_dir, engine) = fixture().await;
    let queue = || async { execute(&engine, &["playlistinfo".into()]).await.unwrap() };
    let before = queue().await;
    for command in [
        ["addid", "spotify:track:demo1", "4"],
        ["move", "0", "3"],
        ["move", "0:2", "2"],
        ["moveid", "1", "999"],
    ] {
        let error = execute(&engine, &command.map(str::to_owned))
            .await
            .unwrap_err();
        assert!(failure(command[0], 0, &error).starts_with("ACK [2@0]"));
        assert_eq!(queue().await, before);
    }
    execute(&engine, &["play".into(), "1".into()])
        .await
        .unwrap();
    execute(&engine, &["move".into(), "0".into(), "+0".into()])
        .await
        .unwrap();
    let after = String::from_utf8(queue().await).unwrap();
    assert_eq!(
        after
            .lines()
            .filter_map(|line| line.strip_prefix("Id: "))
            .collect::<Vec<_>>(),
        ["2", "1", "3"]
    );
}

#[tokio::test]
async fn legacy_filters_match_exactly_or_ignore_case() {
    let (_dir, engine) = fixture().await;
    // From here on, all replies have the dates.
    engine.catalog.liked().await.unwrap();
    let reply = |command: Vec<String>| {
        let engine = &engine;
        async move { String::from_utf8(execute(engine, &command).await.unwrap()).unwrap() }
    };
    let exact = reply(
        [
            "find",
            "Artist",
            "The Example Ensemble",
            "Title",
            "Morning Light",
        ]
        .map(str::to_owned)
        .to_vec(),
    )
    .await;
    assert_eq!(exact.matches("file: ").count(), 1);
    assert!(exact.contains("file: spotify:track:demo1\n"));
    let search = reply(
        ["search", "artist", "eXamPle", "Title", "mORning"]
            .map(str::to_owned)
            .to_vec(),
    )
    .await;
    assert_eq!(search, exact);
    let empty = reply(["find", "Artist", "example"].map(str::to_owned).to_vec()).await;
    assert!(empty.is_empty());
    reply(
        ["findadd", "Title", "Second Window", "position", "0"]
            .map(str::to_owned)
            .to_vec(),
    )
    .await;
    assert!(
        reply(vec!["playlistinfo".into()])
            .await
            .starts_with("file: spotify:track:demo2\n")
    );
}

#[tokio::test]
async fn playlist_load_honors_insert_position() {
    let (_dir, engine) = fixture().await;
    for command in [
        &["save", "fixture"][..],
        &["move", "0", "2"],
        &["load", "fixture", "0:1", "0"],
    ] {
        execute(
            &engine,
            &command
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect::<Vec<_>>(),
        )
        .await
        .unwrap();
    }
    let command = ["playlistinfo".into(), "0".into()];
    let first = execute(&engine, &command).await.unwrap();
    assert!(first.starts_with(b"file: spotify:track:demo1\n"));
    let error = execute(
        &engine,
        &["load", "fixture", "0:", "999"].map(str::to_owned),
    )
    .await
    .unwrap_err();
    assert!(failure("load", 0, &error).starts_with("ACK [2@0]"));
}

async fn framing_client(
    engine: Arc<Engine>,
) -> (
    BufReader<tokio::net::unix::OwnedReadHalf>,
    tokio::net::unix::OwnedWriteHalf,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(server, engine));
    let (read, write) = client.into_split();
    let mut read = BufReader::new(read);
    let mut greeting = String::new();
    read.read_line(&mut greeting).await.unwrap();
    assert_eq!(greeting, "OK MPD 0.24.0\n");
    (read, write, task)
}

async fn framing_reply(read: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Vec<u8> {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        let mut reply = Vec::new();
        loop {
            let mut line = Vec::new();
            assert_ne!(read.read_until(b'\n', &mut line).await.unwrap(), 0);
            reply.extend_from_slice(&line);
            if let Some(length) = line.strip_prefix(b"binary: ") {
                let length: usize = std::str::from_utf8(length).unwrap().trim().parse().unwrap();
                let start = reply.len();
                reply.resize(start + length + 1, 0);
                read.read_exact(&mut reply[start..]).await.unwrap();
                assert_eq!(reply.last(), Some(&b'\n'));
            }
            if line == b"OK\n" || line.starts_with(b"ACK ") {
                return reply;
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn binary_limits_are_per_client() {
    let (dir, mut engine) = fixture().await;
    let socket = dir.path().join("artwork.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let catalog = Arc::get_mut(&mut Arc::get_mut(&mut engine).unwrap().catalog).unwrap();
    catalog
        .local
        .set_address(socket.to_string_lossy().into_owned());
    let data: Vec<u8> = (0..20000).map(|i| i as u8).collect();
    let artwork = data.clone();
    let peer = tokio::spawn(async move {
        let mut negotiated = Vec::new();
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut read = BufReader::new(read);
        write.write_all(b"OK MPD 0.24.0\n").await.unwrap();
        loop {
            let mut line = String::new();
            if read.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let args = words(&line).unwrap();
            if args[0] == "binarylimit" {
                negotiated.push(args[1].parse::<usize>().unwrap());
                write.write_all(b"OK\n").await.unwrap();
                continue;
            }
            assert!(matches!(args[0].as_str(), "albumart" | "readpicture"));
            assert_eq!(args[1], "fixture.flac");
            let offset: usize = args[2].parse().unwrap();
            let chunk = &artwork[offset..];
            write
                .write_all(
                    format!(
                        "size: {}\ntype: image/png\nbinary: {}\n",
                        artwork.len(),
                        chunk.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            write.write_all(chunk).await.unwrap();
            write.write_all(b"\nOK\n").await.unwrap();
        }
        assert_eq!(negotiated, [262144, 8192]);
    });
    let (mut read, mut write, task) = framing_client(Arc::clone(&engine)).await;
    let (mut other_read, mut other_write, other_task) = framing_client(Arc::clone(&engine)).await;
    write.write_all(b"binarylimit 1024\n").await.unwrap();
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    for command in ["albumart", "readpicture"] {
        for (offset, length) in [(0, 1024), (1024, 1024), (19968, 32), (20000, 0)] {
            write
                .write_all(format!("{command} mpd:fixture.flac {offset}\nping\n").as_bytes())
                .await
                .unwrap();
            let mut expected =
                format!("size: 20000\ntype: image/png\nbinary: {length}\n").into_bytes();
            expected.extend_from_slice(&data[offset..offset + length]);
            expected.extend_from_slice(b"\nOK\n");
            assert_eq!(framing_reply(&mut read).await, expected);
            assert_eq!(framing_reply(&mut read).await, b"OK\n");
        }
    }
    other_write
        .write_all(b"albumart mpd:fixture.flac 0\n")
        .await
        .unwrap();
    let mut expected = b"size: 20000\ntype: image/png\nbinary: 8192\n".to_vec();
    expected.extend_from_slice(&data[..8192]);
    expected.extend_from_slice(b"\nOK\n");
    assert_eq!(framing_reply(&mut other_read).await, expected);
    write.write_all(b"command_list_ok_begin\nbinarylimit 64\nalbumart mpd:fixture.flac 0\nping\ncommand_list_end\n").await.unwrap();
    let mut expected = b"list_OK\nsize: 20000\ntype: image/png\nbinary: 64\n".to_vec();
    expected.extend_from_slice(&data[..64]);
    expected.extend_from_slice(b"\nlist_OK\nlist_OK\nOK\n");
    assert_eq!(framing_reply(&mut read).await, expected);
    write
        .write_all(b"binarylimit 262144\nreadpicture mpd:fixture.flac 0\nping\n")
        .await
        .unwrap();
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    let mut expected = b"size: 20000\ntype: image/png\nbinary: 20000\n".to_vec();
    expected.extend_from_slice(&data);
    expected.extend_from_slice(b"\nOK\n");
    assert_eq!(framing_reply(&mut read).await, expected);
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    other_write
        .write_all(b"readpicture mpd:fixture.flac 0\n")
        .await
        .unwrap();
    let mut expected = b"size: 20000\ntype: image/png\nbinary: 8192\n".to_vec();
    expected.extend_from_slice(&data[..8192]);
    expected.extend_from_slice(b"\nOK\n");
    assert_eq!(framing_reply(&mut other_read).await, expected);
    write.write_all(b"close\n").await.unwrap();
    other_write.write_all(b"close\n").await.unwrap();
    task.await.unwrap().unwrap();
    other_task.await.unwrap().unwrap();
    drop(engine);
    peer.await.unwrap();
}

#[tokio::test]
async fn invalid_binary_limits_change_nothing() {
    let (_dir, engine) = fixture().await;
    let mut client = ClientState::new();
    client
        .execute(&engine, &words("binarylimit 1024").unwrap())
        .await
        .unwrap();
    for command in [
        "binarylimit",
        "binarylimit 0",
        "binarylimit 63",
        "binarylimit -1",
        "binarylimit 8400897",
        "binarylimit 18446744073709551616",
        "binarylimit nope",
        "binarylimit 64 128",
    ] {
        let error = client
            .execute(&engine, &words(command).unwrap())
            .await
            .unwrap_err();
        assert!(failure("binarylimit", 0, &error).starts_with("ACK [2@0] {binarylimit}"));
        assert_eq!(client.binary_limit, 1024);
    }
    for limit in [64, 5 * 1024 * 1024, 8_388_609, MAX_BINARY_LIMIT] {
        client
            .execute(&engine, &words(&format!("binarylimit {limit}")).unwrap())
            .await
            .unwrap();
        assert_eq!(client.binary_limit, limit);
    }
    assert!(run(&engine, "binarylimit 1024").await.is_empty());
    assert!(try_run(&engine, "binarylimit 63").await.is_err());
}

#[tokio::test]
async fn close_ends_a_command_list() {
    for (begin, expected) in [
        ("command_list_begin", b"".as_slice()),
        ("command_list_ok_begin", b"list_OK\n".as_slice()),
    ] {
        let (_dir, engine) = fixture().await;
        run(&engine, "repeat 1").await;
        run(&engine, "random 1").await;
        let (mut read, mut write, task) = framing_client(Arc::clone(&engine)).await;
        write
            .write_all(format!("{begin}\nrepeat 0\nclose\nrandom 0\ncommand_list_end\n").as_bytes())
            .await
            .unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read.read_to_end(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(reply, expected);
        task.await.unwrap().unwrap();
        let player = engine.player.lock().await;
        assert!(!player.repeat);
        assert!(player.random);
    }
}

#[tokio::test]
async fn a_failed_command_list_does_not_close() {
    let (_dir, engine) = fixture().await;
    let (mut read, mut write, task) = framing_client(engine).await;
    write
        .write_all(b"command_list_ok_begin\nping\nplay 999999\nclose\ncommand_list_end\nping\n")
        .await
        .unwrap();
    let reply = framing_reply(&mut read).await;
    assert!(reply.starts_with(b"list_OK\nACK [2@1] {play} "));
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    write.write_all(b"close\n").await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_unparsable_list_line_gets_one_reply() {
    let (_dir, engine) = fixture().await;
    let (mut read, mut write, task) = framing_client(Arc::clone(&engine)).await;
    write
        .write_all(b"command_list_ok_begin\nping\nadd \"open\nclear\ncommand_list_end\nping\n")
        .await
        .unwrap();
    let reply = framing_reply(&mut read).await;
    assert!(reply.starts_with(b"list_OK\nACK [2@1] {} "));
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
    write.write_all(b"add \"open\nclose\n").await.unwrap();
    assert!(framing_reply(&mut read).await.starts_with(b"ACK [2@0] {} "));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_command_cut_off_by_a_disconnect_does_not_run() {
    for start in [b"".as_slice(), b"idle player\n"] {
        let (_dir, engine) = fixture().await;
        let (read, mut write, task) = framing_client(Arc::clone(&engine)).await;
        write.write_all(start).await.unwrap();
        write.write_all(b"delete 1").await.unwrap();
        drop((read, write));
        task.await.unwrap().unwrap();
        assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
    }
}

#[tokio::test]
async fn invalid_arguments_have_their_own_error() {
    let (_dir, engine) = fixture().await;
    for (command, code) in [
        ("pause maybe", 2),
        ("repeat 2", 2),
        ("delete", 2),
        ("shuffle 2:1", 2),
        ("swap 0 3", 2),
        ("listplaylistinfo \"Demo Mix\" 0:9", 2),
        ("playlistid 99", 50),
        ("partition other", 52),
    ] {
        let error = try_run(&engine, command).await.unwrap_err();
        let reply = failure("command", 0, &error);
        assert!(
            reply.starts_with(&format!("ACK [{code}@0]")),
            "{command}: {reply}"
        );
    }
    let song = run(&engine, "playlistid 2").await;
    assert!(
        String::from_utf8(song)
            .unwrap()
            .ends_with("Pos: 1\nId: 2\n")
    );
    let songs = run(&engine, "playlistinfo 1:9").await;
    assert_eq!(String::from_utf8(songs).unwrap().matches("Id: ").count(), 2);
}

#[tokio::test]
async fn liking_a_song_does_not_disturb_playback() {
    let (_dir, engine) = fixture().await;
    run(&engine, "playid 1").await;
    let song = ["spotify:track:demo2".to_owned()];
    let unlike = engine.catalog.edit_liked(&song, CollectionEdit::Remove);
    assert_eq!(unlike.await.unwrap(), (0, 1));
    let mut events = engine.events.subscribe();
    events.borrow_and_update();
    assert!(Command::NAMES.contains(&"rspc_library_add"));
    assert_eq!(
        execute(
            &engine,
            &words("rspc_library_add spotify:track:demo2").unwrap()
        )
        .await
        .unwrap(),
        b"library_added: 1\n",
    );
    assert!(
        events.has_changed().unwrap(),
        "the UI must be notified immediately"
    );
    assert!(
        events
            .borrow_and_update()
            .contains_key(&Subsystem::Database)
    );
    execute(
        &engine,
        &words("rspc_library_add spotify:track:demo2").unwrap(),
    )
    .await
    .unwrap();
    assert!(
        !events.has_changed().unwrap(),
        "unchanged likes must not reload the library"
    );
    let liked = run(&engine, "listallinfo \"Liked Songs\"").await;
    assert!(
        String::from_utf8(liked)
            .unwrap()
            .contains("Title: Second Window")
    );
    let state = engine.playback().await;
    assert!(state.playing);
    assert_eq!(state.entry.unwrap().id, 1);
    assert!(
        try_run(&engine, "rspc_library_add mpd:file.flac")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn library_update_refreshes_library_only() {
    let (_dir, engine) = fixture().await;
    run(&engine, "playid 1").await;
    let queue = run(&engine, "playlistinfo").await;
    let playlist = run(&engine, "listplaylistinfo \"Demo Mix\"").await;
    let mut events = engine.events.subscribe();
    for uri in ["spotify:album:demoalbum", "spotify:artist:demoartist"] {
        for action in ["remove", "save"] {
            events.borrow_and_update();
            let command = words(&format!("rspc_library_update {uri} {action}")).unwrap();
            assert_eq!(
                execute(&engine, &command).await.unwrap(),
                b"library_updated: 1\n"
            );
            assert!(
                events
                    .borrow_and_update()
                    .contains_key(&Subsystem::Database)
            );
            let items = engine
                .catalog
                .library_items(SelectionKind::Track, "spotify:track:demo1")
                .await
                .unwrap();
            assert_eq!(
                items.iter().find(|item| item.uri == uri).unwrap().saved,
                action == "save"
            );
            assert_eq!(
                execute(&engine, &command).await.unwrap(),
                b"library_updated: 0\n"
            );
            assert!(!events.has_changed().unwrap());
        }
    }
    assert!(
        execute(
            &engine,
            &words("rspc_library_update mpd:file.flac save").unwrap()
        )
        .await
        .is_err()
    );
    assert!(
        execute(
            &engine,
            &words("rspc_library_update spotify:album:demoalbum invalid").unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(run(&engine, "playlistinfo").await, queue);
    assert_eq!(
        run(&engine, "listplaylistinfo \"Demo Mix\"").await,
        playlist
    );
    assert_eq!(engine.catalog.liked().await.unwrap().len(), 3);
    let state = engine.playback().await;
    assert!(state.playing);
    assert_eq!(state.entry.unwrap().id, 1);
}

#[tokio::test]
async fn unliking_a_song_keeps_queue_and_playlists() {
    let (_dir, engine) = fixture().await;
    run(&engine, "playid 1").await;
    let queue = run(&engine, "playlistinfo").await;
    let playlist = run(&engine, "listplaylistinfo \"Demo Mix\"").await;
    let mut events = engine.events.subscribe();
    assert!(Command::NAMES.contains(&"rspc_library_remove"));
    assert!(
        execute(
            &engine,
            &words("rspc_library_remove spotify:track:demo1 mpd:file.flac").unwrap()
        )
        .await
        .is_err()
    );
    assert_eq!(engine.catalog.liked().await.unwrap().len(), 3);
    assert_eq!(
        execute(
            &engine,
            &words(
                "rspc_library_remove spotify:track:demo1 spotify:track:demo1 spotify:track:missing"
            )
            .unwrap()
        )
        .await
        .unwrap(),
        b"library_removed: 1\n"
    );
    assert!(events.has_changed().unwrap());
    assert!(
        events
            .borrow_and_update()
            .contains_key(&Subsystem::Database)
    );
    assert_eq!(
        execute(
            &engine,
            &words("rspc_library_remove spotify:track:demo1").unwrap()
        )
        .await
        .unwrap(),
        b"library_removed: 0\n"
    );
    assert!(!events.has_changed().unwrap());
    let liked = run(&engine, "listallinfo \"Liked Songs\"").await;
    assert!(
        !String::from_utf8(liked)
            .unwrap()
            .contains("spotify:track:demo1")
    );
    assert_eq!(run(&engine, "playlistinfo").await, queue);
    assert_eq!(
        run(&engine, "listplaylistinfo \"Demo Mix\"").await,
        playlist
    );
    let playback = engine.playback().await;
    assert!(playback.playing);
    assert_eq!(playback.entry.unwrap().id, 1);
}

#[tokio::test]
async fn rejected_seek_preserves_playback_state() {
    let (_dir, engine) = fixture().await;
    run(&engine, "playid 1").await;
    run(&engine, "pause 1").await;
    for command in ["seekid 2 NaN", "seekid 2 invalid", "seek 1 inf"] {
        assert!(try_run(&engine, command).await.is_err());
        let state = engine.playback().await;
        assert_eq!(state.entry.unwrap().id, 1, "{command}");
        assert!(!state.playing, "{command}");
    }
}

#[tokio::test]
async fn seeking_a_stopped_track_starts_playback() {
    let (_dir, engine) = fixture().await;
    for command in ["playid 1", "stop", "seekid 1 3"] {
        run(&engine, command).await;
    }
    let state = engine.playback().await;
    assert!(state.playing && !state.stopped);
    assert_eq!(state.entry.unwrap().id, 1);
    assert!(state.position_ms >= 3000);
}

#[tokio::test]
async fn boolean_modes_reject_oneshot() {
    let (_dir, engine) = fixture().await;
    for command in ["repeat oneshot", "random oneshot"] {
        assert!(try_run(&engine, command).await.is_err());
        let player = engine.player.lock().await;
        assert!(!player.repeat && !player.random);
    }
    for command in ["single oneshot", "consume oneshot"] {
        run(&engine, command).await;
    }
    let player = engine.player.lock().await;
    assert_eq!(player.single, Mode::Oneshot);
    assert_eq!(player.queue.consume, Mode::Oneshot);
}

#[tokio::test]
async fn delete_paused_track_keeps_paused() {
    let (_dir, engine) = fixture().await;
    for command in ["playid 1", "pause 1", "deleteid 1"] {
        run(&engine, command).await;
    }
    let state = engine.playback().await;
    assert_eq!(state.entry.unwrap().id, 2);
    assert!(!state.playing && !state.stopped);
    assert_eq!(engine.player.lock().await.queue.entries.len(), 2);
    for command in ["seekcur 12", "pause 0"] {
        run(&engine, command).await;
    }
    let resumed = engine.playback().await;
    assert_eq!(resumed.entry.unwrap().id, 2);
    assert!(resumed.playing && resumed.position_ms >= 12_000);
}

#[tokio::test]
async fn queue_edit_saved_when_replacement_fails() {
    let (_dir, engine) = fixture().await;
    engine.player.lock().await.queue.entries[1].track.uri = Some("unavailable:source".into());
    run(&engine, "playid 1").await;
    engine.flush().await.unwrap();
    assert!(try_run(&engine, "deleteid 1").await.is_err());
    engine.flush().await.unwrap();
    let saved = super::super::queue::Queue::load(&engine.saved.queue_path).unwrap();
    assert_eq!(
        saved
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(saved.current, Some(2));
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn volume_delta_saturates_at_bounds() {
    let (_dir, engine) = fixture().await;
    for (value, expected) in [(i64::MAX, 100), (i64::MIN, 0), (42, 42)] {
        execute(&engine, &words(&format!("volume {value}")).unwrap())
            .await
            .unwrap();
        assert_eq!(engine.playback().await.volume, expected);
    }
}

async fn idle_cancellation_race(fragmented: bool) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(
        dir.path().join("q.json"),
        tokio::sync::mpsc::unbounded_channel().0,
    )
    .await
    .unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(server, Arc::clone(&engine)));
    let (read, mut write) = client.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    read.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("OK MPD"));
    for _ in 0..32 {
        write.write_all(b"idle player\n").await.unwrap();
        if fragmented {
            write.write_all(b"noi").await.unwrap();
            // Let the server read part of the cancellation before the event wins.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        engine.changed(vec![Subsystem::Player]);
        for expected in ["changed: player\n", "OK\n"] {
            line.clear();
            tokio::time::timeout(std::time::Duration::from_secs(1), read.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(line, expected);
        }
        // the frontend may already have sent noidle when the event completes idle.
        write
            .write_all(if fragmented {
                b"dle\nstatus\nping\n"
            } else {
                b"noidle\nstatus\nping\n"
            })
            .await
            .unwrap();
        line.clear();
        tokio::time::timeout(std::time::Duration::from_secs(1), read.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert!(
            line.starts_with("partition: "),
            "status received a stale reply: {line:?}"
        );
        while line != "OK\n" {
            line.clear();
            tokio::time::timeout(std::time::Duration::from_secs(1), read.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            assert!(!line.is_empty() && !line.starts_with("ACK"), "{line:?}");
        }
        line.clear();
        tokio::time::timeout(std::time::Duration::from_secs(1), read.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(line, "OK\n", "ping response");
    }
    write.write_all(b"close\n").await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn late_noidle_keeps_stream_in_sync() {
    idle_cancellation_race(false).await;
}

#[tokio::test]
async fn fragmented_noidle_survives_event() {
    idle_cancellation_race(true).await;
}

#[test]
fn command_quoting_preserves_rmpc_filter_expressions() {
    let a = words("find \"(Artist == 'John\\\\'s Band')\"").unwrap();
    assert_eq!(a[0], "find");
    assert_eq!(a[1], "(Artist == 'John\\'s Band')");
    assert!(words("add \"unterminated").is_err());
    assert_eq!(on_one_line("title\nOK\r\0"), "title OK  ");
}
#[tokio::test]
async fn queue_commands_preserve_ids_and_playback_state() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(
        dir.path().join("q.json"),
        tokio::sync::mpsc::unbounded_channel().0,
    )
    .await
    .unwrap();
    run(&engine, "play 0").await;
    let current = engine.player.lock().await.queue.current;
    run(&engine, "move 0 2").await;
    assert_eq!(engine.player.lock().await.queue.current, current);
    assert!(engine.playback().await.playing);
    run(&engine, "pause 1").await;
    assert!(!engine.playback().await.playing);
    run(&engine, "setvol 42").await;
    assert_eq!(engine.playback().await.volume, 42);
    assert!(try_run(&engine, "playid 99999").await.is_err());
}
#[tokio::test]
async fn unknown_commands_have_their_own_error() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(
        dir.path().join("q.json"),
        tokio::sync::mpsc::unbounded_channel().0,
    )
    .await
    .unwrap();
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(serve(server, engine));
    let (read, mut write) = client.into_split();
    let mut read = BufReader::new(read);
    let mut line = String::new();
    read.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("OK MPD"));
    for (command, expected) in [
        ("not_a_command", "ACK [5@0]"),
        ("playid 999999", "ACK [50@0]"),
        ("play 999999", "ACK [2@0]"),
        ("setvol 150", "ACK [2@0]"),
        ("setvol -1", "ACK [2@0]"),
        ("seekcur NaN", "ACK [2@0]"),
        ("seekcur inf", "ACK [2@0]"),
        ("plchanges notanumber", "ACK [2@0]"),
        ("readpicture spotify:track:demo1 0", "ACK [50@0]"),
        ("albumart spotify:track:demo1 0", "ACK [50@0]"),
    ] {
        write
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        line.clear();
        read.read_line(&mut line).await.unwrap();
        assert!(line.starts_with(expected), "{line}");
    }
    write
        .write_all(b"command_list_ok_begin\nping\nplay 999999\ncommand_list_end\n")
        .await
        .unwrap();
    line.clear();
    read.read_line(&mut line).await.unwrap();
    assert_eq!(line, "list_OK\n");
    line.clear();
    read.read_line(&mut line).await.unwrap();
    assert!(line.starts_with("ACK [2@1] {play}"), "{line}");
    write.write_all(b"close\n").await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn playlist_load_honors_ranges() {
    let (_dir, engine) = fixture().await;
    let original: Vec<_> = engine
        .player
        .lock()
        .await
        .queue
        .entries
        .iter()
        .map(|entry| entry.track.clone())
        .collect();
    for (selection, expected) in [
        ("0:1", vec![0]),
        ("1", vec![1]),
        ("1:", vec![1, 2]),
        ("1:99", vec![1, 2]),
        ("3:", vec![]),
        ("4:99", vec![]),
        ("1:1", vec![]),
    ] {
        run(&engine, "clear").await;
        run(&engine, "add spotify:track:demo3").await;
        execute(
            &engine,
            &words(&format!("load \"Demo Mix\" {selection}")).unwrap(),
        )
        .await
        .unwrap();
        let entries = &engine.player.lock().await.queue.entries;
        let actual: Vec<_> = entries
            .iter()
            .map(|entry| entry.track.uri.clone())
            .collect();
        let expected: Vec<_> = std::iter::once(2)
            .chain(expected)
            .map(|index| original[index].uri.clone())
            .collect();
        assert_eq!(actual, expected, "load range {selection}");
    }
    let before = run(&engine, "playlistinfo").await;
    for selection in ["2:1", "invalid", "0:invalid", "-1:"] {
        assert!(
            execute(
                &engine,
                &words(&format!("load \"Demo Mix\" {selection}")).unwrap()
            )
            .await
            .is_err(),
            "{selection}"
        );
        assert_eq!(run(&engine, "playlistinfo").await, before);
    }
}

#[tokio::test]
async fn playlist_save_create_replace_append() {
    let (_dir, engine) = fixture().await;
    run(&engine, "save Copy").await;
    let songs = |name: &'static str| {
        let catalog = &engine.catalog;
        async move {
            let tracks = catalog.playlist_tracks(name).await.unwrap();
            let uris = tracks.into_iter().map(|track| track.uri.unwrap());
            uris.collect::<Vec<_>>()
        }
    };
    let second = "spotify:track:demo2";
    assert!(try_run(&engine, "save Copy").await.is_err());
    assert!(try_run(&engine, "save Copy create").await.is_err());
    run(&engine, "clear").await;
    run(&engine, "add spotify:track:demo2").await;
    let queue = run(&engine, "playlistinfo").await;
    let mut events = engine.events.subscribe();
    events.borrow_and_update();
    run(&engine, "save Copy replace").await;
    assert!(
        events
            .borrow_and_update()
            .contains_key(&Subsystem::StoredPlaylist)
    );
    assert_eq!(songs("Copy").await, [second]);
    run(&engine, "save Copy append").await;
    assert_eq!(songs("Copy").await, [second; 2]);
    assert_eq!(run(&engine, "playlistinfo").await, queue);
    run(&engine, "save Explicit create").await;
    assert_eq!(songs("Explicit").await, [second]);
    run(&engine, "clear").await;
    run(&engine, "save Copy replace").await;
    assert!(
        engine
            .catalog
            .playlist_tracks("Copy")
            .await
            .unwrap()
            .is_empty()
    );
    run(&engine, "save Copy append").await;
    assert!(
        engine
            .catalog
            .playlist_tracks("Copy")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn playlist_save_rejects_invalid_modes() {
    let (_dir, engine) = fixture().await;
    let original = engine.catalog.playlist_tracks("Demo Mix").await.unwrap();
    let queue = run(&engine, "playlistinfo").await;
    let mut events = engine.events.subscribe();
    events.borrow_and_update();
    for command in [
        "save \"Demo Mix\" invalid",
        "save Missing invalid",
        "save Missing replace",
        "save Missing append",
        "save \"Local Playlists/Missing\" invalid",
    ] {
        let error = try_run(&engine, command).await.unwrap_err();
        if command.ends_with("invalid") {
            assert!(error.to_string().contains("save mode"), "{error:#}");
            assert!(failure("save", 0, &error).starts_with("ACK [2@0] {save}"));
        }
        assert_eq!(
            engine.catalog.playlist_tracks("Demo Mix").await.unwrap(),
            original
        );
        assert!(engine.catalog.playlist_tracks("Missing").await.is_err());
        assert_eq!(run(&engine, "playlistinfo").await, queue);
        assert!(!events.has_changed().unwrap());
    }
}

#[tokio::test]
async fn string_normalization_belongs_to_the_client() {
    let (_dir, engine) = fixture().await;
    let mut client = ClientState::new();
    const LIST: &str = "stringnormalization: strip_diacritics\n";
    for (command, reply) in [
        ("stringnormalization", ""),
        ("stringnormalization available", LIST),
        ("stringnormalization enable strip_diacritics", ""),
        ("stringnormalization", LIST),
        ("stringnormalization disable strip_diacritics", ""),
        ("stringnormalization", ""),
        ("stringnormalization all", ""),
        ("stringnormalization", LIST),
        ("stringnormalization clear", ""),
        ("stringnormalization", ""),
    ] {
        let answer = client.execute(&engine, &words(command).unwrap()).await;
        assert_eq!(answer.unwrap(), reply.as_bytes(), "{command}");
    }
    for command in ["enable", "enable other", "other"] {
        let command = format!("stringnormalization {command}");
        let answer = client.execute(&engine, &words(&command).unwrap()).await;
        assert!(answer.is_err(), "{command}");
    }
}

#[tokio::test]
async fn rejected_command_list_discards_until_end() {
    let (_dir, engine) = fixture().await;
    let (mut read, mut write, task) = framing_client(Arc::clone(&engine)).await;

    // Nested command list must discard the subsequent `clear` through `command_list_end`.
    write
        .write_all(b"command_list_begin\ncommand_list_begin\nclear\ncommand_list_end\nping\n")
        .await
        .unwrap();
    let reply = framing_reply(&mut read).await;
    assert!(
        reply.starts_with(b"ACK [2@0] {} "),
        "{}",
        String::from_utf8_lossy(&reply)
    );
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    assert_eq!(engine.player.lock().await.queue.entries.len(), 3);

    // Invalid UTF-8 inside a list must also discard `clear` until `command_list_end`.
    let mut bad_utf8 = b"command_list_ok_begin\n".to_vec();
    bad_utf8.extend_from_slice(b"add \xff\n");
    bad_utf8.extend_from_slice(b"clear\ncommand_list_end\nping\n");
    write.write_all(&bad_utf8).await.unwrap();
    let reply = framing_reply(&mut read).await;
    assert!(
        reply.starts_with(b"ACK [2@0] {} "),
        "{}",
        String::from_utf8_lossy(&reply)
    );
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    assert_eq!(engine.player.lock().await.queue.entries.len(), 3);

    // Exceeding MAX_COMMAND_LIST_LENGTH must discard `clear` until `command_list_end`.
    let mut huge = String::from("command_list_begin\n");
    for _ in 0..=MAX_COMMAND_LIST_LENGTH {
        huge.push_str("ping\n");
    }
    huge.push_str("clear\ncommand_list_end\nping\n");
    write.write_all(huge.as_bytes()).await.unwrap();
    let reply = framing_reply(&mut read).await;
    assert!(
        reply.starts_with(b"ACK [2@0] {} "),
        "{}",
        String::from_utf8_lossy(&reply)
    );
    assert_eq!(framing_reply(&mut read).await, b"OK\n");
    assert_eq!(engine.player.lock().await.queue.entries.len(), 3);

    write.write_all(b"close\n").await.unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn rspc_playlist_create_ignores_queue_and_validates_inputs() {
    let (_dir, engine) = fixture().await;
    // Empty the queue first so plain `save` could not have produced the songs.
    run(&engine, "clear").await;
    let mut events = engine.events.subscribe();
    events.borrow_and_update();
    run(
        &engine,
        "rspc_playlist_create \"Fresh Mix\" spotify:track:demo2 spotify:track:demo3",
    )
    .await;
    assert!(
        events
            .borrow_and_update()
            .contains_key(&Subsystem::StoredPlaylist)
    );
    let uris: Vec<_> = engine
        .catalog
        .playlist_tracks("Fresh Mix")
        .await
        .unwrap()
        .into_iter()
        .filter_map(|t| t.uri)
        .collect();
    assert_eq!(uris, ["spotify:track:demo2", "spotify:track:demo3"]);
    assert!(engine.player.lock().await.queue.entries.is_empty());

    // Reject duplicate name, missing URIs, and empty URI.
    for cmd in [
        "rspc_playlist_create \"Fresh Mix\" spotify:track:demo1",
        "rspc_playlist_create \"Empty\"",
        "rspc_playlist_create \"Blank\" \"\"",
    ] {
        assert!(try_run(&engine, cmd).await.is_err(), "{cmd}");
    }
}

#[tokio::test]
async fn update_forwards_path_propagates_errors_and_tracks_job_in_status() {
    let (dir, mut engine) = fixture().await;
    let socket = dir.path().join("mpd-update.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let catalog = Arc::get_mut(&mut Arc::get_mut(&mut engine).unwrap().catalog).unwrap();
    catalog
        .local
        .set_address(socket.to_string_lossy().into_owned());

    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
    let (idle_ready_tx, idle_ready_rx) = tokio::sync::oneshot::channel::<()>();
    let (watch_tx, mut watch_rx) = tokio::sync::mpsc::unbounded_channel();
    engine.catalog.local.watch(watch_tx);

    let server = tokio::spawn(async move {
        // Accept watcher connection first.
        let (watch_stream, _) = listener.accept().await.unwrap();
        let (wr, mut ww) = watch_stream.into_split();
        let mut wr = BufReader::new(wr);
        ww.write_all(b"OK MPD 0.24.0\n").await.unwrap();
        let mut line = String::new();
        wr.read_line(&mut line).await.unwrap();
        assert_eq!(line, "idle database stored_playlist update\n");
        let _ = idle_ready_tx.send(());

        // Accept command connection for `update "jazz"` and `rescan` error.
        let (cmd_stream, _) = listener.accept().await.unwrap();
        let (cr, mut cw) = cmd_stream.into_split();
        let mut cr = BufReader::new(cr);
        cw.write_all(b"OK MPD 0.24.0\n").await.unwrap();

        let mut cmd = String::new();
        cr.read_line(&mut cmd).await.unwrap();
        assert_eq!(cmd, "update \"jazz\"\n");
        cw.write_all(b"updating_db: 7\nOK\n").await.unwrap();

        // Notify watcher that update started (still running).
        ww.write_all(b"changed: update\nOK\n").await.unwrap();
        line.clear();
        wr.read_line(&mut line).await.unwrap();
        assert_eq!(line, "status\n");
        ww.write_all(b"state: stop\nupdating_db: 7\nOK\n")
            .await
            .unwrap();
        line.clear();
        wr.read_line(&mut line).await.unwrap();
        assert_eq!(line, "idle database stored_playlist update\n");

        // Wait until the test verifies `updating_db: 7` in daemon status, then finish job.
        let _ = finish_rx.await;
        ww.write_all(b"changed: update\nOK\n").await.unwrap();
        line.clear();
        wr.read_line(&mut line).await.unwrap();
        assert_eq!(line, "status\n");
        ww.write_all(b"state: stop\nOK\n").await.unwrap();

        // Next write returns an MPD error that must propagate.
        cmd.clear();
        cr.read_line(&mut cmd).await.unwrap();
        assert_eq!(cmd, "ping\n");
        cw.write_all(b"OK\n").await.unwrap();
        cmd.clear();
        cr.read_line(&mut cmd).await.unwrap();
        assert_eq!(cmd, "rescan \"missing\"\n");
        cw.write_all(b"ACK [50@0] {rescan} No such directory\n")
            .await
            .unwrap();
    });

    idle_ready_rx.await.unwrap();
    let reply = String::from_utf8(run(&engine, "update \"Local Files/jazz\"").await).unwrap();
    assert_eq!(reply, "updating_db: 7\n");

    // Wait for watcher to process the start event and verify `status` reports updating_db: 7.
    tokio::time::timeout(std::time::Duration::from_secs(2), watch_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let status = String::from_utf8(run(&engine, "status").await).unwrap();
    assert!(status.contains("updating_db: 7\n"), "{status}");

    // Complete the job and verify `status` clears `updating_db`.
    let _ = finish_tx.send(());
    tokio::time::timeout(std::time::Duration::from_secs(2), watch_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let status = String::from_utf8(run(&engine, "status").await).unwrap();
    assert!(!status.contains("updating_db:"), "{status}");

    // MPD failures and extra args must be reported as errors.
    assert!(
        try_run(&engine, "rescan \"Local Files/missing\"")
            .await
            .is_err()
    );
    assert!(try_run(&engine, "update one two").await.is_err());
    drop(engine);
    server.await.unwrap();
}

#[tokio::test]
async fn find_and_findadd_honor_sort_window_and_reject_bad_modifiers() {
    let (_dir, engine) = fixture().await;
    engine.catalog.liked().await.unwrap();

    // Sorted descending by Title with window 0:1 returns only "Second Window".
    let found = String::from_utf8(
        run(
            &engine,
            "find \"(Artist == 'The Example Ensemble')\" sort -Title window 0:1",
        )
        .await,
    )
    .unwrap();
    assert_eq!(found.matches("file: ").count(), 1, "{found}");
    assert!(found.contains("Title: Second Window\n"), "{found}");

    // Sorted ascending by Title with window 1:2 returns only "Morning Light".
    let found = String::from_utf8(
        run(
            &engine,
            "find Artist \"The Example Ensemble\" sort Title window 1:2",
        )
        .await,
    )
    .unwrap();
    assert_eq!(found.matches("file: ").count(), 1, "{found}");
    assert!(found.contains("Title: Morning Light\n"), "{found}");

    // `findadd` respects sort + window + position when inserting into queue.
    run(&engine, "clear").await;
    run(
        &engine,
        "findadd \"(Artist == 'The Example Ensemble')\" sort -Title window 0:1 position 0",
    )
    .await;
    let queue = String::from_utf8(run(&engine, "playlistinfo").await).unwrap();
    assert_eq!(queue.matches("file: ").count(), 1, "{queue}");
    assert!(queue.contains("Title: Second Window\n"), "{queue}");

    // Reject unknown modifiers, `position` on `find`, reversed window, and filterless modifiers.
    for cmd in [
        "find \"(Artist == 'The Example Ensemble')\" bogus 1",
        "find \"(Artist == 'The Example Ensemble')\" position 0",
        "find \"(Artist == 'The Example Ensemble')\" window 2:1",
        "find \"(Artist == 'The Example Ensemble')\" sort UnknownTag",
        "find \"(Artist == 'The Example Ensemble')\" sort",
        "find sort Title",
        "findadd \"(Artist == 'The Example Ensemble')\" bogus 1",
    ] {
        let error = try_run(&engine, cmd).await.unwrap_err();
        assert!(
            failure("find", 0, &error).starts_with("ACK [2@0]"),
            "{cmd}: {error:#}"
        );
    }
    // Failed `findadd` must not mutate the queue.
    assert_eq!(
        String::from_utf8(run(&engine, "playlistinfo").await).unwrap(),
        queue
    );
}

#[tokio::test]
async fn plchanges_and_plchangesposid_honor_ranges() {
    let (_dir, engine) = fixture().await;
    let changes = String::from_utf8(run(&engine, "plchanges 0 1:2").await).unwrap();
    assert_eq!(changes.matches("file: ").count(), 1, "{changes}");
    assert!(changes.contains("file: spotify:track:demo2\n"), "{changes}");
    assert!(changes.contains("Pos: 1\nId: 2\n"), "{changes}");

    let posids = String::from_utf8(run(&engine, "plchangesposid 0 1:2").await).unwrap();
    assert_eq!(posids, "cpos: 1\nId: 2\n");

    let version = engine.player.lock().await.queue.version;
    assert!(
        run(&engine, &format!("plchanges {version} 0:1"))
            .await
            .is_empty()
    );
    assert!(
        run(&engine, &format!("plchangesposid {version} 0:1"))
            .await
            .is_empty()
    );

    for cmd in ["plchanges", "plchanges 0 2:1", "plchanges 0 0:1 extra"] {
        assert!(try_run(&engine, cmd).await.is_err(), "{cmd}");
    }
}

#[tokio::test]
async fn tagtypes_filters_song_metadata_per_client() {
    let (_dir, engine) = fixture().await;
    let mut filtered = ClientState::new();
    let mut other = ClientState::new();

    filtered
        .execute(&engine, &words("tagtypes clear").unwrap())
        .await
        .unwrap();
    assert!(
        filtered
            .execute(&engine, &words("tagtypes").unwrap())
            .await
            .unwrap()
            .is_empty()
    );
    let bare = String::from_utf8(
        filtered
            .execute(&engine, &words("playlistinfo 0").unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(bare.contains("file: spotify:track:demo1\n"), "{bare}");
    assert!(!bare.contains("Title:"), "{bare}");
    assert!(!bare.contains("Artist:"), "{bare}");

    filtered
        .execute(&engine, &words("tagtypes enable Title").unwrap())
        .await
        .unwrap();
    let title_only = String::from_utf8(
        filtered
            .execute(&engine, &words("playlistinfo 0").unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        title_only.contains("Title: Morning Light\n"),
        "{title_only}"
    );
    assert!(!title_only.contains("Artist:"), "{title_only}");

    // Another client still receives all tags.
    let full = String::from_utf8(
        other
            .execute(&engine, &words("playlistinfo 0").unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(full.contains("Title: Morning Light\n"), "{full}");
    assert!(full.contains("Artist: The Example Ensemble\n"), "{full}");

    filtered
        .execute(&engine, &words("tagtypes reset Artist").unwrap())
        .await
        .unwrap();
    let artist_only = String::from_utf8(
        filtered
            .execute(&engine, &words("playlistinfo 0").unwrap())
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(
        artist_only.contains("Artist: The Example Ensemble\n"),
        "{artist_only}"
    );
    assert!(!artist_only.contains("Title:"), "{artist_only}");

    filtered
        .execute(&engine, &words("tagtypes all").unwrap())
        .await
        .unwrap();
    assert_eq!(
        filtered
            .execute(&engine, &words("playlistinfo 0").unwrap())
            .await
            .unwrap(),
        full.as_bytes()
    );

    for bad in [
        "tagtypes bogus",
        "tagtypes enable",
        "tagtypes enable NotATag",
        "tagtypes clear extra",
    ] {
        assert!(
            filtered
                .execute(&engine, &words(bad).unwrap())
                .await
                .is_err(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn output_commands_list_select_and_validate_ids() {
    let (_dir, engine) = fixture().await;
    let listed = String::from_utf8(run(&engine, "outputs").await).unwrap();
    assert!(listed.contains("outputid: 0\n"), "{listed}");
    assert!(listed.contains("outputenabled: 1\n"), "{listed}");

    let mut events = engine.events.subscribe();
    events.borrow_and_update();
    run(&engine, "enableoutput 0").await;
    assert!(events.borrow_and_update().contains_key(&Subsystem::Output));
    run(&engine, "toggleoutput 0").await;
    run(&engine, "disableoutput 0").await;

    let missing = try_run(&engine, "enableoutput 999").await.unwrap_err();
    assert!(failure("enableoutput", 0, &missing).starts_with("ACK [50@0]"));
    let invalid = try_run(&engine, "toggleoutput nope").await.unwrap_err();
    assert!(failure("toggleoutput", 0, &invalid).starts_with("ACK [2@0]"));
}
