use super::*;
use crate::playback::{AudioEvent, AudioUpdate};

type Received = mpsc::UnboundedReceiver<AudioUpdate>;

impl SoloistPlayer {
    /// A process that does nothing, and a connection that replies with `answer`.
    pub(in crate::audio) fn fake(
        answer: impl Fn(&Value) -> Result<()> + Send + 'static,
    ) -> (Self, Received) {
        let state = SharedState::default();
        state.send_modify(|state| {
            state.logged_in = true;
            state.configured = true;
            state.active = true;
            state.volume = Some(100);
        });
        let (requests, mut receiver) = mpsc::channel::<ws::Request>(8);
        let connection = async move {
            while let Some((command, done)) = receiver.recv().await {
                let _ = done.send(answer(&command));
            }
        };
        // It does not end by itself when it is asked to.
        let child = Command::new("sh")
            .args(["-c", "trap '' TERM; exec sleep 60"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (updates, received) = mpsc::unbounded_channel();
        let shutdown = supervise(child, connection, Arc::clone(&state), updates);
        let player = Self {
            requests,
            state,
            shutdown,
        };
        (player, received)
    }

    /// It starts songs, but refuses to control them.
    pub(crate) fn stubborn() -> Self {
        let answer = |command: &Value| {
            ensure!(command["uri"].is_string(), "control rejected");
            Ok(())
        };
        Self::fake(answer).0
    }

    pub(in crate::audio) fn assert_shutdown(&self) {
        assert!(self.shutdown.is_closed());
        assert!(self.is_closed());
    }
}

#[tokio::test]
async fn the_player_hears_about_a_crash_but_not_about_a_shutdown() {
    for crash in [true, false] {
        let (player, mut updates) = SoloistPlayer::fake(|_| Ok(()));
        player.load("spotify:track:a", 43, 0, 100).await.unwrap();
        let state = Arc::clone(&player.state);
        if crash {
            // The connection ends with its requests.
            let SoloistPlayer {
                requests, shutdown, ..
            } = player;
            drop(requests);
            shutdown.closed().await;
        } else {
            player.shutdown().await;
            player.assert_shutdown();
        }
        assert!(state.borrow().closed);
        let update = updates.recv().await;
        assert_eq!(crash, matches!(update, Some((43, AudioEvent::Error(_)))));
    }
}

#[tokio::test]
async fn a_refused_pause_is_not_remembered() {
    let player = SoloistPlayer::stubborn();
    player.load("spotify:track:one", 1, 0, 100).await.unwrap();
    for before in [false, true] {
        player
            .state
            .send_modify(|state| state.manual_pause = before);
        assert!(player.set_paused(!before).await.is_err());
        assert_eq!(player.state.borrow().manual_pause, before);
    }
    player.shutdown().await;
}

#[tokio::test]
async fn commands_have_the_names_that_soloist_knows() {
    let (sent, mut commands) = mpsc::unbounded_channel();
    let (player, _updates) = SoloistPlayer::fake(move |command| Ok(sent.send(command.clone())?));
    player.set_paused(true).await.unwrap();
    player.set_paused(false).await.unwrap();
    let mut next = || commands.try_recv().unwrap();
    assert_eq!(next(), json!({"type": "command", "command": "pause"}));
    assert_eq!(next(), json!({"type": "command", "command": "play"}));
    player.shutdown().await;
}

#[tokio::test]
async fn a_song_that_was_queued_early_does_not_play_twice() {
    let (sent, mut commands) = mpsc::unbounded_channel();
    let name = |command: &Value| command["command"].as_str().unwrap().to_owned();
    let (player, _updates) = SoloistPlayer::fake(move |command| Ok(sent.send(name(command))?));
    let (a, b, c) = ("spotify:track:a", "spotify:track:b", "spotify:track:c");
    let song = |uri| {
        json!({
            "type": "playback_state", "status": "playing", "item": {"uri": uri},
            "position": {"position_ms": 0, "speed": 1.0}
        })
    };
    let receive = |uri| {
        player
            .state
            .send_modify(|state| drop(state.receive(&song(uri))))
    };
    let mut sent = || std::iter::from_fn(|| commands.try_recv().ok()).collect::<Vec<_>>();

    player.load(a, 1, 0, 100).await.unwrap();
    player.queue_next(1, b).await.unwrap();
    assert_eq!(sent(), ["play"], "it does not play yet");
    receive(a);
    for (request, uri) in [(9, b), (1, a), (1, b), (1, b)] {
        player.queue_next(request, uri).await.unwrap();
    }
    assert_eq!(sent(), ["add_to_queue"]);

    let queue = |waiting: Value| {
        let event = json!({"type": "queue_changed", "upcoming": waiting});
        player
            .state
            .send_modify(|state| drop(state.receive(&event)));
    };
    queue(json!([{"source": "queue"}, {"source": "autoplay"}]));

    // Soloist went on to it by itself.
    receive(b);
    let (loaded, ()) = tokio::join!(player.load(b, 2, 0, 100), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        receive(b);
    });
    loaded.unwrap();
    assert_eq!(sent(), ["get_state"]);

    player.queue_next(2, c).await.unwrap();
    assert!(sent().is_empty(), "something else waits already");
    queue(json!([{"source": "autoplay"}]));

    // The user chose another song before the end.
    player.queue_next(2, c).await.unwrap();
    player.load(a, 3, 0, 100).await.unwrap();
    assert_eq!(sent(), ["add_to_queue", "skip_next", "play"]);
    player.shutdown().await;
}
