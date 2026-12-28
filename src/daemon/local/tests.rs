use super::{
    player::{Lease, PlayerState},
    wire::*,
    *,
};
use crate::playback::AudioEvent;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufStream},
    net::UnixStream,
    sync::{Mutex, mpsc, watch},
};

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

fn expired_player(settings: Settings, lease_path: PathBuf, active: bool) -> Player {
    let (client, server) = UnixStream::pair().unwrap();
    drop(server);
    Player {
        settings,
        state: Mutex::new(PlayerState {
            wire: Wire::new(Box::new(client)),
            lease: active.then(|| Lease {
                name: "fixture".into(),
                origin: "default".into(),
                enabled: true,
                volume: None,
            }),
            current: active.then(|| "mpd:fixture.flac".into()),
            observed: active,
            ended: !active,
        }),
        generation: AtomicU64::new(1),
        format: parking_lot::Mutex::default(),
        leased_output: parking_lot::Mutex::new(active.then(|| "fixture".into())),
        closed: AtomicBool::new(false),
        tx: mpsc::unbounded_channel().0,
        done: watch::channel(false).0,
        lease_path,
    }
}

/// A player that has lost its connection and finds no MPD to connect to.
pub(in crate::daemon) fn unreachable_player(directory: &Path) -> Arc<Player> {
    let lease = directory.join("lease.json");
    Arc::new(expired_player(Settings::none(), lease, false))
}

struct FakeMpd {
    dir: tempfile::TempDir,
    address: PathBuf,
    listener: Option<tokio::net::UnixListener>,
}

