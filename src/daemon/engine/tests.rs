use super::{player::Source, *};
use crate::playback::AudioEvent;
use std::time::Instant;
use tokio::sync::mpsc;

fn loading_for(seconds: u64) -> Phase {
    let since = Instant::now() - Duration::from_secs(seconds);
    let resumed = false;
    Phase::Loading { since, resumed }
}

pub struct Playback {
    pub entry: Option<crate::daemon::queue::Entry>,
    pub position_ms: u64,
    pub playing: bool,
    pub stopped: bool,
    pub error: String,
}

impl Engine {
    async fn finished(&self) -> Result<()> {
        let _control = self.control.lock().await;
        self.finish_song(0).await
    }
    /// As if a player had been told to play the first song.
    async fn assume(&self, phase: Phase, backend: Backend, request: u64) {
        let mut player = self.player.lock().await;
        player.queue.current = Some(1);
        player.phase = phase;
        player.source = Some(Source { backend, request });
    }
    async fn current(&self) -> u32 {
        self.playback().await.entry.unwrap().id
    }
    async fn delete(&self, songs: std::ops::Range<usize>) {
        let edit = self.edit_queue(|queue| queue.delete(songs));
        edit.await.unwrap();
    }
    async fn next(&self) {
        self.skip(Direction::Next).await.unwrap();
    }
    pub async fn playback(&self) -> Playback {
        let player = self.player.lock().await;
        Playback {
            entry: player.queue.entry().cloned(),
            position_ms: player.position(),
            playing: player.phase.is_playing(),
            stopped: player.phase == Phase::Stopped,
            error: player.error.clone(),
        }
    }
}

async fn fixture() -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::demo(dir.path().join("q.json"), mpsc::unbounded_channel().0)
        .await
        .unwrap();
    (dir, engine)
}

async fn real_engine(uris: [&str; 2]) -> (tempfile::TempDir, Arc<Engine>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("q.json");
    let engine = Engine::offline(path, mpsc::unbounded_channel().0).await;
    let engine = engine.unwrap();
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
    (dir, engine)
}

#[tokio::test]
async fn queued_play_ids_survive_an_earlier_queue_reorder() {
    let (_dir, engine) = fixture().await;
    engine.play_id(2).await.unwrap();
    engine
        .edit_queue(|queue| queue.move_range(0..1, 2))
        .await
        .unwrap();
    assert_eq!(engine.current().await, 2);
}

#[tokio::test]
async fn stale_end_event_ignored_after_new_play() {
    let (_dir, engine) = fixture().await;
    engine.assume(Phase::Playing, Backend::Spotify, 8).await;
    engine.audio_event(7, AudioEvent::Ended).await;
    assert_eq!(engine.current().await, 1);
}

#[tokio::test]
async fn failed_queue_save_retries_automatically() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocked");
    let engine = Engine::demo(blocker.clone(), mpsc::unbounded_channel().0)
        .await
        .unwrap();
    std::fs::create_dir(&blocker).unwrap();
    assert!(engine.flush().await.is_err());
    std::fs::remove_dir(&blocker).unwrap();
    engine.flush().await.unwrap();
    assert!(blocker.is_file());
}

async fn set(engine: &Arc<Engine>, name: &str, value: &str) {
    let command = format!("{name} {value}");
    super::super::protocol::execute(engine, &command)
        .await
        .unwrap();
}

#[tokio::test]
async fn playlist_event_only_when_a_track_is_consumed() {
    let (_dir, engine) = fixture().await;
    engine.play_id(1).await.unwrap();
    let changed = async |last: &HashMap<_, _>| {
        engine.next().await;
        let new = engine.events.borrow().clone();
        let parts = [Subsystem::Player, Subsystem::Playlist, Subsystem::Options];
        parts.map(|part| last.get(&part) != new.get(&part))
    };
    let counts = || engine.events.borrow().clone();
    assert_eq!(changed(&counts()).await, [true, false, false]);
    set(&engine, "consume", "oneshot").await;
    assert_eq!(changed(&counts()).await, [true, true, true]);
    assert_eq!(engine.player.lock().await.queue.entries.len(), 2);
}

async fn upcoming(engine: &Engine) -> Vec<u32> {
    engine.player.lock().await.pending_ids.clone()
}

fn shuffle_ids(ids: &[u32]) -> std::collections::HashSet<u32> {
    ids.iter().copied().collect()
}

