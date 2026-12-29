use super::*;
use crate::playback::{AudioEvent, Backend};

fn loading_since(since: Instant) -> Phase {
    Phase::Loading {
        since,
        resumed: false,
    }
}

fn requested(backend: Backend, request: u64) -> Source {
    let request = Some(request);
    Source::Rspc { backend, request }
}

impl Engine {
    async fn finished(&self) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.finish_queue().await;
        if let Err(error) = &result {
            self.fail(format!("{error:#}")).await;
        }
        result
    }
    async fn spotify_event(&self, epoch: u64, event: AudioEvent) -> Result<()> {
        self.audio_event(Backend::Spotify, epoch, event).await
    }
}

async fn fixture() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(dir.path().join("q.json"), mpsc::unbounded_channel().0)
        .await
        .unwrap();
    (dir, engine)
}

async fn real_engine(
    dir: &tempfile::TempDir,
    uris: [&str; 2],
) -> (Arc<Engine>, mpsc::UnboundedReceiver<AudioUpdate>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let engine = Engine::offline(dir.path().join("q.json"), tx)
        .await
        .unwrap();
    let tracks = uris
        .into_iter()
        .map(|uri| crate::model::TrackInfo {
            uri: Some(uri.into()),
            name: uri.into(),
            duration_ms: 120_000,
            ..Default::default()
        })
        .collect();
    engine
        .edit_queue(|queue| queue.add(tracks, 0))
        .await
        .unwrap();
    (engine, rx)
}

#[tokio::test]
async fn queued_play_ids_survive_an_earlier_queue_reorder() {
    let (_dir, engine) = fixture().await;
    engine.play_id(2).await.unwrap();
    engine
        .edit_queue(|queue| queue.move_range(0, 1, "2"))
        .await
        .unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 2);
}

#[tokio::test]
async fn stale_end_event_ignored_after_new_play() {
    let (_dir, engine) = fixture().await;
    engine.play_id(1).await.unwrap();
    {
        let mut p = engine.player.lock().await;
        p.source = requested(Backend::Spotify, 8);
    }
    engine
        .spotify_event(7, AudioEvent::Ended { request: 7 })
        .await
        .unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 1);
}

#[tokio::test]
async fn failed_queue_save_retries_automatically() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocked");
    let engine = Engine::demo(blocker.clone(), mpsc::unbounded_channel().0)
        .await
        .unwrap();
    std::fs::create_dir(&blocker).unwrap();
    engine.mark_dirty();
    assert!(engine.flush().await.is_err());
    std::fs::remove_dir(&blocker).unwrap();
    engine.flush().await.unwrap();
    assert!(blocker.is_file());
}

#[tokio::test]
async fn playback_failure_stops_without_skip() {
    let (_dir, engine) = fixture().await;
    engine.play_id(1).await.unwrap();
    {
        let mut p = engine.player.lock().await;
        p.source = requested(Backend::Spotify, 1);
    }
    engine
        .spotify_event(1, AudioEvent::Error("refused audio".into()))
        .await
        .unwrap();
    let state = engine.playback().await;
    assert!(state.stopped);
    assert_eq!(state.entry.unwrap().id, 1);
    assert!(state.error.contains("refused audio"));
}

async fn shuffle_option(engine: &Engine, name: &str, value: &str) {
    super::super::protocol::execute(engine, &[name.into(), value.into()])
        .await
        .unwrap();
}

#[tokio::test]
async fn playlist_event_only_when_a_track_is_consumed() {
    let (_dir, engine) = fixture().await;
    engine.play_id(1).await.unwrap();
    let mut events = engine.events.subscribe();
    let initial = events.borrow_and_update().clone();

    engine.skip(Direction::Next).await.unwrap();
    let advanced = events.borrow_and_update().clone();
    assert_ne!(
        initial.get(&Subsystem::Player),
        advanced.get(&Subsystem::Player)
    );
    assert_eq!(
        initial.get(&Subsystem::Playlist),
        advanced.get(&Subsystem::Playlist)
    );
    assert_eq!(
        initial.get(&Subsystem::Options),
        advanced.get(&Subsystem::Options)
    );

    shuffle_option(&engine, "consume", "oneshot").await;
    let consuming = events.borrow_and_update().clone();
    engine.skip(Direction::Next).await.unwrap();
    let consumed = events.borrow_and_update().clone();
    assert_ne!(
        consuming.get(&Subsystem::Playlist),
        consumed.get(&Subsystem::Playlist)
    );
    assert_ne!(
        consuming.get(&Subsystem::Options),
        consumed.get(&Subsystem::Options)
    );
    assert_eq!(engine.player.lock().await.queue.entries.len(), 2);
}