impl FakeMpd {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let address = dir.path().join("mpd.sock");
        let listener = tokio::net::UnixListener::bind(&address).unwrap();
        Self {
            dir,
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

    fn expired_player(&self, active: bool) -> Player {
        expired_player(self.settings(), self.dir.path().join("lease.json"), active)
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
async fn spotify_plays_when_mpd_is_gone() {
    let directory = tempfile::tempdir().unwrap();
    let player = expired_player(
        Settings {
            address: directory
                .path()
                .join("missing.sock")
                .to_string_lossy()
                .into_owned(),
            ..Settings::default()
        },
        directory.path().join("lease.json"),
        false,
    );
    player.stop().await.unwrap();
    player.stop().await.unwrap();
}

#[tokio::test]
async fn handoff_reconnects_and_restores_output() {
    let mut mpd = FakeMpd::new();
    let server = mpd.serve(vec![
        (
            "listpartitions",
            "partition: default\npartition: rspc\nOK\n",
        ),
        ("partition \"rspc\"", "OK\n"),
        ("stop", "OK\n"),
        ("partition \"default\"", "OK\n"),
        ("moveoutput \"fixture\"", "OK\n"),
        (
            "outputs",
            "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 1\nOK\n",
        ),
        ("partition \"rspc\"", "OK\n"),
    ]);
    let player = mpd.expired_player(true);
    tokio::time::timeout(Duration::from_secs(3), player.stop())
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
    let state = player.state.lock().await;
    assert!(state.current.is_none() && state.lease.is_none());
}

#[tokio::test]
async fn controls_reconnect_in_the_owned_partition() {
    let mut mpd = FakeMpd::new();
    let server = mpd.serve(vec![
        ("partition \"rspc\"", "OK\n"),
        ("pause 1", "OK\n"),
        ("ping", "OK\n"),
        ("status", "state: pause\nvolume: 40\nelapsed: 2.000\nOK\n"),
        ("currentsong", "file: fixture.flac\nOK\n"),
    ]);
    let player = mpd.expired_player(true);
    tokio::time::timeout(Duration::from_secs(3), player.pause(true))
        .await
        .unwrap()
        .unwrap();
    server.await.unwrap();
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
        // The edit applied, but the acknowledgement was lost.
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
    // A write must fail without attempting to open a replacement connection.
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
    // The peer accepts only one connection.
    let server = mpd.serve(vec![
        (
            "albumart \"plain.flac\" 0",
            "ACK [50@0] {albumart} No file exists\n",
        ),
        ("status", "volume: 40\nOK\n"),
    ]);
    let artwork = library.artwork("albumart", "plain.flac", 0, DEFAULT_BINARY_LIMIT);
    assert!(artwork.await.unwrap_err().is::<CommandFailure>());
    assert!(library.wire.lock().await.is_some());
    assert_eq!(library.volume().await, Some(40));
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
        // The old listing is gone before the change is announced.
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
async fn local_load_preserves_volume_after_reconnect() {
    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let player = expired_player(
        Settings {
            address: address.to_string_lossy().into_owned(),
            ..Settings::default()
        },
        directory.path().join("lease.json"),
        false,
    );
    player.generation.store(0, Ordering::Relaxed);
    let (client, peer) = UnixStream::pair().unwrap();
    player.state.lock().await.wire = Wire::new(Box::new(client));
    let first = tokio::spawn(async move {
        let mut peer = BufStream::new(peer);
        for (expected, response) in [
            ("ping", "OK\n"),
            ("partition \"default\"", "OK\n"),
            ("status", "volume: 88\nstate: stop\nOK\n"),
            (
                "outputs",
                "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 1\nOK\n",
            ),
            ("partition \"rspc\"", "OK\n"),
            ("moveoutput \"fixture\"", "OK\n"),
            (
                "outputs",
                "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 1\nOK\n",
            ),
            ("enableoutput 0", "OK\n"),
            ("command_list_begin", ""),
        ] {
            let mut command = String::new();
            peer.read_line(&mut command).await.unwrap();
            assert_eq!(command.trim_end(), expected);
            peer.write_all(response.as_bytes()).await.unwrap();
            peer.flush().await.unwrap();
        }
    });
    let second = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufStream::new(stream);
        stream.write_all(b"OK MPD 0.24.0\n").await.unwrap();
        stream.flush().await.unwrap();
        for (expected, response) in [
            ("partition \"rspc\"", "OK\n"),
            ("partition \"rspc\"", "OK\n"),
            ("moveoutput \"fixture\"", "OK\n"),
            (
                "outputs",
                "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 1\nOK\n",
            ),
            ("enableoutput 0", "OK\n"),
            ("command_list_begin", ""),
            ("stop", ""),
            ("clear", ""),
            ("repeat 0", ""),
            ("random 0", ""),
            ("single 1", ""),
            ("consume 0", ""),
            ("addid \"next.flac\"", ""),
            ("command_list_end", "Id: 1\nOK\n"),
            ("setvol 25", "OK\n"),
            ("play 0", "OK\n"),
            ("status", "volume: 25\nstate: play\nOK\n"),
            ("ping", "OK\n"),
            ("status", "volume: 25\nstate: play\nelapsed: 1.000\nOK\n"),
            ("currentsong", "file: next.flac\nOK\n"),
        ] {
            let mut command = String::new();
            stream.read_line(&mut command).await.unwrap();
            if command == "status\n" && expected != "status" {
                stream
                    .write_all(b"volume: 88\nstate: stop\nOK\n")
                    .await
                    .unwrap();
                stream.flush().await.unwrap();
                command.clear();
                stream.read_line(&mut command).await.unwrap();
            }
            assert_eq!(command.trim_end(), expected);
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }
    });
    tokio::time::timeout(
        Duration::from_secs(3),
        player.load("mpd:next.flac", 2, Some(25), 0),
    )
    .await
    .unwrap()
    .unwrap();
    first.await.unwrap();
    second.await.unwrap();
    let state = player.state.lock().await;
    assert_eq!(state.current.as_deref(), Some("mpd:next.flac"));
    assert!(state.observed && !state.ended);
    assert_eq!(player.generation.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn reconnecting_a_load_is_atomic() {
    let directory = tempfile::tempdir().unwrap();
    let address = directory.path().join("mpd.sock");
    let listener = tokio::net::UnixListener::bind(&address).unwrap();
    let player = Arc::new(expired_player(
        Settings {
            address: address.to_string_lossy().into_owned(),
            ..Settings::default()
        },
        directory.path().join("lease.json"),
        true,
    ));
    let (client, peer) = UnixStream::pair().unwrap();
    player.state.lock().await.wire = Wire::new(Box::new(client));
    let (failed, failure) = tokio::sync::oneshot::channel();
    let first = tokio::spawn(async move {
        let mut peer = BufStream::new(peer);
        for (expected, response) in [
            ("ping", "OK\n"),
            ("status", "volume: 40\nOK\n"),
            ("partition \"rspc\"", "OK\n"),
            ("moveoutput \"fixture\"", "OK\n"),
            (
                "outputs",
                "outputid: 0\noutputname: fixture\nplugin: pulse\nOK\n",
            ),
            ("enableoutput 0", "OK\n"),
        ] {
            let mut command = String::new();
            peer.read_line(&mut command).await.unwrap();
            assert_eq!(command.trim_end(), expected);
            peer.write_all(response.as_bytes()).await.unwrap();
            peer.flush().await.unwrap();
        }
        let mut command = String::new();
        peer.read_line(&mut command).await.unwrap();
        assert_eq!(command, "command_list_begin\n");
        failed.send(()).unwrap();
        tokio::task::yield_now().await;
        // Drop the connection before clearing the previous song. An observer
        // must not see this half-loaded state under the new request ID.
    });
    let mut commands = vec![
        ("partition \"rspc\"", "OK\n"),
        ("status", "volume: 40\nOK\n"),
        ("partition \"rspc\"", "OK\n"),
        ("moveoutput \"fixture\"", "OK\n"),
        (
            "outputs",
            "outputid: 0\noutputname: fixture\nplugin: pulse\nOK\n",
        ),
        ("enableoutput 0", "OK\n"),
        ("command_list_begin", ""),
        ("stop", ""),
        ("clear", ""),
        ("repeat 0", ""),
        ("random 0", ""),
        ("single 1", ""),
        ("consume 0", ""),
        ("addid \"next.flac\"", ""),
        ("command_list_end", "OK\n"),
        ("setvol 40", "OK\n"),
        ("play 0", "OK\n"),
    ];
    commands.push(("status", "volume: 40\nstate: play\nOK\n"));
    for _ in 0..2 {
        commands.extend([
            ("ping", "OK\n"),
            ("status", "volume: 40\nstate: play\nelapsed: 1.000\nOK\n"),
            ("currentsong", "file: next.flac\nOK\n"),
        ]);
    }
    let second = scripted_peer(listener, commands);
    let observer = Arc::clone(&player);
    let observe = tokio::spawn(async move {
        failure.await.unwrap();
        observer.observe().await
    });
    tokio::time::timeout(
        Duration::from_secs(5),
        player.load("mpd:next.flac", 2, Some(40), 0),
    )
    .await
    .unwrap()
    .unwrap();
    observe.await.unwrap().unwrap();
    first.await.unwrap();
    second.await.unwrap();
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
        assert_eq!(command, "pause 1\n");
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
        result = wire.command("pause 1") => panic!("command completed before its reply: {result:?}"),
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
            ("pause 1\n", "ACK [50@0] {pause} Not playing\n"),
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
    let error = wire.command("pause 1").await.unwrap_err();
    assert!(!disconnected(&error));
    assert!(error.to_string().contains("Not playing"));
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
        assert_eq!(command, "pause 1\n");
        server
            .write_all(b"ACK [50@0] {pause} Not playing")
            .await
            .unwrap();
        server.flush().await.unwrap();
    });
    let mut wire = Wire::new(Box::new(client));
    assert!(disconnected(&wire.command("pause 1").await.unwrap_err()));
    assert!(disconnected(&wire.command("ping").await.unwrap_err()));
    task.await.unwrap();
}

#[tokio::test]
async fn startup_volume_waits_for_the_output_mixer() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(&mut server);
        for reply in [
            "ACK [5@0] {setvol} All outputs are disabled\n",
            "ACK [5@0] {setvol} Failed to set mixer for \"Fixture output\"; disconnected\n",
            "OK\n",
        ] {
            let mut command = String::new();
            server.read_line(&mut command).await.unwrap();
            assert_eq!(command, "setvol 40\n");
            server.write_all(reply.as_bytes()).await.unwrap();
            server.flush().await.unwrap();
        }
    });
    let mut wire = Wire::new(Box::new(client));
    wire.volume(40, true).await.unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn startup_volume_does_not_retry_other_mpd_errors() {
    let (client, mut server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut command = String::new();
        let mut server = BufStream::new(&mut server);
        server.read_line(&mut command).await.unwrap();
        assert_eq!(command, "setvol 40\n");
        server
            .write_all(b"ACK [4@0] {setvol} permission denied\n")
            .await
            .unwrap();
        server.flush().await.unwrap();
    });
    let mut wire = Wire::new(Box::new(client));
    let error = wire.volume(40, true).await.unwrap_err();
    assert!(error.to_string().contains("permission denied"));
    task.await.unwrap();
}