#[tokio::test]
async fn shuffle_finishes_every_entry_before_stopping() {
    for natural in [false, true] {
        let (_dir, engine) = fixture().await;
        set(&engine, "random", "1").await;
        engine.play_id(1).await.unwrap();
        engine.player.lock().await.pending_ids = vec![3, 2];
        let go_on = async || match natural {
            true => engine.finished().await.unwrap(),
            false => engine.next().await,
        };
        go_on().await;
        assert_eq!(engine.current().await, 3);
        for _ in 0..3 {
            engine.player.lock().await.plan();
            assert_eq!(upcoming(&engine).await, [2]);
        }
        go_on().await;
        assert_eq!(engine.current().await, 2);
        assert!(upcoming(&engine).await.is_empty());
        go_on().await;
        assert!(engine.playback().await.stopped);
        assert_eq!(engine.player.lock().await.queue.entries.len(), 3);
    }
}

#[tokio::test]
async fn shuffle_repeat_starts_new_cycle() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    set(&engine, "repeat", "1").await;
    engine.play_id(1).await.unwrap();
    engine.player.lock().await.pending_ids = vec![3, 2];
    engine.finished().await.unwrap();
    assert_eq!(upcoming(&engine).await, [2]);
    engine.finished().await.unwrap();
    assert_eq!(engine.current().await, 2);
    let preview = upcoming(&engine).await;
    assert_eq!(preview.len(), 3);
    assert_eq!(shuffle_ids(&preview), shuffle_ids(&[1, 2, 3]));
    engine.player.lock().await.plan();
    assert_eq!(upcoming(&engine).await, preview);
    for expected in preview {
        engine.finished().await.unwrap();
        assert_eq!(engine.current().await, expected);
    }
    assert_eq!(upcoming(&engine).await.len(), 3);
    set(&engine, "repeat", "0").await;
    assert!(upcoming(&engine).await.is_empty());
    engine.finished().await.unwrap();
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn shuffle_edits_preserve_order_and_add_ids() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    let track = engine.playback().await.entry.unwrap().track;
    let added = engine
        .edit_queue(|queue| queue.add(vec![track.clone(), track], 0))
        .await
        .unwrap();
    let pending = upcoming(&engine).await;
    assert_eq!(pending[0], 2);
    assert_eq!(shuffle_ids(&pending[1..]), shuffle_ids(&added));
    engine
        .edit_queue(|queue| queue.move_range(0..2, 3))
        .await
        .unwrap();
    assert_eq!(upcoming(&engine).await, pending);
    engine
        .edit_queue(|queue| {
            for id in [1, 2] {
                let index = queue.index(id)?;
                queue.delete(index..index + 1)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(upcoming(&engine).await, pending[1..]);
    for expected in &pending[1..] {
        engine.queue_changed().await;
        engine.finished().await.unwrap();
        assert_eq!(engine.current().await, *expected);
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
        set(&engine, "random", "1").await;
        engine.play_id(1).await.unwrap();
        engine.play_id(3).await.unwrap();
        if paused {
            engine.pause(Some(true)).await.unwrap();
        }
        engine.delete(2..3).await;
        assert_eq!(engine.current().await, 4);
        assert_eq!(engine.playback().await.playing, !paused);
        assert_eq!(upcoming(&engine).await, [2]);
        if paused {
            engine.pause(Some(false)).await.unwrap();
            assert_eq!(upcoming(&engine).await, [2]);
        }
        engine.finished().await.unwrap();
        assert_eq!(engine.current().await, 2);
        engine.finished().await.unwrap();
        assert!(engine.playback().await.stopped);
    }
}

#[tokio::test]
async fn explicit_selections_keep_the_shuffle() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    engine.play(2).await.unwrap();
    assert_eq!(shuffle_ids(&upcoming(&engine).await), shuffle_ids(&[1, 2]));
    engine.play_id(1).await.unwrap();
    assert_eq!(upcoming(&engine).await, [2]);
    engine.play_id(3).await.unwrap();
    assert_eq!(upcoming(&engine).await, [2]);
    engine.play_id(2).await.unwrap();
    assert!(upcoming(&engine).await.is_empty());
    engine.seek(Change::To(15.0)).await.unwrap();
    engine.pause(Some(true)).await.unwrap();
    engine.pause(Some(false)).await.unwrap();
    assert!(upcoming(&engine).await.is_empty());
    engine.next().await;
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn shuffle_resets_when_disabled_or_stopped() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    for (name, value) in [
        ("repeat", "1"),
        ("consume", "1"),
        ("consume", "0"),
        ("random", "1"),
    ] {
        set(&engine, name, value).await;
        assert_eq!(upcoming(&engine).await, [2]);
    }
    set(&engine, "single", "1").await;
    assert_eq!(upcoming(&engine).await, [3]);
    engine.finished().await.unwrap();
    assert_eq!(engine.current().await, 3);
    set(&engine, "single", "0").await;
    assert_eq!(upcoming(&engine).await, [2]);
    set(&engine, "repeat", "0").await;
    set(&engine, "random", "0").await;
    assert!(upcoming(&engine).await.is_empty());
    set(&engine, "random", "1").await;
    assert_eq!(shuffle_ids(&upcoming(&engine).await), shuffle_ids(&[1, 2]));
    engine.play_id(1).await.unwrap();
    set(&engine, "random", "0").await;
    assert_eq!(upcoming(&engine).await, [2, 3]);
    engine.next().await;
    assert_eq!(engine.current().await, 2);
    set(&engine, "random", "1").await;
    engine.stop().await;
    assert!(upcoming(&engine).await.is_empty());
    engine.pause(Some(false)).await.unwrap();
    assert_eq!(shuffle_ids(&upcoming(&engine).await), shuffle_ids(&[1, 3]));
}

#[tokio::test]
async fn shuffle_consume_drops_finished_ids() {
    for repeat in [false, true] {
        for consume in ["1", "oneshot"] {
            let (_dir, engine) = fixture().await;
            set(&engine, "random", "1").await;
            set(&engine, "repeat", if repeat { "1" } else { "0" }).await;
            set(&engine, "consume", consume).await;
            engine.play_id(1).await.unwrap();
            engine.player.lock().await.pending_ids = vec![3, 2];
            engine.next().await;
            assert_eq!(upcoming(&engine).await, [2]);
            {
                let p = engine.player.lock().await;
                assert!(p.queue.index(1).is_err());
                assert_eq!(p.queue.consume, (consume == "1").into());
            }
            engine.finished().await.unwrap();
            assert_eq!(engine.current().await, 2);
            if repeat && consume == "oneshot" {
                let preview = upcoming(&engine).await;
                assert_eq!(preview.len(), 2);
                assert_eq!(shuffle_ids(&preview), shuffle_ids(&[2, 3]));
                for expected in preview {
                    engine.finished().await.unwrap();
                    assert_eq!(engine.current().await, expected);
                }
            } else {
                assert!(upcoming(&engine).await.is_empty());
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
        engine.delete(2..3).await;
        let state = engine.playback().await;
        assert!(state.stopped);
        assert!(state.entry.is_none());
        assert_eq!(engine.player.lock().await.queue.entries.len(), 2);

        let (_dir, engine) = fixture().await;
        set(&engine, "repeat", "1").await;
        engine.play_id(3).await.unwrap();
        if paused {
            engine.pause(Some(true)).await.unwrap();
        }
        engine.delete(2..3).await;
        let state = engine.playback().await;
        assert_eq!(state.entry.unwrap().id, 1);
        assert_eq!((state.stopped, state.playing), (false, !paused));
    }
}

#[tokio::test]
async fn deleting_the_last_row_continues_the_shuffle() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    engine.play_id(1).await.unwrap();
    engine.play_id(3).await.unwrap();
    engine.delete(2..3).await;
    assert_eq!(engine.current().await, 2);
    engine.delete(1..2).await;
    assert!(engine.playback().await.stopped);
}

#[tokio::test]
async fn previous_starts_a_song_again_that_has_played_for_a_while() {
    let (_dir, engine) = fixture().await;
    engine.play_id(2).await.unwrap();
    engine.seek(Change::To(6.0)).await.unwrap();
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.current().await, 2);
    assert!(engine.playback().await.position_ms < 1000);
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.current().await, 1);
}

