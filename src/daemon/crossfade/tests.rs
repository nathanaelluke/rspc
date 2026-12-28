use super::*;
use crate::{
    daemon::{options::Mode, queue::Queue},
    playback::Direction,
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

const A: &str = "spotify:track:a";
const B: &str = "spotify:track:b";
const C: &str = "spotify:track:c";
const LENGTH: u64 = 200_000;

/// A player that behaves like Soloist: it keeps its own queue, which only
/// skipping or the end of a song shortens, and it fades when told to.
struct Fixture {
    engine: Arc<Engine>,
    soloist: Arc<Soloist>,
    /// Ends the current song at the given place, as Soloist would by itself.
    end: mpsc::UnboundedSender<u64>,
    commands: Arc<Mutex<Vec<String>>>,
    _dir: tempfile::TempDir,
}

fn playing(uri: &str, position: u64) -> Value {
    json!({"type":"playback_state", "status":"playing", "is_active":true,
        "item":{"uri":uri, "decorations":{"playback":{"duration_ms":LENGTH}}},
        "position":{"position_ms":position, "speed":1.0}})
}
fn upcoming(queue: &[String]) -> Value {
    let mut songs: Vec<_> = queue
        .iter()
        .map(|uri| json!({"source":"queue", "item":{"uri":uri}}))
        .collect();
    songs.push(json!({"source":"autoplay", "item":{"uri":"spotify:track:suggestion"}}));
    json!({"type":"queue_changed", "upcoming":songs})
}

impl Fixture {
    async fn new(uris: &[&str], chosen: Option<u8>, account: u8) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (end, mut ends) = mpsc::unbounded_channel::<u64>();
        let seen = Arc::clone(&commands);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut queue: Vec<String> = Vec::new();
            let mut current = String::new();
            let mut replies =
                vec![json!({"type":"auth_state", "logged_in":true, "is_active":true})];
            loop {
                for reply in replies.drain(..) {
                    let text = reply.to_string();
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                let next = |queue: &mut Vec<String>| {
                    if queue.is_empty() {
                        "spotify:track:suggestion".to_owned()
                    } else {
                        queue.remove(0)
                    }
                };
                tokio::select! {
                    position = ends.recv() => {
                        let Some(position) = position else { return };
                        // The song is not over yet when Soloist moves on.
                        replies.push(json!({"type":"position_sync",
                            "position":{"position_ms":position, "speed":1.0}}));
                        let old = std::mem::replace(&mut current, next(&mut queue));
                        if old != current {
                            replies.push(json!({"type":"track_changed", "item":{"uri":current}}));
                        }
                        replies.push(upcoming(&queue));
                        replies.push(playing(&current, 0));
                    }
                    message = socket.next() => {
                        let Some(Ok(Message::Text(text))) = message else { return };
                        let request: Value = serde_json::from_str(&text).unwrap();
                        let name = request["command"].as_str().unwrap();
                        let uri = request["uri"].as_str().unwrap_or_default();
                        if name != "get_state" && !name.starts_with("set_") {
                            seen.lock().push(format!("{name} {uri}").trim().to_owned());
                        }
                        if name == "get_state" {
                            replies.push(playing(&current, 300));
                            continue;
                        }
                        replies.push(json!({"type":"command_result", "command":name}));
                        match name {
                            "add_to_queue" => queue.push(uri.to_owned()),
                            "skip_next" => current = next(&mut queue),
                            "play" if !uri.is_empty() => current = uri.to_owned(),
                            _ => continue,
                        }
                        if name != "add_to_queue" {
                            replies.push(playing(&current, 0));
                        }
                        replies.push(upcoming(&queue));
                    }
                }
            }
        });
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.json");
        let template = crate::spotify::demo::tracks().remove(0);
        let mut tracks = vec![template; uris.len()];
        for (track, uri) in tracks.iter_mut().zip(uris) {
            track.uri = Some((*uri).into());
            track.duration_ms = LENGTH;
            // Without a name, nothing is written to the listening history.
            track.name = String::new();
        }
        let mut queue = Queue::default();
        queue.add(tracks, 0).unwrap();
        queue.save(&path).unwrap();
        let (tx, mut updates) = mpsc::unbounded_channel();
        let engine = Engine::offline(path, tx.clone()).await.unwrap();
        // Connections are numbered, and this one stands in for the first.
        engine.expect_soloist(1);
        let soloist = Arc::new(Soloist::test_connection(socket, tx));
        while !soloist.logged_in() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        *engine.spotify.player.write().await = Some(Arc::clone(&soloist));
        let listener = Arc::clone(&engine);
        tokio::spawn(async move {
            while let Some(update) = updates.recv().await {
                let _ = listener
                    .audio_event(update.backend, update.epoch, update.event)
                    .await;
            }
        });
        engine.crossfade.state.lock().account = Some((account, Instant::now()));
        engine.catalog.settings.lock().crossfade = chosen;
        let fixture = Self {
            engine,
            soloist,
            end,
            commands,
            _dir: dir,
        };
        fixture.engine.play_id(1).await.unwrap();
        fixture.until_playing(1).await;
        fixture
    }
    async fn until_playing(&self, id: u32) {
        let started = Instant::now();
        loop {
            let state = self.engine.playback().await;
            if state.playing && state.entry.as_ref().map(|entry| entry.id) == Some(id) {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "song {id} did not start; at {:?}, playing {}, error {:?}",
                state.entry.map(|entry| entry.id),
                state.playing,
                state.error
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    async fn go_to(&self, position: u64) {
        let mut p = self.engine.player.lock().await;
        p.position_ms = position;
        p.last_tick = Instant::now();
    }
    /// Commands since the last call.
    fn commands(&self) -> Vec<String> {
        std::mem::take(&mut self.commands.lock())
    }
    async fn wait_until(&self, what: &str, check: impl Fn() -> bool) {
        let started = Instant::now();
        while !check() {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    async fn wait_stopped(&self) {
        let started = Instant::now();
        while !self.engine.playback().await.stopped {
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "playback did not stop"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
}

#[tokio::test]
async fn songs_fade_into_each_other_without_a_restart() {
    const OTHER: &str = "spotify:track:other";
    let f = Fixture::new(&[A, B, C], None, 6).await;
    f.commands();
    f.go_to(100_000).await;
    f.engine.prepare_crossfade().await;
    assert!(f.commands().is_empty(), "too early to decide");
    for (id, next) in [(2, B), (3, C)] {
        f.go_to(LENGTH - 15_000).await;
        f.engine.prepare_crossfade().await;
        f.engine.prepare_crossfade().await;
        f.wait_until("queued track", || !f.soloist.can_queue(OTHER))
            .await;
        assert_eq!(f.commands(), [format!("add_to_queue {next}")]);
        f.end.send(LENGTH - 6_000).unwrap();
        f.until_playing(id).await;
        f.wait_until("queue drained", || f.soloist.can_queue(OTHER))
            .await;
        assert!(f.commands().is_empty(), "the song must not start again");
        let state = f.engine.playback().await;
        assert!((300..2000).contains(&state.position_ms));
    }
    // Nothing follows, so the queue ends. The account was set in Spotify's own
    // app, so rspc leaves it alone.
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    assert!(f.commands().is_empty());
    f.end.send(LENGTH - 6_000).unwrap();
    f.wait_stopped().await;
    f.wait_until("pause command", || !f.commands.lock().is_empty())
        .await;
    assert_eq!(f.commands(), ["pause"]);
}

#[tokio::test]
async fn without_an_overlap_nothing_is_queued_early() {
    for chosen in [None, Some(0)] {
        let f = Fixture::new(&[A, B], chosen, 0).await;
        f.commands();
        f.go_to(LENGTH - 5_000).await;
        f.engine.prepare_crossfade().await;
        f.end.send(LENGTH).unwrap();
        f.until_playing(2).await;
        assert_eq!(f.commands(), [format!("play {B}")]);
    }
}

#[tokio::test]
async fn a_queue_edited_too_late_still_plays_the_right_song() {
    const OTHER: &str = "spotify:track:other";
    let f = Fixture::new(&[A, B, C], None, 6).await;
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    f.wait_until("queued track", || !f.soloist.can_queue(OTHER))
        .await;
    f.commands();
    f.engine
        .edit_queue(|queue| queue.delete(1, 2))
        .await
        .unwrap();
    f.engine.prepare_crossfade().await;
    assert!(f.commands().is_empty(), "only one song can wait");
    f.end.send(LENGTH - 6_000).unwrap();
    f.until_playing(3).await;
    assert_eq!(f.commands(), [format!("play {C}")]);
    f.wait_until("Spotify queue cleared", || f.soloist.can_queue(OTHER))
        .await;
}

#[tokio::test]
async fn skipping_removes_the_song_queued_for_crossfade() {
    const OTHER: &str = "spotify:track:other";
    // Next is the song that waits already.
    let f = Fixture::new(&[A, B, C], None, 6).await;
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    f.wait_until("queued B", || !f.soloist.can_queue(OTHER))
        .await;
    f.commands();
    f.engine.skip(Direction::Next).await.unwrap();
    f.until_playing(2).await;
    assert_eq!(f.commands(), ["skip_next"]);
    f.wait_until("queue empty after skip", || f.soloist.can_queue(OTHER))
        .await;
    // The user picks another song instead.
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    f.wait_until("queued C", || !f.soloist.can_queue(OTHER))
        .await;
    f.commands();
    f.engine.play_id(1).await.unwrap();
    f.until_playing(1).await;
    assert_eq!(f.commands(), ["skip_next".to_owned(), format!("play {A}")]);
    f.wait_until("queue empty after play", || f.soloist.can_queue(OTHER))
        .await;
}

#[tokio::test]
async fn a_repeated_song_can_follow_itself() {
    const OTHER: &str = "spotify:track:other";
    let f = Fixture::new(&[A], None, 6).await;
    f.engine.player.lock().await.repeat = true;
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    f.wait_until("queued repeat A", || !f.soloist.can_queue(OTHER))
        .await;
    f.commands();
    f.end.send(LENGTH - 6_000).unwrap();
    let started = Instant::now();
    loop {
        let state = f.engine.playback().await;
        if state.playing
            && state.entry.as_ref().map(|entry| entry.id) == Some(1)
            && state.position_ms < 2000
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "repeated song did not restart; at {}",
            state.position_ms
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(f.commands().is_empty());
}

#[tokio::test]
async fn music_that_is_not_from_spotify_does_not_overlap() {
    let f = Fixture::new(&[A, "mpd:local.flac"], None, 6).await;
    f.go_to(LENGTH - 15_000).await;
    assert_eq!(f.engine.ending().await.unwrap().next, None);
    f.engine.player.lock().await.single = Mode::On;
    assert_eq!(f.engine.ending().await.unwrap().next, None);
    f.engine.player.lock().await.phase = Phase::Paused;
    assert_eq!(f.engine.ending().await, None);
}

#[tokio::test]
async fn a_failed_setting_waits_before_it_is_tried_again() {
    // Tests have no connection to Spotify.
    let f = Fixture::new(&[A, B], Some(6), 0).await;
    f.commands();
    f.go_to(LENGTH - 15_000).await;
    f.engine.prepare_crossfade().await;
    assert!(f.engine.crossfade.waiting());
    assert_eq!(f.engine.crossfade.account(), None);
    f.end.send(LENGTH).unwrap();
    f.until_playing(2).await;
    assert_eq!(f.commands(), [format!("play {B}")]);
}