#[tokio::test]
async fn startup_volume_stops_when_mixer_unavailable() {
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        loop {
            let mut command = String::new();
            if server.read_line(&mut command).await.unwrap() == 0 {
                break;
            }
            assert_eq!(command, "setvol 40\n");
            server
                .write_all(b"ACK [5@0] {setvol} All outputs are disabled\n")
                .await
                .unwrap();
            server.flush().await.unwrap();
        }
    });
    let mut wire = Wire::new(Box::new(client));
    let error = tokio::time::timeout(Duration::from_secs(5), wire.volume(40, true))
        .await
        .unwrap()
        .unwrap_err();
    assert!(mixer_unavailable(&error));
    drop(wire);
    task.await.unwrap();
}

/// The volume commands that belong to loading a song. The other commands of the
/// sequence are always the same.
#[derive(Default)]
struct VolumeCase {
    /// MPD's status during the song before.
    previous_status: Option<&'static str>,
    /// The volume to set, if any.
    volume: Option<u8>,
    /// Set if the mixer refuses the volume until playback has started.
    refusal: Option<&'static str>,
    /// MPD goes back to an old volume when playback starts.
    mixer_forgets: bool,
    position_ms: u64,
}

impl VolumeCase {
    /// Everything MPD should be asked, in order, with its replies.
    fn expected_commands(&self) -> Vec<(String, String)> {
        let mut commands = Vec::new();
        let expect = |commands: &mut Vec<(String, String)>, command: &str, reply: &str| {
            commands.push((command.to_owned(), format!("{reply}OK\n")));
        };
        expect(&mut commands, "ping", "");
        if let Some(status) = self.previous_status {
            expect(&mut commands, "status", status);
        }
        expect(&mut commands, "partition \"rspc\"", "");
        expect(&mut commands, "moveoutput \"fixture\"", "");
        expect(
            &mut commands,
            "outputs",
            "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 1\n",
        );
        expect(&mut commands, "enableoutput 0", "");
        for command in [
            "command_list_begin",
            "stop",
            "clear",
            "repeat 0",
            "random 0",
            "single 1",
            "consume 0",
            "addid \"next.flac\"",
        ] {
            commands.push((command.to_owned(), String::new()));
        }
        expect(&mut commands, "command_list_end", "");
        let play = match self.position_ms {
            0 => "play 0".to_owned(),
            position => format!("seek 0 {:.3}", position as f64 / 1000.0),
        };
        let Some(volume) = self.volume else {
            expect(&mut commands, &play, "");
            return commands;
        };
        let set = format!("setvol {volume}");
        let done = format!("volume: {volume}\nstate: play\n");
        expect(&mut commands, &set, "");
        expect(&mut commands, &play, "");
        if let Some(refusal) = self.refusal {
            let first = commands.len() - 2;
            commands[first].1 = refusal.to_owned();
            commands.push((set, "OK\n".into()));
            commands.push(("status".into(), format!("{done}OK\n")));
        } else if self.mixer_forgets {
            expect(&mut commands, "status", "state: play\n");
            expect(&mut commands, "status", "volume: 64\nstate: play\n");
            expect(&mut commands, &set, "");
        } else {
            expect(&mut commands, "status", &done);
        }
        commands
    }