#[tokio::test]
async fn previous_follows_the_shuffled_play_order() {
    let (_dir, engine) = fixture().await;
    let track = engine.player.lock().await.queue.entries[0].track.clone();
    engine
        .edit_queue(|queue| queue.add(vec![track; 7], 3))
        .await
        .unwrap();
    set(&engine, "random", "1").await;
    engine.play_id(5).await.unwrap();
    let mut order = vec![5];
    for _ in 0..6 {
        engine.next().await;
        order.push(engine.current().await);
    }
    for expected in order.iter().rev().skip(1) {
        engine.skip(Direction::Previous).await.unwrap();
        assert_eq!(engine.current().await, *expected);
    }
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.current().await, 5);
    for expected in &order[1..] {
        engine.next().await;
        assert_eq!(engine.current().await, *expected);
    }
    let mut all = shuffle_ids(&order);
    all.extend(upcoming(&engine).await);
    assert_eq!(all.len(), 10);
    assert_eq!(upcoming(&engine).await.len(), 3);
}

#[tokio::test]
async fn previous_skips_deleted_songs_when_shuffled() {
    let (_dir, engine) = fixture().await;
    set(&engine, "random", "1").await;
    for id in [1, 2, 3] {
        engine.play_id(id).await.unwrap();
    }
    engine.delete(1..2).await;
    engine.skip(Direction::Previous).await.unwrap();
    assert_eq!(engine.current().await, 1);

    set(&engine, "repeat", "1").await;
    let mut order = vec![1];
    for _ in 0..5 {
        engine.next().await;
        order.push(engine.current().await);
    }
    order.dedup();
    for expected in order.iter().rev().skip(1) {
        engine.skip(Direction::Previous).await.unwrap();
        assert_eq!(engine.current().await, *expected);
    }
}

