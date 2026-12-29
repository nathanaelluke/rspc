use super::*;
use crate::daemon::queue::Queue;
use std::time::Duration;
use tokio::{
    io::Lines,
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    task::JoinHandle,
};

async fn fixture() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let events = tokio::sync::mpsc::unbounded_channel().0;
    let engine = Engine::demo(dir.path().join("q.json"), events)
        .await
        .unwrap();
    (dir, engine)
}
async fn run(engine: &Arc<Engine>, command: &str) -> String {
    let reply = execute(engine, command).await;
    String::from_utf8(reply.unwrap_or_else(|error| panic!("{command}: {error:#}"))).unwrap()
}

struct Client {
    replies: Lines<BufReader<OwnedReadHalf>>,
    write: OwnedWriteHalf,
    server: JoinHandle<Result<()>>,
}
impl Client {
    async fn new(engine: &Arc<Engine>) -> Self {
        let (client, server) = UnixStream::pair().unwrap();
        let server = tokio::spawn(serve(server, Arc::clone(engine)));
        let (read, write) = client.into_split();
        let mut client = Self {
            replies: BufReader::new(read).lines(),
            write,
            server,
        };
        assert_eq!(client.line().await, "OK MPD 0.24.0");
        client
    }
    async fn send(&mut self, text: &str) {
        self.write.write_all(text.as_bytes()).await.unwrap();
    }
    async fn line(&mut self) -> String {
        let line = tokio::time::timeout(Duration::from_secs(2), self.replies.next_line());
        line.await.unwrap().unwrap().unwrap()
    }
}