#[tokio::test]
async fn status_predicts_the_next_shuffled_song() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    engine.play_id(3).await.unwrap();
    let status = super::super::protocol::execute(&engine, &["status".into()])
        .await
        .unwrap();
    let next = String::from_utf8(status)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("nextsongid: "))
        .expect("an unplayed track remains")
        .parse::<u32>()
        .unwrap();
    engine.finished().await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, next);
}

async fn shuffle_pending(engine: &Engine) -> Vec<u32> {
    engine.player.lock().await.pending_ids.clone()
}

fn shuffle_ids(ids: &[u32]) -> std::collections::HashSet<u32> {
    ids.iter().copied().collect()
}

#[tokio::test]
async fn shuffle_finishes_every_entry_before_stopping() {
    for natural in [false, true] {
        let (_dir, engine) = fixture().await;
        shuffle_option(&engine, "random", "1").await;
        engine.play_id(1).await.unwrap();
        engine.player.lock().await.pending_ids = vec![3, 2];
        engine.skip(Direction::Next).await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, 3);
        for _ in 0..3 {
            engine.sync_pending().await;
            assert_eq!(shuffle_pending(&engine).await, [2]);
        }
        if natural {
            engine.finished().await.unwrap();
        } else {
            engine.skip(Direction::Next).await.unwrap();
        }
        assert_eq!(engine.playback().await.entry.unwrap().id, 2);
        assert!(shuffle_pending(&engine).await.is_empty());
        if natural {
            engine.finished().await.unwrap();
        } else {
            engine.skip(Direction::Next).await.unwrap();
        }
        assert!(engine.playback().await.stopped);
        assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
    }
}

#[tokio::test]
async fn shuffle_repeat_starts_new_cycle() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    shuffle_option(&engine, "repeat", "1").await;
    engine.play_id(1).await.unwrap();
    engine.player.lock().await.pending_ids = vec![3, 2];
    engine.finished().await.unwrap();
    assert_eq!(shuffle_pending(&engine).await, [2]);
    engine.finished().await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 2);
    let preview = shuffle_pending(&engine).await;
    assert_eq!(preview.len(), 3);
    assert_eq!(shuffle_ids(&preview), shuffle_ids(&[1, 2, 3]));
    engine.sync_pending().await;
    assert_eq!(shuffle_pending(&engine).await, preview);
    for expected in preview {
        engine.finished().await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, expected);
    }
    assert_eq!(shuffle_pending(&engine).await.len(), 3);
    shuffle_option(&engine, "repeat", "0").await;
    assert!(shuffle_pending(&engine).await.is_empty());
    engine.finished().await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn shuffle_edits_preserve_order_and_add_ids() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    let track = engine.playback().await.entry.unwrap().track;
    let added = engine
        .edit_queue(|queue| queue.add(vec![track.clone(), track], 0))
        .await
        .unwrap();
    let pending = shuffle_pending(&engine).await;
    assert_eq!(pending[0], 2);
    assert_eq!(shuffle_ids(&pending[1..]), shuffle_ids(&added));
    engine
        .edit_queue(|queue| queue.move_range(0, 2, "3"))
        .await
        .unwrap();
    assert_eq!(shuffle_pending(&engine).await, pending);
    engine
        .edit_queue(|queue| {
            for id in [1, 2] {
                let index = queue.index(id)?;
                queue.delete(index, index + 1)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(shuffle_pending(&engine).await, pending[1..]);
    for expected in &pending[1..] {
        engine.queue_changed().await;
        engine.finished().await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, *expected);
    }
    engine.finished().await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn deleting_the_current_song_keeps_the_shuffle() {
    for paused in [false, true] {
        let (_dir, engine) = fixture().await;
        let track = engine.player.lock().await.queue.entries[0].track.clone();
        engine
            .edit_queue(|queue| queue.add(vec![track], 3))
            .await
            .unwrap();
        shuffle_option(&engine, "random", "1").await;
        engine.play_id(1).await.unwrap();
        engine.play_id(3).await.unwrap();
        if paused {
            engine.pause(Some(true)).await.unwrap();
        }
        engine.edit_queue(|queue| queue.delete(2, 3)).await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, 4);
        assert_eq!(engine.playback().await.playing, !paused);
        assert_eq!(shuffle_pending(&engine).await, [2]);
        if paused {
            engine.pause(Some(false)).await.unwrap();
            assert_eq!(shuffle_pending(&engine).await, [2]);
        }
        engine.finished().await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, 2);
        engine.finished().await.unwrap();
        assert!(engine.playback().await.stopped);
    }
}