    /// Load a song and check every command, without a real MPD or audio device.
    async fn check(self) {
        let volume = self.volume.unwrap_or(73);
        let mut commands = self.expected_commands();
        // The player then follows the song.
        let status = format!("volume: {volume}\nstate: play\nelapsed: 1.000\nOK\n");
        let song = "file: next.flac\nTitle: Next\nOK\n";
        commands.extend([
            ("ping".into(), "OK\n".into()),
            ("status".into(), status),
            ("currentsong".into(), song.into()),
        ]);
        let directory = tempfile::tempdir().unwrap();
        let (mut player, server) = connected_player(commands, directory.path().join("lease.json"));
        let (tx, mut events) = mpsc::unbounded_channel();
        player.tx = tx;
        let state = player.state.get_mut();
        state.current = self.previous_status.map(|_| "mpd:previous.flac".into());
        state.observed = false;
        let load = player.load("mpd:next.flac", 2, Some(40), self.position_ms);
        tokio::time::timeout(Duration::from_secs(5), load)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
        let mut updates = std::iter::from_fn(|| events.try_recv().ok());
        assert!(updates.any(|update| {
            let reported =
                matches!(update.event, AudioEvent::Volume { value, .. } if value == volume);
            update.epoch == 2 && reported
        }));
    }
}

