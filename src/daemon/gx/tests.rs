use super::*;
use super::{galaxy::Galaxy, regions::View};
use crate::daemon::{Engine, protocol};
use std::collections::HashSet;

struct Fixture {
    engine: Arc<Engine>,
    tasks: tokio::task::JoinSet<()>,
    _dir: tempfile::TempDir,
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let tx = tokio::sync::mpsc::unbounded_channel().0;
        let engine = Engine::demo(dir.path().join("queue.json"), tx)
            .await
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(keep_queue_filled(Arc::clone(&engine)));
        tasks.spawn(keep_map_current(Arc::clone(&engine)));
        Self {
            engine,
            tasks,
            _dir: dir,
        }
    }
    async fn send(&self, args: &[&str]) -> String {
        let args: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let reply = protocol::execute(&self.engine, &args).await.unwrap();
        String::from_utf8(reply).unwrap()
    }
    async fn until(&self, what: &str, check: impl AsyncFn(&Self) -> bool) {
        // Machines that build releases can be slow.
        for _ in 0..6000 {
            if check(self).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{what}: {}", self.engine.gx.snapshot());
    }
    /// Queue IDs and whether GX chose the song.
    async fn queue(&self) -> Vec<(u32, bool)> {
        let player = self.engine.player.lock().await;
        let state = self.engine.gx.state();
        let planned: HashSet<_> = state.saved.planned.iter().map(|song| song.id).collect();
        let entries = player.queue.entries.iter();
        entries
            .map(|entry| (entry.id, planned.contains(&entry.id)))
            .collect()
    }
    async fn current(&self) -> Option<u32> {
        self.engine.player.lock().await.queue.current
    }
    async fn upcoming(&self) -> usize {
        let queue = self.queue().await;
        let current = self.current().await;
        let start = queue.iter().position(|(id, _)| Some(*id) == current);
        queue.len() - start.map_or(0, |index| index + 1)
    }
    /// Nothing but music from an endless queue.
    async fn started() -> Self {
        let fixture = Self::new().await;
        fixture.send(&["clear"]).await;
        fixture.send(&["rspc_gx_endless", "1"]).await;
        fixture
            .until("start", async |f: &Fixture| {
                f.engine.playback().await.playing && f.upcoming().await >= 5
            })
            .await;
        fixture
    }
    async fn add(&self, count: &str) {
        let before = self.queue().await.len();
        self.send(&["rspc_gx_add", count]).await;
        self.until("songs", async |f: &Fixture| f.queue().await.len() > before)
            .await;
    }
    fn planned(&self) -> Vec<Planned> {
        self.engine.gx.state().saved.planned.clone()
    }
    /// Wait for a fresh pass of the queue task to finish.
    async fn settle_queue(&self) {
        let mut passes = self.engine.gx.queue_passes.subscribe();
        let target = *passes.borrow_and_update() + 2;
        self.engine.gx.queue_wake.notify_one();
        while *passes.borrow() < target {
            self.engine.gx.queue_wake.notify_one();
            passes.changed().await.unwrap();
        }
    }
    /// Wait for a fresh pass of the map task to finish.
    async fn settle_map(&self) {
        let mut passes = self.engine.gx.map_passes.subscribe();
        let target = *passes.borrow_and_update() + 1;
        self.engine.gx.map_wake.notify_one();
        while *passes.borrow() < target {
            passes.changed().await.unwrap();
        }
    }
}