#[tokio::test]
async fn explicit_selections_keep_the_shuffle() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    engine.play(2).await.unwrap();
    assert_eq!(
        shuffle_ids(&shuffle_pending(&engine).await),
        shuffle_ids(&[1, 2])
    );
    engine.play_id(1).await.unwrap();
    assert_eq!(shuffle_pending(&engine).await, [2]);
    engine.play_id(3).await.unwrap();
    assert_eq!(shuffle_pending(&engine).await, [2]);
    engine.seek_id(2, 12.0).await.unwrap();
    assert!(shuffle_pending(&engine).await.is_empty());
    engine.seek_position(1, 15.0).await.unwrap();
    engine.pause(Some(true)).await.unwrap();
    engine.pause(Some(false)).await.unwrap();
    assert!(shuffle_pending(&engine).await.is_empty());
    engine.skip(Direction::Next).await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn shuffle_resets_when_disabled_or_stopped() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    for (name, value) in [
        ("repeat", "1"),
        ("consume", "1"),
        ("consume", "0"),
        ("random", "1"),
    ] {
        shuffle_option(&engine, name, value).await;
        assert_eq!(shuffle_pending(&engine).await, [2]);
    }
    shuffle_option(&engine, "single", "1").await;
    assert_eq!(shuffle_pending(&engine).await, [3]);
    engine.finished().await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 3);
    shuffle_option(&engine, "single", "0").await;
    assert_eq!(shuffle_pending(&engine).await, [2]);
    shuffle_option(&engine, "repeat", "0").await;
    shuffle_option(&engine, "random", "0").await;
    assert!(shuffle_pending(&engine).await.is_empty());
    shuffle_option(&engine, "random", "1").await;
    assert_eq!(
        shuffle_ids(&shuffle_pending(&engine).await),
        shuffle_ids(&[1, 2])
    );
    engine.play_id(1).await.unwrap();
    shuffle_option(&engine, "random", "0").await;
    assert_eq!(shuffle_pending(&engine).await, [2, 3]);
    engine.skip(Direction::Next).await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 2);
    shuffle_option(&engine, "random", "1").await;
    engine.stop().await;
    assert!(shuffle_pending(&engine).await.is_empty());
    engine.pause(Some(false)).await.unwrap();
    assert_eq!(
        shuffle_ids(&shuffle_pending(&engine).await),
        shuffle_ids(&[1, 3])
    );
}

