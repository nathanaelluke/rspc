use super::*;
use crate::daemon::protocol;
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
        let engine = Engine::new(true, dir.path().join("queue.json"), tx)
            .await
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(Arc::clone(&engine).gx_feeder());
        tasks.spawn(Arc::clone(&engine).gx_mapper());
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
}

#[tokio::test(flavor = "multi_thread")]
async fn adds_the_songs_that_were_asked_for() {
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
    tokio::time::sleep(Duration::from_millis(100)).await;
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
async fn songs_fit_what_was_typed_when_they_were_asked_for() {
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
async fn the_best_songs_so_far_come_while_the_search_goes_on() {
    let mut f = Fixture::new().await;
    f.send(&["clear"]).await;
    f.send(&["rspc_gx_set", "released", "1990 to 1993"]).await;
    f.until("an answer", async |f: &Fixture| {
        let state = f.engine.gx.state();
        state.galaxy.is_some() && state.answered == state.asked && state.asked > 0
    })
    .await;
    // Only the test says when the search is over.
    f.tasks.shutdown().await;
    f.tasks.spawn(Arc::clone(&f.engine).gx_feeder());
    let fresh = {
        let (galaxy, inputs) = {
            let mut state = f.engine.gx.state();
            state.searching = true;
            (state.galaxy.clone().unwrap(), state.saved.inputs.clone())
        };
        f.engine.gx.fresh(&galaxy, &Gx::wishes(&inputs))
    };
    let first = picker::choice(fresh);
    assert!((1..19).contains(&first), "{first}");
    f.send(&["rspc_gx_add", "30"]).await;
    f.until("the first songs", async |f: &Fixture| {
        f.queue().await.len() == first
    })
    .await;
    // The same map gives no more.
    f.engine.gx.feed.notify_one();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.queue().await.len(), first);
    // The next one does.
    let galaxy = f.engine.gx.state().galaxy.clone().unwrap();
    f.engine.gx_publish(galaxy);
    f.until("more songs", async |f: &Fixture| {
        (first + 1..30).contains(&f.queue().await.len())
    })
    .await;
    f.engine.gx.state().searching = false;
    f.engine.gx.feed.notify_one();
    f.until("all songs", async |f: &Fixture| f.queue().await.len() == 30)
        .await;
    let planned = f.planned();
    let songs: HashSet<_> = planned.iter().map(|song| &song.pick.uri).collect();
    assert_eq!(songs.len(), 30);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_from_the_galaxy_replaces_the_current_one() {
    let f = Fixture::new().await;
    f.send(&["rspc_gx"]).await;
    f.until("a map", async |f: &Fixture| {
        f.engine.gx.state().galaxy.is_some()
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
        f.engine.gx.state().history.as_ref().unwrap().songs()[&key].plays,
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
            assert_eq!(star[3] == 1, (star[2] == 1) == heard);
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
async fn a_song_from_the_galaxy_that_fails_is_passed() {
    let f = Fixture::started().await;
    let next = f.queue().await[1].0;
    let id = click(&f, "jazz").await;
    f.engine.gx_failed(Some(id));
    f.until("the next song", async |f: &Fixture| {
        f.current().await == Some(next)
    })
    .await;
    assert!(f.queue().await.iter().all(|(other, _)| *other != id));
}

#[tokio::test(flavor = "multi_thread")]
async fn added_songs_play_when_nothing_else_does() {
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
    tokio::time::sleep(Duration::from_millis(100)).await;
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
async fn an_endless_queue_goes_on_after_the_songs_in_it() {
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
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!f.engine.playback().await.playing);
    // Switched on again after the end, it plays at once.
    f.send(&["rspc_gx_endless", "1"]).await;
    f.until("music", async |f: &Fixture| {
        f.engine.playback().await.playing
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_songs_play_before_an_endless_queue_goes_on() {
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
async fn typed_wishes_replace_what_was_planned() {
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
    let galaxy = f.engine.gx.state().galaxy.clone().unwrap();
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
async fn skipping_works_with_shuffle() {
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
async fn playback_goes_on_once_something_fits_again() {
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
async fn clearing_the_queue_ends_an_endless_one() {
    let f = Fixture::started().await;
    f.send(&["clear"]).await;
    f.send(&["add", "spotify:track:demo1"]).await;
    f.send(&["play", "0"]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.queue().await.len(), 1);
    assert_eq!(f.engine.gx.snapshot()["endless"], false);
}

fn test_files(dir: &Path) -> Files {
    Files {
        saved: dir.join("queue.gx.json"),
        queue: dir.join("queue.gx-queue.json"),
        plays: dir.join("plays.jsonl"),
        store: dir.join("gx.json"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_that_the_first_beta_set_aside_comes_back() {
    let dir = tempfile::tempdir().unwrap();
    let tx = tokio::sync::mpsc::unbounded_channel().0;
    let mut engine = Engine::new(true, dir.path().join("queue.json"), tx)
        .await
        .unwrap();
    let path = dir.path().join("queue.gx-queue.json");
    let all = {
        let mut player = engine.player.lock().await;
        let entries = player.queue.entries.clone();
        // One song of GX plays, and one was saved in both places.
        let aside = json!({"entries": entries[..2], "current": entries[1].id, "random": true});
        std::fs::write(&path, aside.to_string()).unwrap();
        player.queue.entries.remove(0);
        player.queue.current = Some(entries[2].id);
        entries.iter().map(|entry| entry.id).collect::<Vec<_>>()
    };
    Arc::get_mut(&mut engine).unwrap().gx.files = Some(test_files(dir.path()));
    engine.gx_reunite().await;
    {
        let player = engine.player.lock().await;
        let mut ids: Vec<_> = player.queue.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(player.queue.current, Some(all[2]));
        assert!(player.random);
        ids.sort_unstable();
        assert_eq!(ids, all);
    }
    assert!(!path.exists());
    engine.gx_reunite().await;
    assert_eq!(engine.player.lock().await.queue.entries.len(), all.len());

    // An unreadable backup must survive for manual recovery.
    std::fs::write(&path, b"{").unwrap();
    engine.gx_reunite().await;
    assert_eq!(std::fs::read(&path).unwrap(), b"{");
    assert!(engine.player.lock().await.random);
}

#[tokio::test]
async fn recovered_ids_are_unique_and_the_next_add_cannot_reuse_them() {
    let dir = tempfile::tempdir().unwrap();
    let tx = tokio::sync::mpsc::unbounded_channel().0;
    let mut engine = Engine::new(true, dir.path().join("queue.json"), tx)
        .await
        .unwrap();
    let path = dir.path().join("queue.gx-queue.json");
    Arc::get_mut(&mut engine).unwrap().gx.files = Some(test_files(dir.path()));
    let mut entry = engine.player.lock().await.queue.entries[0].clone();
    entry.id = 5000;
    let aside = json!({"entries": [entry, entry], "current": 9999});
    std::fs::write(&path, aside.to_string()).unwrap();
    engine.gx_reunite().await;

    let mut queue = crate::daemon::queue::Queue::load(&engine.queue_path).unwrap();
    assert_eq!(queue.entries.iter().filter(|e| e.id == entry.id).count(), 1);
    assert_eq!(queue.current, None);
    assert_eq!(queue.add(vec![entry.track], 0).unwrap(), [5001]);
}

#[tokio::test]
async fn failed_session_write_is_retried_without_another_edit() {
    let dir = tempfile::tempdir().unwrap();
    let files = test_files(dir.path());
    let saved = files.saved.clone();
    std::fs::create_dir(&saved).unwrap();
    let mut gx = Gx::new(true, &dir.path().join("queue.json"));
    gx.files = Some(files);
    gx.state().saved.endless = true;
    gx.save();
    assert!(gx.flush().await.is_err());
    std::fs::remove_dir(&saved).unwrap();
    gx.flush().await.unwrap();
    assert!(read_json::<Saved>(&saved).endless);
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_that_fail_are_passed_a_few_times_only() {
    let f = Fixture::started().await;
    for _ in 0..session::MAX_FAILURES {
        let current = f.current().await;
        f.engine.gx_failed(current);
        f.until("next song", async |f: &Fixture| {
            f.current().await != current
        })
        .await;
    }
    let current = f.current().await;
    f.engine.gx_failed(current);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.current().await, current);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_chosen_after_a_failure_is_not_restarted() {
    let mut f = Fixture::started().await;
    f.tasks.shutdown().await;
    f.engine.gx_failed(f.current().await);
    let chosen = f.queue().await[2].0;
    f.send(&["playid", &chosen.to_string()]).await;
    f.send(&["seekcur", "60"]).await;
    f.engine.gx_feed().await.unwrap();
    assert_eq!(f.current().await, Some(chosen));
    assert!(f.engine.playback().await.position_ms >= 60_000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_goes_on_when_the_player_died_but_only_once() {
    let f = Fixture::started().await;
    let current = f.current().await.unwrap();
    f.send(&["pause", "1"]).await;
    f.engine.gx_interrupted(current, 90_000);
    f.engine.gx_failed(Some(current));
    f.until("the same song", async |f: &Fixture| {
        let playback = f.engine.playback().await;
        playback.playing && playback.position_ms >= 90_000
    })
    .await;
    assert_eq!(f.current().await, Some(current));
    f.engine.gx_interrupted(current, 95_000);
    f.engine.gx_failed(Some(current));
    f.until("another song", async |f: &Fixture| {
        f.current().await != Some(current)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_import_draws_the_map_once() {
    let f = Fixture::new().await;
    let mapped = async |maps: u64| {
        f.until("a map", async |f: &Fixture| {
            let state = f.engine.gx.state();
            state.galaxy.is_some() && state.maps >= maps
        })
        .await;
    };
    f.send(&["rspc_gx"]).await;
    mapped(1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    f.send(&["rspc_gx_reload"]).await;
    mapped(2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let state = f.engine.gx.state();
    assert!(state.galaxy.is_some() && state.maps == 2, "{}", state.maps);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_endless_queue_checks_a_map_that_is_there_already() {
    let mut f = Fixture::new().await;
    f.add("1").await;
    f.tasks.shutdown().await;
    f.send(&["rspc_gx_endless", "1"]).await;
    let check = f.engine.gx.prepare.notified();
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
    let plays = f.engine.gx.state().history.as_ref().unwrap().songs()[&key].plays;
    assert_eq!(plays, 1);

    let reply = f.send(&["rspc_gx_stars"]).await;
    let map: serde_json::Value =
        serde_json::from_str(reply.strip_prefix("gx_stars: ").unwrap()).unwrap();
    let stars = map["stars"].as_array().unwrap();
    assert!(stars.len() > 800);
    let regions = View::ALL.map(|view| map["regions"][view.name()].as_array().unwrap().len());
    assert!(regions[0] > 8 && regions.iter().all(|count| *count > 2));
    for star in stars {
        let star: Vec<i32> = serde_json::from_value(star.clone()).unwrap();
        assert_eq!(star.len(), 8);
        assert!(star[..2].iter().all(|v| (-1000..=1000).contains(v)));
        for (region, count) in star[4..].iter().zip(regions) {
            assert!((-1..count as i32).contains(region));
        }
    }
    let gx: serde_json::Value =
        serde_json::from_str(f.send(&["rspc_gx"]).await.strip_prefix("gx: ").unwrap()).unwrap();
    assert_eq!(gx["endless"], true);
    // Picks point at their stars.
    for pick in gx["picks"].as_array().unwrap() {
        let star = &stars[pick["star"].as_u64().unwrap() as usize];
        assert_eq!(star[2] == 1, pick["heard"].as_bool().unwrap());
        assert_eq!(
            star[0],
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
async fn a_failure_in_gx_does_not_stop_the_player() {
    use std::sync::atomic::AtomicU32;
    let f = Fixture::new().await;
    f.engine.gx.state().searching = true;
    let runs = Arc::new(AtomicU32::new(0));
    let part = keep_running(Arc::clone(&f.engine), |engine| {
        let runs = Arc::clone(&runs);
        async move {
            // A lock that is held at that time must not stay closed.
            let _state = engine.gx.state();
            assert!(runs.fetch_add(1, Ordering::Relaxed) > 0, "expected");
        }
    });
    part.await;
    assert_eq!(runs.load(Ordering::Relaxed), 2);
    assert!(!f.engine.gx.state().searching);
    assert!(f.engine.gx.snapshot()["problem"].is_string());
    f.send(&["clear"]).await;
    f.add("5").await;
    assert!(f.engine.gx.snapshot()["problem"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn another_wish_ends_the_search_unless_songs_wait_for_it() {
    let mut f = Fixture::new().await;
    f.tasks.shutdown().await;
    let ends = |asked| {
        let engine = Arc::clone(&f.engine);
        tokio::spawn(async move { engine.gx_moved_on(asked).await })
    };
    let asked = || f.engine.gx.state().asked;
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
async fn clearing_the_queue_wins_against_songs_that_are_being_chosen() {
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
async fn empty_search_backoff_does_not_block_an_explicit_retry() {
    let fixture = Fixture::new().await;
    let galaxy = Galaxy::default();
    let wishes = Wishes::default();
    let searched = HashMap::from([(format!("{wishes:?}"), now())]);
    assert!(
        !fixture
            .engine
            .gx_due((now(), &searched), &galaxy, &wishes, false)
    );
    assert!(
        fixture
            .engine
            .gx_due((now(), &searched), &galaxy, &wishes, true)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_of_a_genre_do_not_wait_for_the_search() {
    let f = Fixture::new().await;
    f.add("1").await;
    let galaxy = f.engine.gx.state().galaxy.clone().unwrap();
    let songs = |galaxy: &Galaxy, text: &str| {
        let mut inputs = Inputs::default();
        inputs.set("sound", text);
        f.engine.gx.choice(galaxy, &Gx::wishes(&inputs), 5)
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
    let wishes = Wishes::default();
    let history = History::default();
    let mut rng = SmallRng::seed_from_u64(42);
    for count in [5, 100, 500] {
        let mut times = Vec::new();
        for _ in 0..11 {
            let ask = picker::Ask {
                wishes: &wishes,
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
                &mut Memory::default(),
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
async fn the_config_sets_the_usual_number_and_whether_plays_are_kept() {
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
        (state.songs(&state.saved.inputs), state.plays)
    };
    assert_eq!(count(&f), (2, 0));
    let track = crate::daemon::catalog::demo_tracks().remove(0);
    f.engine.gx.listened(&track, 60_000, false);
    assert_eq!(count(&f).1, 0);
    f.engine.gx.configure(GxSettings::default());
    f.engine.gx.listened(&track, 60_000, false);
    assert_eq!(count(&f).1, 1);
}