#[tokio::test]
async fn volume_reapplied_when_mixer_opens() {
    for refusal in [
        "ACK [5@0] {setvol} All outputs are disabled\n",
        "ACK [5@0] {setvol} Failed to set mixer for \"Fixture output\"; disconnected\n",
    ] {
        let case = VolumeCase {
            volume: Some(40),
            refusal: Some(refusal),
            ..Default::default()
        };
        case.check().await;
    }
}

#[tokio::test]
async fn track_changes_keep_volume_and_offset() {
    let case = VolumeCase {
        previous_status: Some("volume: 73\nstate: pause\n"),
        volume: Some(73),
        position_ms: 1234,
        ..Default::default()
    };
    case.check().await;
}

#[tokio::test]
async fn natural_end_does_not_restore_stale_volume() {
    let case = VolumeCase {
        previous_status: Some("volume: -1\nstate: stop\n"),
        ..Default::default()
    };
    case.check().await;
}

#[tokio::test]
async fn a_restored_mixer_level_is_replaced_at_start() {
    let case = VolumeCase {
        volume: Some(40),
        mixer_forgets: true,
        ..Default::default()
    };
    case.check().await;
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

const FOREIGN_OUTPUT: &str =
    "outputid: 0\noutputname: fixture\nplugin: pulse\noutputenabled: 0\nOK\n";
const NO_OUTPUT: &str = "ACK [50@0] {moveoutput} No such output\n";

fn connected_player<Text: AsRef<str> + Send + 'static>(
    commands: Vec<(Text, Text)>,
    lease_path: PathBuf,
) -> (Player, tokio::task::JoinHandle<()>) {
    let (client, server) = UnixStream::pair().unwrap();
    let task = tokio::spawn(async move {
        let mut server = BufStream::new(server);
        for (expected, reply) in commands {
            let mut command = String::new();
            server.read_line(&mut command).await.unwrap();
            assert_eq!(command.trim_end(), expected.as_ref());
            server.write_all(reply.as_ref().as_bytes()).await.unwrap();
            server.flush().await.unwrap();
        }
    });
    let mut player = expired_player(Settings::none(), lease_path, true);
    player.state.get_mut().wire = Wire::new(Box::new(client));
    (player, task)
}