#[tokio::test]
async fn shuffle_consume_drops_finished_ids() {
    for repeat in [false, true] {
        for consume in ["1", "oneshot"] {
            let (_dir, engine) = fixture().await;
            shuffle_option(&engine, "random", "1").await;
            shuffle_option(&engine, "repeat", if repeat { "1" } else { "0" }).await;
            shuffle_option(&engine, "consume", consume).await;
            engine.play_id(1).await.unwrap();
            engine.player.lock().await.pending_ids = vec![3, 2];
            engine.skip(Direction::Next).await.unwrap();
            assert_eq!(shuffle_pending(&engine).await, [2]);
            {
                let p = engine.player.lock().await;
                assert!(p.queue.index(1).is_err());
                assert_eq!(p.queue.consume, (consume == "1").into());
            }
            engine.finished().await.unwrap();
            assert_eq!(engine.playback().await.entry.unwrap().id, 2);
            if repeat && consume == "oneshot" {
                let preview = shuffle_pending(&engine).await;
                assert_eq!(preview.len(), 2);
                assert_eq!(shuffle_ids(&preview), shuffle_ids(&[2, 3]));
                for expected in preview {
                    engine.finished().await.unwrap();
                    assert_eq!(engine.playback().await.entry.unwrap().id, expected);
                }
            } else {
                assert!(shuffle_pending(&engine).await.is_empty());
                engine.finished().await.unwrap();
                assert!(engine.playback().await.stopped);
                assert_eq!(
                    engine.player.lock().await.queue.entries.len(),
                    if consume == "1" { 0 } else { 2 }
                );
            }
        }
    }
}

#[tokio::test]
async fn delete_last_track_stops_without_repeat() {
    for paused in [false, true] {
        let (_dir, engine) = fixture().await;
        engine.play_id(3).await.unwrap();
        if paused {
            engine.pause(Some(true)).await.unwrap();
        }
        engine.edit_queue(|queue| queue.delete(2, 3)).await.unwrap();
        let state = engine.playback().await;
        assert!(state.stopped);
        assert!(state.entry.is_none());
        assert_eq!(engine.player.lock().await.queue.entries.len(), 2);

        let (_dir, engine) = fixture().await;
        shuffle_option(&engine, "repeat", "1").await;
        engine.play_id(3).await.unwrap();
        if paused {
            engine.pause(Some(true)).await.unwrap();
        }
        engine.edit_queue(|queue| queue.delete(2, 3)).await.unwrap();
        let state = engine.playback().await;
        assert_eq!(state.entry.unwrap().id, 1);
        assert_eq!((state.stopped, state.playing), (false, !paused));
    }
}

#[tokio::test]
async fn deleting_the_last_row_continues_the_shuffle() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    engine.edit_queue(|queue| queue.delete(2, 3)).await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 2);
    engine.edit_queue(|queue| queue.delete(1, 2)).await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn previous_follows_the_shuffled_play_order() {
    let (_dir, engine) = fixture().await;
    let track = engine.player.lock().await.queue.entries[0].track.clone();
    engine
        .edit_queue(|queue| queue.add(vec![track; 7], 3))
        .await
        .unwrap();
    shuffle_option(&engine, "random", "1").await;
    engine.play_id(5).await.unwrap();
    let mut order = vec![5];
    for _ in 0..6 {
        engine.skip(Direction::Next).await.unwrap();
        order.push(engine.playback().await.entry.unwrap().id);
    }
    for expected in order.iter().rev().skip(1) {
        engine.skip(Direction::Previous).await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, *expected);
    }
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 5);
    for expected in &order[1..] {
        engine.skip(Direction::Next).await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, *expected);
    }
    let mut all = shuffle_ids(&order);
    all.extend(shuffle_pending(&engine).await);
    assert_eq!(all.len(), 10);
    assert_eq!(shuffle_pending(&engine).await.len(), 3);
}

#[tokio::test]
async fn previous_skips_deleted_songs_when_shuffled() {
    let (_dir, engine) = fixture().await;
    shuffle_option(&engine, "random", "1").await;
    for id in [1, 2, 3] {
        engine.play_id(id).await.unwrap();
    }
    engine.edit_queue(|queue| queue.delete(1, 2)).await.unwrap();
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 1);

    shuffle_option(&engine, "repeat", "1").await;
    let mut order = vec![1];
    for _ in 0..5 {
        engine.skip(Direction::Next).await.unwrap();
        order.push(engine.playback().await.entry.unwrap().id);
    }
    order.dedup();
    for expected in order.iter().rev().skip(1) {
        engine.skip(Direction::Previous).await.unwrap();
        assert_eq!(engine.playback().await.entry.unwrap().id, *expected);
    }
}