#[tokio::test]
async fn slow_player_start_does_not_fail_playback() {
    let (_dir, engine) = real_engine(["spotify:track:one", "mpd:two.flac"]).await;
    let waited = async |seconds| {
        let phase = loading_for(seconds);
        engine.assume(phase, Backend::Spotify, 1).await;
        engine.tick().await;
        engine.playback().await
    };
    let state = waited(25).await;
    assert!(!state.stopped && state.error.is_empty());
    let state = waited(31).await;
    assert!(state.stopped && state.error.contains("30 seconds"));
}

#[tokio::test]
async fn a_selection_is_saved_even_if_its_player_fails() {
    let (_dir, engine) = real_engine(["mpd:/nonexistent-a.flac", "mpd:/nonexistent-b.flac"]).await;
    let error = engine.play_id(2).await.unwrap_err();
    assert!(error.to_string().contains("not found"));
    let state = engine.playback().await;
    assert!(state.stopped && !state.error.is_empty());
    engine.flush().await.unwrap();
    assert_eq!(Queue::load(&engine.queue_path).unwrap().current, Some(2));
}

#[tokio::test]
async fn pausing_while_stopped_does_nothing() {
    let (_dir, engine) = real_engine(["mpd:one.flac", "mpd:two.flac"]).await;
    engine.pause(Some(true)).await.unwrap();
    let state = engine.playback().await;
    assert!(state.stopped && state.error.is_empty());
}

#[tokio::test]
async fn next_starts_first_track_from_stopped() {
    let (_dir, engine) = fixture().await;
    engine.next().await;
    assert_eq!(engine.current().await, 1);
    engine.clear_queue().await;
    engine.next().await;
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
            queue.delete(0..end - 1)?;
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
    set(&engine, "repeat", "1").await;
    set(&engine, "random", "1").await;
    set(&engine, "single", "oneshot").await;
    engine.set_volume(Change::To(30)).await;
    engine.flush().await.unwrap();
    let engine = new().await.unwrap();
    {
        let p = engine.player.lock().await;
        assert_eq!((p.repeat, p.random, p.single), (true, true, Mode::Oneshot));
    }
    assert_eq!(engine.volume(), 30);
}

#[tokio::test]
async fn another_login_only_stops_spotify() {
    let (_dir, engine) = real_engine(["spotify:track:one", "mpd:two.flac"]).await;
    engine.assume(Phase::Playing, Backend::Spotify, 1).await;
    engine.reload_auth().await;
    assert!(engine.playback().await.stopped);
    engine.assume(Phase::Playing, Backend::Mpd, 2).await;
    engine.reload_auth().await;
    assert!(engine.playback().await.playing);
}