#[tokio::test]
async fn an_event_can_come_before_the_noidle() {
    for fragmented in [false, true] {
        let (_dir, engine) = fixture().await;
        let mut client = Client::new(&engine).await;
        for _ in 0..32 {
            client.send("idle player\n").await;
            if fragmented {
                client.send("noi").await;
                // Let the server read this part before the event wins.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            engine.changed([Subsystem::Player]);
            assert_eq!(client.line().await, "changed: player");
            assert_eq!(client.line().await, "OK");
            client
                .send(if fragmented {
                    "dle\ngetvol\n"
                } else {
                    "noidle\ngetvol\n"
                })
                .await;
            assert_eq!(client.line().await, "volume: 100");
            assert_eq!(client.line().await, "OK");
        }
        client.send("idle mixer\nnoidle\nclose\n").await;
        assert_eq!(client.line().await, "OK");
        client.server.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn a_command_cut_off_by_a_disconnect_does_not_run() {
    for start in ["", "idle player\n", "command_list_begin\nclear\n"] {
        let (_dir, engine) = fixture().await;
        let Client {
            replies,
            mut write,
            server,
        } = Client::new(&engine).await;
        write
            .write_all(format!("{start}delete 1").as_bytes())
            .await
            .unwrap();
        drop((replies, write));
        server.await.unwrap().unwrap();
        assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
    }
}

#[tokio::test]
async fn a_list_of_commands_stops_at_the_first_error() {
    let (_dir, engine) = fixture().await;
    let mut client = Client::new(&engine).await;
    client
        .send("command_list_ok_begin\nping\nplay 99\nclear\ncommand_list_end\nping\n")
        .await;
    assert_eq!(client.line().await, "list_OK");
    assert!(client.line().await.starts_with("ACK [5@1] {play} "));
    assert_eq!(client.line().await, "OK");
    client.send("add \"open\nnot_a_command\n").await;
    assert!(client.line().await.starts_with("ACK [5@0] {add} "));
    assert!(
        client
            .line()
            .await
            .starts_with("ACK [5@0] {not_a_command} ")
    );
    assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
}

#[tokio::test]
async fn likes_and_saved_albums_leave_everything_else_alone() {
    let (_dir, engine) = fixture().await;
    run(&engine, "playid 1").await;
    let queue = run(&engine, "playlistinfo").await;
    let playlist = run(&engine, "listplaylistinfo \"Demo Mix\"").await;
    let mut events = engine.events.subscribe();
    events.mark_unchanged();
    let song = "spotify:track:demo1";
    for (command, reply) in [
        (
            format!("rspc_library remove {song} {song}"),
            "library_added: 0\nlibrary_removed: 1\n",
        ),
        (
            format!("rspc_library toggle {song}"),
            "library_added: 1\nlibrary_removed: 0\n",
        ),
        (
            "rspc_library remove spotify:album:demoalbum".into(),
            "library_added: 0\nlibrary_removed: 1\n",
        ),
        (
            "rspc_library remove spotify:artist:demoartist".into(),
            "library_added: 0\nlibrary_removed: 1\n",
        ),
    ] {
        assert_eq!(run(&engine, &command).await, reply);
        assert!(events.has_changed().unwrap());
        assert!(
            events
                .borrow_and_update()
                .contains_key(&Subsystem::Database)
        );
    }
    for command in [
        format!("rspc_library add {song}"),
        "rspc_library remove spotify:album:demoalbum".into(),
    ] {
        run(&engine, &command).await;
        assert!(
            !events.has_changed().unwrap(),
            "nothing new must not reload the library"
        );
    }
    for command in [
        "rspc_library add mpd:file.flac",
        "rspc_library add mpd:file.flac spotify:track:demo1",
        "rspc_library invalid spotify:album:demoalbum",
    ] {
        assert!(execute(&engine, command).await.is_err(), "{command}");
    }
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
async fn deleting_the_paused_song_stays_paused() {
    let (_dir, engine) = fixture().await;
    for command in ["playid 1", "pause 1", "deleteid 1"] {
        run(&engine, command).await;
    }
    let state = engine.playback().await;
    assert_eq!(state.entry.unwrap().id, 2);
    assert!(!state.playing && !state.stopped);
    for command in ["seekcur 12", "pause 0"] {
        run(&engine, command).await;
    }
    let state = engine.playback().await;
    assert!(state.playing && state.position_ms >= 12_000);
    assert!(execute(&engine, "seekcur NaN").await.is_err());
}

#[tokio::test]
async fn an_edit_is_saved_even_if_the_next_song_fails() {
    let (_dir, engine) = fixture().await;
    engine.player.lock().await.queue.entries[1].track.uri = Some("unavailable:source".into());
    run(&engine, "playid 1").await;
    assert!(execute(&engine, "deleteid 1").await.is_err());
    engine.flush().await.unwrap();
    let saved = Queue::load(&engine.queue_path).unwrap();
    assert_eq!((saved.entries.len(), saved.current), (2, Some(2)));
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn the_queue_can_be_rearranged() {
    let (_dir, engine) = fixture().await;
    let ids = async || {
        let player = engine.player.lock().await;
        player
            .queue
            .entries
            .iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    };
    run(&engine, "play 0").await;
    run(&engine, "move 0 2").await;
    assert_eq!(ids().await, [2, 3, 1]);
    run(&engine, "move 1: 0").await;
    assert_eq!(ids().await, [3, 1, 2]);
    run(&engine, "moveid 2 1").await;
    assert_eq!(ids().await, [3, 2, 1]);
    for command in [
        "move 0 3",
        "move 0:2 2",
        "moveid 9 0",
        "delete 3",
        "delete 1:9",
        "shuffle 2:1",
    ] {
        assert!(execute(&engine, command).await.is_err(), "{command}");
    }
    assert_eq!(ids().await, [3, 2, 1]);
    assert_eq!(engine.playback().await.entry.unwrap().id, 1);
    run(&engine, "add spotify:track:demo1").await;
    run(&engine, "delete 0:3").await;
    assert_eq!(ids().await, [4]);
    run(&engine, "clear").await;
    run(&engine, "shuffle").await;
}

#[tokio::test]
async fn volume_stays_in_its_range() {
    let (_dir, engine) = fixture().await;
    for (command, volume) in [
        (format!("volume {}", i64::MAX), 100),
        (format!("volume {}", i64::MIN), 0),
        ("volume +42".into(), 42),
        ("setvol 150".into(), 100),
    ] {
        run(&engine, &command).await;
        assert_eq!(engine.volume(), volume, "{command}");
    }
}

#[tokio::test]
async fn playlists_are_made_from_songs_or_the_queue() {
    let (_dir, engine) = fixture().await;
    let mut events = engine.events.subscribe();
    events.mark_unchanged();
    run(
        &engine,
        "rspc_playlist_create New spotify:track:demo2 \"Playlists/Demo Mix\"",
    )
    .await;
    assert!(
        events
            .borrow_and_update()
            .contains_key(&Subsystem::StoredPlaylist)
    );
    let songs = run(&engine, "listplaylist New").await;
    let numbers = songs
        .lines()
        .map(|line| line.strip_prefix("file: spotify:track:demo").unwrap());
    assert_eq!(numbers.collect::<String>(), "2123");
    run(&engine, "save Queue").await;
    assert_eq!(run(&engine, "listplaylist Queue").await.lines().count(), 3);
    for command in [
        "save Queue",
        "rspc_playlist_create New spotify:track:demo1",
        "rspc_playlist_create A",
    ] {
        assert!(execute(&engine, command).await.is_err(), "{command}");
    }
}

#[test]
fn arguments_can_be_quoted() {
    let filter = words(r#"find "(Artist == 'John\\'s Band')" """#).unwrap();
    assert_eq!(filter, ["find", r"(Artist == 'John\'s Band')", ""]);
    assert!(words("add \"unterminated").is_err());
}

#[test]
fn songs_are_sent_with_their_dates() {
    let mut song = crate::spotify::demo::tracks().remove(0);
    song.added_at = Some("2026-11-01T10:00:00Z".parse().unwrap());
    let mut reply = Fields::default();
    add_song(&mut reply, &song);
    let reply = reply.into_text();
    assert!(reply.contains("Added: 2026-11-01T10:00:00+00:00\n"));
    assert!(reply.contains("Date: 2026-01-01\n"));
}