#[tokio::test]
async fn slow_player_start_does_not_fail_playback() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["spotify:track:one", "mpd:two.flac"]).await;
    let waited = async |seconds| {
        {
            let mut p = engine.player.lock().await;
            p.queue.current = Some(1);
            p.phase = loading_since(Instant::now() - Duration::from_secs(seconds));
        }
        engine.tick().await.unwrap();
        engine.playback().await
    };
    let state = waited(25).await;
    assert!(!state.stopped && state.error.is_empty());
    let state = waited(31).await;
    assert!(state.stopped && state.error.contains("30 seconds"));
}

#[tokio::test]
async fn a_selection_is_saved_even_if_its_player_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) =
        real_engine(&dir, ["mpd:/nonexistent-a.flac", "mpd:/nonexistent-b.flac"]).await;
    assert!(engine.play_id(2).await.is_err());
    assert!(engine.playback().await.stopped);
    engine.flush().await.unwrap();
    assert_eq!(
        Queue::load(&engine.saved.queue_path).unwrap().current,
        Some(2)
    );
}

#[tokio::test]
async fn pausing_while_stopped_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["mpd:one.flac", "mpd:two.flac"]).await;
    engine.pause(Some(true)).await.unwrap();
    let state = engine.playback().await;
    assert!(state.stopped && state.error.is_empty());
}

#[tokio::test]
async fn next_starts_first_track_from_stopped() {
    let (_dir, engine) = fixture().await;
    engine.skip(Direction::Next).await.unwrap();
    assert_eq!(engine.playback().await.entry.unwrap().id, 1);
    engine.clear_queue().await;
    engine.skip(Direction::Next).await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test(flavor = "multi_thread")]
async fn editing_a_stopped_endless_queue_starts_nothing() {
    let (_dir, engine) = fixture().await;
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(gx::keep_queue_filled(Arc::clone(&engine)));
    tasks.spawn(gx::keep_map_current(Arc::clone(&engine)));
    engine.play(0).await.unwrap();
    engine.stop().await;
    gx::Session::new(&engine).set_endless(true).await;
    let longer_than = async |count: usize| {
        for _ in 0..6000 {
            let queue = &engine.player.lock().await.queue;
            if queue.entries.len() > count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("GX added no songs");
    };
    longer_than(3).await;
    let kept = engine
        .edit_queue(|queue| {
            let end = queue.entries.len();
            queue.delete(0, end - 1)?;
            Ok(1)
        })
        .await
        .unwrap();
    longer_than(kept).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn playback_settings_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.json");
    let new = || Engine::demo(path.clone(), mpsc::unbounded_channel().0);
    let engine = new().await.unwrap();
    shuffle_option(&engine, "repeat", "1").await;
    shuffle_option(&engine, "random", "1").await;
    shuffle_option(&engine, "single", "oneshot").await;
    engine.volume(Change::To(30)).await;
    engine.flush().await.unwrap();
    let engine = new().await.unwrap();
    {
        let p = engine.player.lock().await;
        assert_eq!((p.repeat, p.random, p.single), (true, true, Mode::Oneshot));
    }
    assert_eq!(engine.playback().await.volume, 30);
    assert_eq!(engine.player.lock().await.options().volume, Some(30));
}

#[tokio::test]
async fn crossfade_override_clamps_and_updates_status() {
    let (_dir, engine) = fixture().await;
    engine.set_crossfade(99);
    assert_eq!(engine.crossfade(), Some(crate::config::MAX_CROSSFADE));
    engine.set_crossfade(5);
    assert_eq!(engine.crossfade(), Some(5));
}

#[tokio::test]
async fn reload_auth_stops_spotify_but_preserves_local_playback() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let engine = Engine::offline(dir.path().join("q.json"), tx)
        .await
        .unwrap();
    let mut track = crate::spotify::demo::tracks().remove(0);
    track.uri = Some("spotify:track:abc".into());
    engine.edit_queue(|q| q.add(vec![track], 0)).await.unwrap();
    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(1);
        p.phase = Phase::Playing;
        p.source = requested(Backend::Spotify, 1);
    }
    engine.reload_auth().await;
    assert!(
        engine.playback().await.stopped,
        "reload_auth must stop active Spotify playback"
    );

    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(1);
        p.phase = Phase::Playing;
        p.source = requested(Backend::Mpd, 2);
    }
    engine.reload_auth().await;
    assert!(
        engine.playback().await.playing,
        "reload_auth must not interrupt local playback"
    );
}