fn initial_map() -> Galaxy {
    let library = crate::daemon::catalog::GxLibrary {
        liked: (0..20)
            .map(|i| TrackInfo {
                name: format!("Song {i}"),
                artists: vec![format!("Artist {i}")],
                uri: Some(format!("spotify:track:demo{i}")),
                is_playable: true,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    Galaxy::initial(
        &library,
        &History::default(),
        &galaxy::Store::default(),
        now(),
    )
}

#[test]
fn galaxy_snapshot_round_trips_and_rebuilds_lazy_indexes() {
    let (original, _) = demo::galaxy();
    let json = serde_json::to_vec(&original).unwrap();
    let restored: Galaxy = serde_json::from_slice(&json).unwrap();
    assert_eq!(restored.stars.len(), original.stars.len());
    assert_eq!(restored.labels, original.labels);
    assert_eq!(restored.artist_taste, original.artist_taste);
    assert_eq!(restored.partial, original.partial);
    assert_eq!(restored.unheard(), original.unheard());
    assert_eq!(restored.stars[0].spot, original.stars[0].spot);
}

#[tokio::test]
async fn initial_map_only_fills_heard_only_batches() {
    for endless in [false, true] {
        for heard_only in [false, true] {
            let mut f = Fixture::new().await;
            f.tasks.shutdown().await;
            f.send(&["clear"]).await;
            let gx = &f.engine.gx;
            let session = Session::new(&f.engine);
            if heard_only {
                gx.set("heard", "all").unwrap();
            }
            gx.publish_if_current(initial_map(), 0);
            if endless {
                session.set_endless(true).await;
            } else {
                session.add(None).await.unwrap();
            }
            session.fill_queue().await.unwrap();
            if heard_only {
                assert_eq!(f.planned().len(), 5);
                assert!(f.planned().iter().all(|song| song.pick.heard));
            } else {
                assert!(f.queue().await.is_empty());
                assert_eq!(gx.state().waiting_count(), if endless { 0 } else { 5 });
                gx.publish_if_current(demo::galaxy().0, 0);
                session.fill_queue().await.unwrap();
                assert_eq!(f.planned().len(), 5);
            }
        }
    }
}

#[tokio::test]
async fn reload_invalidates_cached_stars_and_rejects_obsolete_publications() {
    use futures::FutureExt;
    let gx = Gx::new(None, watch::channel(HashMap::new()).0);
    let imports = gx.state().map.imports;
    gx.publish_if_current(initial_map(), imports);
    gx.queue_wake.notified().await;
    let before: serde_json::Value = serde_json::from_str(&gx.stars()).unwrap();
    assert!(!before["stars"].as_array().unwrap().is_empty());
    gx.reload();
    let empty: serde_json::Value = serde_json::from_str(&gx.stars()).unwrap();
    assert_ne!(before["version"], empty["version"]);
    assert_eq!(empty["stars"], serde_json::json!([]));
    gx.publish_if_current(initial_map(), imports);
    gx.publish_if_current(Galaxy::default(), imports);
    assert_eq!(gx.snapshot()["version"], empty["version"]);
    assert!(gx.state().map.galaxy.is_none());
    assert!(gx.queue_wake.notified().now_or_never().is_none());
    gx.publish_if_current(initial_map(), imports + 1);
    assert!(gx.state().map.galaxy.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn add_queues_the_requested_number_of_songs() {
    let f = Fixture::new().await;
    f.send(&["play", "1"]).await;
    f.send(&["random", "1"]).await;
    let before = f.queue().await;
    let current = f.current().await;
    f.add("12").await;
    let queue = f.queue().await;
    assert_eq!(queue[..before.len()], before);
    assert_eq!(queue.len(), before.len() + 12);
    // Nothing else changes.
    assert_eq!(f.current().await, current);
    assert!(f.send(&["status"]).await.contains("random: 1"));
    let planned = f.planned();
    let mut sizes = Vec::new();
    for songs in planned.chunk_by(|a, b| a.batch == b.batch) {
        sizes.push(songs.len());
    }
    // All of them are similar.
    assert_eq!(sizes, [12]);
    assert!(planned.iter().any(|song| song.pick.heard));
    assert!(planned.iter().any(|song| !song.pick.heard));

    // The box says how many when the command does not.
    f.send(&["rspc_gx_set", "songs", "3"]).await;
    f.send(&["rspc_gx_add"]).await;
    f.until("three more", async |f: &Fixture| f.planned().len() == 15)
        .await;
    f.settle_queue().await;
    assert_eq!(f.queue().await.len(), before.len() + 15);
    let songs: HashSet<_> = f.planned().into_iter().map(|song| song.pick.uri).collect();
    assert_eq!(songs.len(), 15);
    for count in ["0", "501", "many"] {
        let args = ["rspc_gx_add".to_owned(), count.into()];
        assert!(protocol::execute(&f.engine, &args).await.is_err());
    }
}

/// Play a song from the galaxy. Returns its ID.
async fn click(f: &Fixture, region: &str) -> u32 {
    f.send(&["rspc_gx_play", "genre", region]).await;
    let id = f.current().await.unwrap();
    assert!(f.engine.playback().await.playing);
    assert!(f.planned().iter().any(|song| song.id == id));
    id
}

#[tokio::test(flavor = "multi_thread")]
async fn orders_keep_the_filters_they_were_made_with() {
    let f = Fixture::new().await;
    f.send(&["clear"]).await;
    for decade in ["80s", "90s", "00s"] {
        f.send(&["rspc_gx_set", "released", decade]).await;
        f.send(&["rspc_gx_add", "4"]).await;
    }
    f.send(&["rspc_gx_set", "released", ""]).await;
    f.until("all songs", async |f: &Fixture| f.queue().await.len() == 12)
        .await;
    let player = f.engine.player.lock().await;
    let decades = player.queue.entries.iter().map(|entry| {
        let year = entry.track.release_date.as_ref().unwrap();
        year[2..3].to_owned()
    });
    assert_eq!(decades.collect::<String>(), "888899990000");
}

#[tokio::test(flavor = "multi_thread")]
async fn orders_are_partly_filled_during_a_search() {
    let mut f = Fixture::new().await;
    f.send(&["clear"]).await;
    f.send(&["rspc_gx_set", "released", "1990 to 1993"]).await;
    f.until("an answer", async |f: &Fixture| {
        let state = f.engine.gx.state();
        state.map.galaxy.is_some()
            && state.search.finished == state.search.requested
            && state.search.requested > 0
    })
    .await;
    // Only the test says when the search is over.
    f.tasks.shutdown().await;
    f.tasks.spawn(keep_queue_filled(Arc::clone(&f.engine)));
    let fresh = {
        let (galaxy, inputs) = {
            let mut state = f.engine.gx.state();
            state.search.running = true;
            (
                state.map.galaxy.clone().unwrap(),
                state.saved.inputs.clone(),
            )
        };
        f.engine.gx.count_new(&galaxy, &Gx::criteria(&inputs))
    };
    let first = picker::usable_during_search(fresh);
    assert!((1..19).contains(&first), "{first}");
    f.send(&["rspc_gx_add", "30"]).await;
    f.until("the first songs", async |f: &Fixture| {
        f.queue().await.len() == first
    })
    .await;
    // The same map gives no more.
    f.settle_queue().await;
    assert_eq!(f.queue().await.len(), first);
    // The next one does.
    let galaxy = f.engine.gx.state().map.galaxy.clone().unwrap();
    f.engine.gx.publish_if_current(galaxy, 0);
    f.until("more songs", async |f: &Fixture| {
        (first + 1..30).contains(&f.queue().await.len())
    })
    .await;
    f.engine.gx.state().search.running = false;
    f.engine.gx.queue_wake.notify_one();
    f.until("all songs", async |f: &Fixture| f.queue().await.len() == 30)
        .await;
    let planned = f.planned();
    let songs: HashSet<_> = planned.iter().map(|song| &song.pick.uri).collect();
    assert_eq!(songs.len(), 30);
}

#[tokio::test(flavor = "multi_thread")]
async fn playing_a_region_replaces_the_current_song() {
    let f = Fixture::new().await;
    f.send(&["rspc_gx"]).await;
    f.until("a map", async |f: &Fixture| {
        f.engine.gx.state().map.galaxy.is_some()
    })
    .await;
    let own = f.queue().await;
    f.send(&["play", "1"]).await;
    f.send(&["seekcur", "120"]).await;
    let track = f.engine.playback().await.entry.unwrap().track;
    let mut songs = HashSet::new();
    let mut last = 0;
    for option in ["random", "single", "consume", "repeat"].repeat(3) {
        f.send(&[option, "1"]).await;
        last = click(&f, "jazz").await;
        assert_eq!(f.queue().await, [own[0], (last, true), own[2]]);
        songs.insert(f.planned().pop().unwrap().pick.uri);
        f.send(&[option, "0"]).await;
    }
    assert!(songs.len() > 3);
    // The song before it was heard once.
    let key = history::key(&track.name, &track.artists[0]);
    assert_eq!(
        f.engine.gx.state().history.as_ref().unwrap().read().songs()[&key].plays,
        1
    );
    // Nothing happens if there is no such place.
    for (view, region) in [("genre", "no such region"), ("no such view", "")] {
        let args = ["rspc_gx_play".to_owned(), view.into(), region.into()];
        assert!(protocol::execute(&f.engine, &args).await.is_err());
    }
    assert_eq!(f.current().await, Some(last));
    // Other views have other regions.
    f.send(&["rspc_gx_play", "released", "80s"]).await;
    last = f.current().await.unwrap();
    let track = f.engine.playback().await.entry.unwrap().track;
    assert!(track.release_date.unwrap().starts_with("198"));
    // Songs that were heard before can be left out, on the map as well.
    for (share, heard) in [("none", false), ("all", true)] {
        f.send(&["rspc_gx_set", "heard", share]).await;
        for _ in 0..5 {
            f.send(&["rspc_gx_play", "genre", ""]).await;
            last = f.current().await.unwrap();
            let right = |song: &Planned| song.id == last && song.pick.heard == heard;
            assert!(f.planned().iter().any(right));
        }
        let map: serde_json::Value = serde_json::from_str(&f.engine.gx.stars()).unwrap();
        for star in map["stars"].as_array().unwrap() {
            assert_eq!(star["matches"] == true, (star["heard"] == true) == heard);
        }
    }
    f.send(&["rspc_gx_set", "heard", ""]).await;
    // Then the queue goes on.
    f.send(&["next"]).await;
    assert_eq!(f.current().await, Some(own[2].0));

    // A paused song is replaced as well.
    f.send(&["pause", "1"]).await;
    let paused = click(&f, "").await;
    assert_eq!(f.queue().await, [own[0], (last, true), (paused, true)]);
    // While nothing plays, no song has to go.
    f.send(&["play", "0"]).await;
    f.send(&["stop"]).await;
    let id = click(&f, "jazz").await;
    let all = [own[0], (id, true), (last, true), (paused, true)];
    assert_eq!(f.queue().await, all);
    f.send(&["clear"]).await;
    let id = click(&f, "jazz").await;
    assert_eq!(f.queue().await, [(id, true)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_song_from_a_region_is_skipped() {
    let f = Fixture::started().await;
    let next = f.queue().await[1].0;
    let id = click(&f, "jazz").await;
    f.engine.gx.song_failed(Some(id));
    f.until("the next song", async |f: &Fixture| {
        f.current().await == Some(next)
    })
    .await;
    assert!(f.queue().await.iter().all(|(other, _)| *other != id));
}

#[tokio::test(flavor = "multi_thread")]
async fn added_songs_start_playback_when_stopped() {
    let f = Fixture::new().await;
    f.send(&["stop"]).await;
    let before = f.queue().await.len();
    f.add("4").await;
    f.until("music", async |f: &Fixture| {
        f.engine.playback().await.playing
    })
    .await;
    assert_eq!(f.current().await, Some(f.queue().await[before].0));
    // Without an endless queue, it ends.
    for _ in 0..4 {
        f.send(&["next"]).await;
    }
    f.settle_queue().await;
    assert!(!f.engine.playback().await.playing);
    assert_eq!(f.queue().await.len(), before + 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_song_is_added_twice_when_only_a_few_fit() {
    let f = Fixture::new().await;
    f.send(&["rspc_gx_set", "sound", "jazz"]).await;
    f.send(&["rspc_gx_set", "released", "1990 to 1992"]).await;
    f.send(&["rspc_gx_add", "500"]).await;
    f.until("an explanation", async |f: &Fixture| {
        f.engine.gx.snapshot()["problem"].is_string()
    })
    .await;
    let planned = f.planned();
    let songs: HashSet<_> = planned.iter().map(|song| &song.pick.uri).collect();
    assert_eq!(songs.len(), planned.len());
    assert!(planned.len() < 100);
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_mode_continues_after_the_queued_songs() {
    let f = Fixture::new().await;
    f.send(&["play", "0"]).await;
    let own = f.queue().await;
    f.send(&["rspc_gx_endless", "1"]).await;
    let mut played = HashSet::new();
    for _ in 0..80 {
        f.send(&["seekcur", "140"]).await;
        assert!(played.insert(f.current().await.unwrap()));
        f.until("more songs", async |f: &Fixture| f.upcoming().await >= 5)
            .await;
        f.send(&["next"]).await;
        assert!(f.engine.playback().await.playing);
    }
    // Old songs from GX make room, those of the user do not.
    let queue = f.queue().await;
    assert!(queue.len() <= 65);
    assert_eq!(queue[..own.len()], own);

    f.send(&["rspc_gx_endless", "0"]).await;
    let rest = f.upcoming().await;
    for _ in 0..rest {
        f.send(&["next"]).await;
        assert!(f.engine.playback().await.playing);
    }
    f.send(&["next"]).await;
    f.settle_queue().await;
    assert!(!f.engine.playback().await.playing);
    // Switched on again after the end, it plays at once.
    f.send(&["rspc_gx_endless", "1"]).await;
    f.until("music", async |f: &Fixture| {
        f.engine.playback().await.playing
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_songs_play_before_endless_ones() {
    let f = Fixture::started().await;
    let own = f.send(&["addid", "spotify:track:demo2"]).await;
    let own: u32 = own.trim().strip_prefix("Id: ").unwrap().parse().unwrap();
    f.until("own song moves up", async |f: &Fixture| {
        let queue = f.queue().await;
        let current = f.current().await;
        let index = queue
            .iter()
            .position(|(id, _)| Some(*id) == current)
            .unwrap();
        queue[index + 1] == (own, false)
    })
    .await;
    // The same for songs that were asked for.
    f.send(&["rspc_gx_add", "2"]).await;
    f.until("added songs move up", async |f: &Fixture| {
        let planned = f.planned();
        let asked: Vec<_> = (planned.iter())
            .filter(|song| !song.endless)
            .map(|song| song.id)
            .collect();
        let queue: Vec<_> = f.queue().await.into_iter().map(|(id, _)| id).collect();
        let index = queue.iter().position(|id| *id == own).unwrap();
        asked.len() == 2 && queue[index + 1..index + 3] == asked
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn new_filters_replace_upcoming_endless_songs() {
    let f = Fixture::started().await;
    let playing = f.current().await;
    let plan: HashSet<_> = f.planned().iter().map(|song| song.id).collect();
    f.send(&["rspc_gx_set", "sound", "jazz"]).await;
    f.send(&["rspc_gx_set", "heard", "none"]).await;
    f.until("new plan", async |f: &Fixture| {
        let songs = f.planned();
        songs.len() > 5
            && songs
                .iter()
                .filter(|song| Some(song.id) != playing)
                .all(|song| !plan.contains(&song.id) && !song.pick.heard)
    })
    .await;
    assert_eq!(f.current().await, playing);
    let galaxy = f.engine.gx.state().map.galaxy.clone().unwrap();
    for song in &f.planned()[1..] {
        let mut stars = galaxy.stars.iter();
        let star = stars
            .find(|star| star.track.uri.as_ref() == Some(&song.pick.uri))
            .unwrap();
        assert!(star.tags.iter().any(|(tag, _)| tag.contains("jazz")));
    }

    f.send(&["rspc_gx_set", "released", "1900"]).await;
    f.until("explanation", async |f: &Fixture| {
        f.engine.gx.snapshot()["problem"].is_string()
    })
    .await;
    f.send(&["rspc_gx_set", "released", ""]).await;
    f.until("songs again", async |f: &Fixture| f.upcoming().await >= 5)
        .await;
    assert!(f.engine.gx.snapshot()["problem"].is_null());
    f.send(&["rspc_gx_set", "released", "someday"]).await;
    let snapshot = f.engine.gx.snapshot();
    assert!(
        snapshot["problems"]["released"]
            .as_str()
            .unwrap()
            .contains("90s")
    );
    assert_eq!(snapshot["inputs"]["sound"], "jazz");
    let wrong = ["rspc_gx_set".to_owned(), "volume".into(), "1".into()];
    assert!(protocol::execute(&f.engine, &wrong).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_mode_works_with_shuffle() {
    let f = Fixture::started().await;
    f.send(&["random", "1"]).await;
    for _ in 0..40 {
        let current = f.current().await;
        f.send(&["next"]).await;
        assert_ne!(f.current().await, current);
        assert!(f.engine.playback().await.playing);
        f.until("more songs", async |f: &Fixture| {
            f.engine.player.lock().await.pending_ids.len() >= 5
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn playback_resumes_when_songs_match_again() {
    let f = Fixture::started().await;
    let run_dry = async || {
        f.send(&["rspc_gx_set", "sound", "polka"]).await;
        f.until("nothing fits", async |f: &Fixture| {
            f.upcoming().await == 0 && f.engine.gx.snapshot()["problem"].is_string()
        })
        .await;
        f.send(&["next"]).await;
        assert!(!f.engine.playback().await.playing);
    };
    run_dry().await;
    f.send(&["rspc_gx_set", "sound", ""]).await;
    f.until("music", async |f: &Fixture| {
        f.engine.playback().await.playing && f.upcoming().await >= 5
    })
    .await;

    // The same when the last songs are deleted.
    f.send(&["delete", "0:"]).await;
    f.until("music", async |f: &Fixture| {
        f.engine.playback().await.playing && f.upcoming().await >= 5
    })
    .await;

    // Silence that the user asked for stays.
    run_dry().await;
    f.send(&["stop"]).await;
    f.send(&["rspc_gx_set", "sound", ""]).await;
    f.until("songs", async |f: &Fixture| f.upcoming().await >= 5)
        .await;
    assert!(!f.engine.playback().await.playing);
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_queue_turns_endless_mode_off() {
    let f = Fixture::started().await;
    f.send(&["clear"]).await;
    f.send(&["add", "spotify:track:demo1"]).await;
    f.send(&["play", "0"]).await;
    f.settle_queue().await;
    assert_eq!(f.queue().await.len(), 1);
    assert_eq!(f.engine.gx.snapshot()["endless"], false);
}

fn test_files(dir: &Path) -> Files {
    Files {
        saved: dir.join("queue.gx.json"),
        plays: dir.join("plays.jsonl"),
        store: dir.join("gx.json"),
        map: dir.join("gx-map.json"),
    }
}

#[tokio::test]
async fn failed_gx_session_save_retries() {
    let dir = tempfile::tempdir().unwrap();
    let files = test_files(dir.path());
    let saved = files.saved.clone();
    std::fs::create_dir(&saved).unwrap();
    let gx = Gx::new(Some(files), watch::Sender::new(HashMap::new()));
    gx.state().saved.endless = true;
    gx.save();
    assert!(gx.flush().await.is_err());
    std::fs::remove_dir(&saved).unwrap();
    gx.flush().await.unwrap();
    assert!(read_json_or_default::<Saved>(&saved).endless);
}

#[tokio::test(flavor = "multi_thread")]
async fn consecutive_failures_are_limited() {
    let f = Fixture::started().await;
    for _ in 0..session::MAX_FAILURES {
        let current = f.current().await;
        f.engine.gx.song_failed(current);
        f.until("next song", async |f: &Fixture| {
            f.current().await != current
        })
        .await;
    }
    let current = f.current().await;
    f.engine.gx.song_failed(current);
    f.settle_queue().await;
    assert_eq!(f.current().await, current);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_chosen_after_a_failure_is_not_restarted() {
    let mut f = Fixture::started().await;
    f.tasks.shutdown().await;
    f.engine.gx.song_failed(f.current().await);
    let chosen = f.queue().await[2].0;
    f.send(&["playid", &chosen.to_string()]).await;
    f.send(&["seekcur", "60"]).await;
    Session::new(&f.engine).fill_queue().await.unwrap();
    assert_eq!(f.current().await, Some(chosen));
    assert!(f.engine.playback().await.position_ms >= 60_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn history_import_rebuilds_the_map_once() {
    let f = Fixture::new().await;
    let mapped = async |maps: u64| {
        f.until("a map", async |f: &Fixture| {
            let state = f.engine.gx.state();
            state.map.galaxy.is_some() && state.map.built >= maps
        })
        .await;
    };
    f.send(&["rspc_gx"]).await;
    mapped(1).await;
    f.settle_map().await;
    f.send(&["rspc_gx_reload"]).await;
    mapped(2).await;
    f.settle_map().await;
    let state = f.engine.gx.state();
    assert!(
        state.map.galaxy.is_some() && state.map.built == 2,
        "{}",
        state.map.built
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_mode_checks_an_existing_map() {
    let mut f = Fixture::new().await;
    f.add("1").await;
    f.tasks.shutdown().await;
    f.send(&["rspc_gx_endless", "1"]).await;
    let check = f.engine.gx.map_wake.notified();
    let limit = Duration::from_secs(1);
    assert!(tokio::time::timeout(limit, check).await.is_ok());
}

#[tokio::test(flavor = "multi_thread")]
async fn plays_are_remembered_and_the_map_is_described() {
    let f = Fixture::started().await;
    let songs = f.planned();
    let song = songs.iter().find(|song| !song.pick.heard).unwrap();
    f.send(&["playid", &song.id.to_string()]).await;
    f.send(&["seekcur", "140"]).await;
    f.send(&["next"]).await;
    let key = history::key(&song.title, &song.artist);
    let plays = f.engine.gx.state().history.as_ref().unwrap().read().songs()[&key].plays;
    assert_eq!(plays, 1);

    let reply = f.send(&["rspc_gx_stars"]).await;
    let map: serde_json::Value =
        serde_json::from_str(reply.strip_prefix("gx_stars: ").unwrap()).unwrap();
    let stars = map["stars"].as_array().unwrap();
    assert!(stars.len() > 800);
    let regions = View::ALL.map(|view| map["regions"][view.name()].as_array().unwrap().len());
    assert!(regions[0] > 8 && regions.iter().all(|count| *count > 2));
    for star in stars {
        for axis in ["x", "y"] {
            assert!((-1000..=1000).contains(&star[axis].as_i64().unwrap()));
        }
        for (region, count) in star["regions"].as_array().unwrap().iter().zip(regions) {
            assert!(region.is_null() || region.as_u64().unwrap() < count as u64);
        }
    }
    let gx: serde_json::Value =
        serde_json::from_str(f.send(&["rspc_gx"]).await.strip_prefix("gx: ").unwrap()).unwrap();
    assert_eq!(gx["endless"], true);
    // Picks point at their stars.
    for pick in gx["picks"].as_array().unwrap() {
        let star = &stars[pick["star"].as_u64().unwrap() as usize];
        assert_eq!(star["heard"], pick["heard"]);
        assert_eq!(
            star["x"],
            (pick["at"][0].as_f64().unwrap() * 1000.0).round() as i64
        );
    }
    assert_eq!(
        gx["heard"].as_u64().unwrap() + gx["new"].as_u64().unwrap(),
        stars.len() as u64
    );

    // A report must not say who or what someone listens to.
    f.send(&["rspc_gx_set", "sound", "somebody's name"]).await;
    f.send(&["rspc_gx_set", "released", "1990-"]).await;
    let report = f.engine.diagnostics().await;
    assert!(!report.contains("somebody"), "{report}");
    for line in ["gx_endless: 1", "gx_vibe: 1", "gx_released: 1990-"] {
        assert!(report.lines().any(|other| other == line), "{report}");
    }
    let map = format!("gx_map: {}", stars.len());
    assert!(report.lines().any(|line| line == map), "{report}");
}

#[tokio::test(flavor = "multi_thread")]
async fn new_filters_cancel_a_search_without_orders() {
    let mut f = Fixture::new().await;
    f.tasks.shutdown().await;
    let ends = |asked| {
        let engine = Arc::clone(&f.engine);
        tokio::spawn(async move { mapper::Mapper::new(&engine).search_replaced(asked).await })
    };
    let asked = || f.engine.gx.state().search.requested;
    f.send(&["rspc_gx_set", "sound", "jazz"]).await;
    let search = ends(asked());
    tokio::time::sleep(Duration::from_millis(20)).await;
    // The number of songs changes nothing about the search.
    f.send(&["rspc_gx_set", "songs", "7"]).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!search.is_finished());
    f.send(&["rspc_gx_set", "sound", "folk"]).await;
    search.await.unwrap();

    let search = ends(asked());
    f.send(&["rspc_gx_add"]).await;
    f.send(&["rspc_gx_set", "sound", "metal"]).await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!search.is_finished());
    // Whoever clears the queue does not wait for its songs anymore.
    f.send(&["clear"]).await;
    search.await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_queue_discards_songs_being_chosen() {
    let f = Fixture::new().await;
    f.add("1").await;
    for _ in 0..30 {
        f.send(&["rspc_gx_add", "60"]).await;
        tokio::time::sleep(Duration::from_millis(rand::random_range(0..15))).await;
        f.send(&["clear"]).await;
        assert!(f.queue().await.is_empty());
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(f.queue().await.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn empty_search_backoff_allows_explicit_retry() {
    let fixture = Fixture::new().await;
    let galaxy = Galaxy::default();
    let criteria = Criteria::default();
    let searched = HashMap::from([(criteria.key(), now())]);
    let mapper = mapper::Mapper::new(&fixture.engine);
    let needs_search = |retry| mapper.needs_search((now(), &searched), &galaxy, &criteria, retry);
    assert!(!needs_search(false));
    assert!(needs_search(true));
}

#[tokio::test(flavor = "multi_thread")]
async fn genre_matches_are_available_during_a_search() {
    let f = Fixture::new().await;
    f.add("1").await;
    let galaxy = f.engine.gx.state().map.galaxy.clone().unwrap();
    let songs = |galaxy: &Galaxy, text: &str| {
        let mut inputs = Inputs::default();
        inputs.set("sound", text);
        f.engine
            .gx
            .available_early(galaxy, &Gx::criteria(&inputs), 5)
    };
    let genre = &galaxy.labels[0].name;
    assert!(songs(&galaxy, genre) > 0, "{genre}");
    // This could be anything.
    assert_eq!(songs(&galaxy, "songs about the moon"), 0);
    // Songs with only a little of it are no reason to hurry.
    let mut faint = galaxy.as_ref().clone();
    for star in &mut faint.stars {
        for (_, weight) in Arc::make_mut(&mut star.tags) {
            *weight *= 0.5;
        }
    }
    assert_eq!(songs(&faint, genre), 0);
}

/// No credentials or network. Run with cargo test --release --lib -- --ignored measure_picking --nocapture
#[test]
#[ignore = "manual release performance measurement"]
fn measure_picking() {
    use rand::{SeedableRng, rngs::SmallRng};
    let (mut galaxy, _) = demo::galaxy();
    galaxy.stars = galaxy
        .stars
        .into_iter()
        .cycle()
        .take(10_000)
        .enumerate()
        .map(|(i, mut star)| {
            star.key = format!("song {i}");
            Arc::make_mut(&mut star.track).uri = Some(format!("spotify:track:{i}"));
            star
        })
        .collect();
    let criteria = Criteria::default();
    let history = History::default();
    let mut rng = SmallRng::seed_from_u64(42);
    for count in [5, 100, 500] {
        let mut times = Vec::new();
        for _ in 0..11 {
            let ask = picker::BatchRequest {
                criteria: &criteria,
                count,
                repeat: false,
                without: &HashSet::new(),
                artists: &[],
                center: None,
                flow: false,
            };
            let start = Instant::now();
            let batch = picker::next_batch(
                &galaxy,
                &ask,
                &history,
                &mut PickHistory::default(),
                now(),
                &mut rng,
            )
            .unwrap();
            times.push(start.elapsed().as_micros());
            assert_eq!(batch.picks.len(), count);
        }
        times.sort_unstable();
        eprintln!("10k stars {count} picks median={}us", times[5]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn config_sets_song_count_and_listening_history() {
    let f = Fixture::new().await;
    f.engine.gx.configure(GxSettings {
        songs: 3,
        listening_history: false,
    });
    f.send(&["clear"]).await;
    f.send(&["rspc_gx_add"]).await;
    f.until("songs", async |f: &Fixture| f.queue().await.len() >= 3)
        .await;
    assert_eq!(f.queue().await.len(), 3);
    f.send(&["rspc_gx_set", "songs", "2"]).await;
    let count = |f: &Fixture| {
        let state = f.engine.gx.state();
        (state.songs(&state.saved.inputs), state.map.plays)
    };
    assert_eq!(count(&f), (2, 0));
    let track = crate::spotify::demo::tracks().remove(0);
    f.engine.gx.listened(&track, 60_000, false);
    assert_eq!(count(&f).1, 0);
    f.engine.gx.configure(GxSettings::default());
    f.engine.gx.listened(&track, 60_000, false);
    assert_eq!(count(&f).1, 1);
}