#[tokio::test]
async fn stopping_returns_an_mpd_0_25_output() {
    // The first listing would look like ownership if the plugin were trusted.
    let directory = tempfile::tempdir().unwrap();
    let (player, server) = connected_player(
        vec![
            (
                "listpartitions",
                "partition: default\npartition: rspc\nOK\n",
            ),
            ("partition \"rspc\"", "OK\n"),
            ("stop", "OK\n"),
            ("partition \"default\"", "OK\n"),
            ("moveoutput \"fixture\"", "OK\n"),
            ("outputs", FOREIGN_OUTPUT),
            ("partition \"rspc\"", "OK\n"),
        ],
        directory.path().join("lease.json"),
    );
    player.stop().await.unwrap();
    server.await.unwrap();
    assert!(player.state.lock().await.lease.is_none());
}

#[tokio::test]
async fn removed_output_lease_dropped_on_handoff() {
    let directory = tempfile::tempdir().unwrap();
    let lease_path = directory.path().join("lease.json");
    std::fs::write(&lease_path, "{}").unwrap();
    let (player, server) = connected_player(
        vec![
            (
                "listpartitions",
                "partition: default\npartition: rspc\nOK\n",
            ),
            ("partition \"rspc\"", "OK\n"),
            ("stop", "OK\n"),
            ("partition \"default\"", "OK\n"),
            ("moveoutput \"fixture\"", NO_OUTPUT),
            ("partition \"rspc\"", "OK\n"),
        ],
        lease_path.clone(),
    );
    player.stop().await.unwrap();
    server.await.unwrap();
    assert!(player.state.lock().await.lease.is_none());
    assert!(!lease_path.exists());
}

#[tokio::test]
async fn failed_output_move_retains_lease() {
    let directory = tempfile::tempdir().unwrap();
    let (player, server) = connected_player(
        vec![
            ("listpartitions", "partition: default\nOK\n"),
            ("partition \"default\"", "OK\n"),
            (
                "moveoutput \"fixture\"",
                "ACK [4@0] {moveoutput} you don't have permission for \"moveoutput\"\n",
            ),
        ],
        directory.path().join("lease.json"),
    );
    assert!(player.stop().await.is_err());
    server.await.unwrap();
    assert!(player.state.lock().await.lease.is_some());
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
        output: Some("Speakers".into()),
        ..Default::default()
    });
    assert_eq!(settings.address, "music:6600");
    assert_eq!(settings.password, None);
    assert_eq!(settings.output.as_deref(), Some("Speakers"));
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
    // What is not known is left out, so that a theme can show something else.
    for field in ["Album:", "Date:", "Track:", "Pos:", "Id:"] {
        assert!(!reply.contains(&format!("\n{field}")), "{reply}");
    }
    let found = |query| {
        crate::daemon::filter::matches(track, &crate::daemon::filter::parse(query).unwrap(), false)
    };
    assert!(found("(composer == 'Two')") && found("(originaldate == '1970')"));
    assert!(!found("(composer == 'Three')"));
}

#[tokio::test]
async fn dedicated_output_skips_default_partition() {
    let mut mpd = FakeMpd::new();
    let server = mpd.serve(vec![
        ("partition \"rspc\"", "OK\n"),
        (
            "outputs",
            "outputid: 0\noutputname: dedicated\nplugin: pipewire\noutputenabled: 1\nOK\n",
        ),
    ]);
    let mut settings = mpd.settings();
    settings.takeover_output = false;
    let lease_path = mpd.dir.path().join("lease.json");
    let wire = Wire::open(&settings).await.unwrap();
    let player = Player {
        settings,
        state: Mutex::new(PlayerState {
            wire,
            lease: None,
            current: None,
            observed: false,
            ended: false,
        }),
        generation: AtomicU64::new(1),
        format: parking_lot::Mutex::default(),
        leased_output: parking_lot::Mutex::new(None),
        closed: AtomicBool::new(false),
        tx: mpsc::unbounded_channel().0,
        done: watch::channel(false).0,
        lease_path: lease_path.clone(),
    };
    let mut state = player.state.lock().await;
    player.claim(&mut state).await.unwrap();
    assert!(state.lease.is_none());
    assert!(player.leased_output.lock().is_none());
    assert!(!lease_path.exists());
    drop(state);
    server.await.unwrap();
}