#[tokio::test]
async fn stale_error_epoch_does_not_interrupt_current_track() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let engine = Engine::offline(dir.path().join("q.json"), tx)
        .await
        .unwrap();
    let track = crate::spotify::demo::tracks().remove(0);
    engine.edit_queue(|q| q.add(vec![track], 0)).await.unwrap();
    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(1);
        p.phase = Phase::Playing;
        p.source = requested(Backend::Mpd, 2);
    }

    // Error from superseded request 1 must be ignored.
    engine
        .audio_event(Backend::Mpd, 1, AudioEvent::Error("old stream died".into()))
        .await
        .unwrap();
    let pb = engine.playback().await;
    assert!(pb.playing, "stale error must not stop active track");
    assert!(pb.error.is_empty(), "stale error must not overwrite error");

    // Error matching active request 2 must stop playback and record the error.
    engine
        .audio_event(Backend::Mpd, 2, AudioEvent::Error("file vanished".into()))
        .await
        .unwrap();
    let pb = engine.playback().await;
    assert!(pb.stopped);
    assert!(pb.error.contains("file vanished"));
}

#[tokio::test]
async fn volume_set_before_first_play_applies_to_lazy_audio_engine() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let engine = Engine::offline(dir.path().join("q.json"), tx)
        .await
        .unwrap();
    engine.volume(Change::To(25)).await;
    let vol = engine.playback().await.volume;
    assert_eq!(vol, 25);
    let audio = engine.audio(vol).unwrap();
    assert_eq!(
        audio.volume(),
        25,
        "lazily opened AudioEngine must inherit live player volume, not stale saved options"
    );
}

#[tokio::test]
async fn failed_local_start_records_error_and_leaves_stopped_not_loading() {
    let dir = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    let engine = Engine::offline(dir.path().join("q.json"), tx)
        .await
        .unwrap();
    let mut track = crate::spotify::demo::tracks().remove(0);
    track.uri = Some(format!("mpd:{}", dir.path().join("missing.wav").display()));
    engine.edit_queue(|q| q.add(vec![track], 0)).await.unwrap();
    let err = engine.play(0).await.unwrap_err();
    assert!(err.to_string().contains("not found"));
    let pb = engine.playback().await;
    assert!(pb.stopped, "failed start must transition to Stopped");
    assert!(!pb.error.is_empty());
}

#[tokio::test]
async fn crossfade_checks_the_actual_next_track_and_backend() {
    use crate::config::SpotifyBackend;
    let dir = tempfile::tempdir().unwrap();
    let (engine, _rx) = real_engine(&dir, ["mpd:local.flac", "spotify:track:next"]).await;
    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(p.queue.entries[0].id);
        p.phase = Phase::Playing;
        p.source = requested(Backend::Mpd, 1);
        p.set_position(118_500);
    }
    engine.catalog.settings.lock().player.backend = SpotifyBackend::Soloist;
    assert!(!engine.crossfade_due(2).await);
    engine.catalog.settings.lock().player.backend = SpotifyBackend::Librespot;
    assert!(engine.crossfade_due(2).await);
    engine.catalog.settings.lock().player.backend = SpotifyBackend::Soloist;
    {
        let mut p = engine.player.lock().await;
        p.single = Mode::On;
        p.repeat = true;
    }
    assert!(
        engine.crossfade_due(2).await,
        "single repeat targets the local song"
    );
    engine.player.lock().await.repeat = false;
    assert!(
        !engine.crossfade_due(2).await,
        "single without repeat stops at EOF"
    );
}