#[tokio::test]
async fn only_an_error_of_the_current_song_stops_it() {
    let (_dir, engine) = real_engine(["mpd:one.flac", "mpd:two.flac"]).await;
    engine.assume(Phase::Playing, Backend::Mpd, 2).await;
    let error = |text: &str| AudioEvent::Error(text.into());
    engine.audio_event(1, error("old stream died")).await;
    let state = engine.playback().await;
    assert!(state.playing && state.error.is_empty());
    engine.audio_event(2, error("file vanished")).await;
    let state = engine.playback().await;
    assert!(state.stopped && state.error.contains("file vanished"));
    assert_eq!(state.entry.unwrap().id, 1);
}

#[tokio::test]
async fn only_local_songs_fade_into_each_other() {
    let (_dir, engine) = real_engine(["mpd:local.flac", "spotify:track:next"]).await;
    engine.assume(Phase::Playing, Backend::Mpd, 1).await;
    engine.player.lock().await.set_position(118_500);
    assert!(!engine.should_crossfade(2).await);
    {
        let mut p = engine.player.lock().await;
        p.single = Mode::On;
        p.repeat = true;
    }
    assert!(
        engine.should_crossfade(2).await,
        "single repeat targets the local song"
    );
    engine.player.lock().await.repeat = false;
    assert!(
        !engine.should_crossfade(2).await,
        "single without repeat stops at EOF"
    );
}

#[tokio::test]
async fn pause_during_startup_suspends_timeout_and_survives_delayed_playing() {
    let (_dir, engine) = real_engine(["spotify:track:one", "mpd:two.flac"]).await;
    let state = |playing| AudioEvent::State {
        position: 500,
        playing,
    };
    for confirmed_pause in [true, false] {
        engine.assume(loading_for(31), Backend::Spotify, 1).await;
        engine.pause(None).await.unwrap();
        engine.tick().await;
        let paused = engine.playback().await;
        assert!(!paused.playing && !paused.stopped && paused.error.is_empty());
        if confirmed_pause {
            engine.audio_event(1, state(false)).await;
            assert_eq!(engine.player.lock().await.phase, Phase::Paused);
        }
        engine.audio_event(1, state(true)).await;
        assert_eq!(engine.player.lock().await.phase, Phase::Paused);
        engine.pause(None).await.unwrap();
        assert_eq!(engine.player.lock().await.phase, Phase::Playing);
    }
}

#[tokio::test]
async fn resume_before_startup_confirmation_restarts_timeout() {
    let (_dir, engine) = real_engine(["spotify:track:one", "mpd:two.flac"]).await;
    engine.assume(loading_for(31), Backend::Spotify, 1).await;
    engine.pause(Some(true)).await.unwrap();
    engine.pause(Some(false)).await.unwrap();
    engine.tick().await;
    assert!(engine.player.lock().await.phase.is_loading());
    let (position, playing) = (0, false);
    let paused = AudioEvent::State { position, playing };
    engine.audio_event(1, paused).await;
    assert_eq!(engine.player.lock().await.phase, Phase::Paused);
}

#[tokio::test]
async fn a_player_that_refuses_a_change_keeps_its_state() {
    let (_dir, engine) = real_engine(["spotify:track:one", "mpd:two.flac"]).await;
    let settings = engine.catalog.settings.lock().player.clone();
    engine.audio.use_stubborn_soloist(&settings);
    engine.play(0).await.unwrap();
    engine.player.lock().await.phase = Phase::Playing;
    assert!(engine.pause(Some(true)).await.is_err());
    assert!(engine.playback().await.playing);
    engine.player.lock().await.phase = Phase::Paused;
    assert!(engine.pause(Some(false)).await.is_err());
    assert!(!engine.playback().await.playing);
    engine.set_volume(Change::To(10)).await;
    assert_eq!(engine.volume(), 100);
    assert!(engine.playback().await.error.contains("control rejected"));

    // Another device takes over.
    let request = engine.requests.load(std::sync::atomic::Ordering::Relaxed);
    let event = AudioEvent::TakenOver(1234);
    engine.audio_event(request, event).await;
    let late = AudioEvent::Position(30_000);
    engine.audio_event(request, late).await;
    assert_eq!(engine.player.lock().await.source, None);
    let playback = engine.playback().await;
    assert!(!playback.playing && !playback.stopped);
    assert_eq!(playback.position_ms, 1234);
    engine.set_volume(Change::To(10)).await;
    assert_eq!(engine.volume(), 10, "the other song keeps its volume");
    engine.shutdown_audio().await;
}