#[tokio::test]
async fn pause_during_startup_suspends_timeout_and_survives_delayed_playing() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["spotify:track:one", "mpd:two.flac"]).await;
    let state = |playing| AudioEvent::State {
        request: 1,
        position: 500,
        playing,
    };
    for confirmed_pause in [true, false] {
        {
            let mut p = engine.player.lock().await;
            p.queue.current = Some(1);
            p.phase = loading_since(Instant::now() - START_TIMEOUT - Duration::from_secs(1));
            p.source = requested(Backend::Spotify, 1);
        }
        engine.pause(None).await.unwrap();
        engine.tick().await.unwrap();
        let paused = engine.playback().await;
        assert!(!paused.playing && !paused.stopped && paused.error.is_empty());
        if confirmed_pause {
            engine.spotify_event(1, state(false)).await.unwrap();
            assert_eq!(engine.player.lock().await.phase, Phase::Paused);
        }
        engine.spotify_event(1, state(true)).await.unwrap();
        assert_eq!(engine.player.lock().await.phase, Phase::Paused);
        engine.pause(None).await.unwrap();
        assert_eq!(engine.player.lock().await.phase, Phase::Playing);
    }
}

#[tokio::test]
async fn resume_before_startup_confirmation_restarts_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["spotify:track:one", "mpd:two.flac"]).await;
    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(1);
        p.phase = loading_since(Instant::now() - START_TIMEOUT - Duration::from_secs(1));
        p.source = requested(Backend::Spotify, 1);
    }
    engine.pause(Some(true)).await.unwrap();
    engine.pause(Some(false)).await.unwrap();
    engine.tick().await.unwrap();
    assert!(engine.player.lock().await.is_loading());
    engine
        .spotify_event(
            1,
            AudioEvent::State {
                request: 1,
                position: 0,
                playing: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(engine.player.lock().await.phase, Phase::Paused);
}

#[tokio::test]
async fn soloist_rejections_do_not_commit_pause_resume_or_volume() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["spotify:track:one", "mpd:two.flac"]).await;
    let audio = engine.audio(100).unwrap();
    audio.install_test_soloist();
    audio
        .play_spotify_soloist(&Default::default(), "spotify:track:one", 1, 0)
        .await
        .unwrap();
    {
        let mut p = engine.player.lock().await;
        p.queue.current = Some(1);
        p.source = requested(Backend::Spotify, 1);
        p.phase = Phase::Playing;
    }
    assert!(engine.pause(Some(true)).await.is_err());
    assert!(engine.playback().await.playing);
    engine.player.lock().await.phase = Phase::Paused;
    assert!(engine.pause(Some(false)).await.is_err());
    assert!(!engine.playback().await.playing);
    engine.clear_error().await;
    engine.volume(Change::To(10)).await;
    assert_eq!(engine.playback().await.volume, 100);
    assert_eq!(audio.volume(), 100);
    assert!(engine.playback().await.error.contains("control rejected"));
    engine.shutdown_audio().await;
}

#[tokio::test]
async fn connect_takeover_releases_backend_and_ignores_late_progress() {
    let dir = tempfile::tempdir().unwrap();
    let (engine, _updates) = real_engine(&dir, ["spotify:track:one", "mpd:two.flac"]).await;
    let audio = engine.audio(100).unwrap();
    let player = audio.install_test_soloist();
    engine.catalog.settings.lock().player.backend = crate::config::SpotifyBackend::Soloist;
    engine.play(0).await.unwrap();
    let request = engine.player.lock().await.request().unwrap();
    engine
        .spotify_event(request, player.simulate_takeover())
        .await
        .unwrap();
    assert_eq!(engine.player.lock().await.backend(), None);
    engine
        .spotify_event(
            request,
            AudioEvent::Position {
                request,
                position: 30_000,
            },
        )
        .await
        .unwrap();
    let playback = engine.playback().await;
    assert!(!playback.playing && !playback.stopped);
    assert_eq!(playback.position_ms, 1234);
    assert!(playback.error.is_empty());
    engine.shutdown_audio().await;
}
