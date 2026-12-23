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
    async fn started() -> Self {
        let fixture = Self::new().await;
        fixture.send(&["rspc_gx_start"]).await;
        fixture
            .until("start", async |f: &Fixture| {
                f.engine.playback().await.playing && f.upcoming().await >= 9
            })
            .await;
        fixture
    }
    fn planned(&self) -> Vec<Planned> {
        self.engine.gx.state().saved.planned.clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plays_without_end_and_gives_the_old_queue_back() {
    let f = Fixture::new().await;
    f.send(&["play", "1"]).await;
    f.send(&["random", "1"]).await;
    let before = f.queue().await;
    f.send(&["rspc_gx_start"]).await;
    f.until("start", async |f: &Fixture| f.upcoming().await >= 9)
        .await;
    assert!(f.queue().await.iter().all(|(_, planned)| *planned));
    assert!(f.send(&["status"]).await.contains("random: 0"));
    let planned = f.planned();
    let first: Vec<_> = planned
        .iter()
        .take_while(|song| song.batch == planned[0].batch)
        .collect();
    assert_eq!(first.len(), 5);
    assert!(first.iter().any(|song| song.pick.heard));
    assert!(first.iter().any(|song| !song.pick.heard));

    let mut played = HashSet::new();
    for _ in 0..30 {
        // Far enough into the song that moving on is no judgement.
        f.send(&["seekcur", "140"]).await;
        let current = f.current().await.unwrap();
        assert!(played.insert(current));
        f.send(&["next"]).await;
        f.until("more songs", async |f: &Fixture| f.upcoming().await >= 5)
            .await;
    }
    assert!(f.queue().await.len() <= 25);

    let current = f.current().await.unwrap();
    f.send(&["rspc_gx_stop"]).await;
    let restored = f.queue().await;
    let ids: Vec<_> = restored.iter().map(|(id, _)| *id).collect();
    let mut expected: Vec<_> = before.iter().map(|(id, _)| *id).collect();
    expected.insert(2, current);
    assert_eq!(ids, expected);
    assert_eq!(f.current().await, Some(current));
    assert!(f.engine.playback().await.playing);
    assert!(f.send(&["status"]).await.contains("random: 1"));
    f.send(&["next"]).await;
    f.until("the borrowed song leaves", async |f: &Fixture| {
        f.queue().await == before
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_songs_play_before_the_next_choice() {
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
    f.send(&["rspc_gx_stop"]).await;
    let queue = f.queue().await;
    let index = queue.iter().position(|(id, _)| *id == own).unwrap();
    assert_eq!(Some(queue[index - 1].0), f.current().await);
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
async fn skipping_goes_through_the_batch_and_a_new_batch_can_be_requested() {
    let f = Fixture::started().await;
    let batch = |f: &Fixture, id: Option<u32>| {
        let songs = f.planned();
        songs.iter().find(|song| Some(song.id) == id).unwrap().batch
    };
    let first = batch(&f, f.current().await);
    // Skipping says nothing about the rest of the batch.
    for _ in 0..4 {
        f.send(&["next"]).await;
        assert_eq!(batch(&f, f.current().await), first);
    }
    f.send(&["next"]).await;
    assert_ne!(batch(&f, f.current().await), first);
    f.until("more songs", async |f: &Fixture| f.upcoming().await >= 5)
        .await;

    let known: HashSet<_> = f.planned().iter().map(|song| song.id).collect();
    f.send(&["rspc_gx_next"]).await;
    f.until("another batch", async |f: &Fixture| {
        f.current().await.is_some_and(|id| !known.contains(&id))
    })
    .await;
    assert!(f.engine.playback().await.playing);
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_again_during_a_song_leaves_no_stray_songs() {
    let f = Fixture::new().await;
    f.send(&["play", "1"]).await;
    let before = f.queue().await;
    for _ in 0..3 {
        f.send(&["rspc_gx_start"]).await;
        f.until("start", async |f: &Fixture| f.upcoming().await >= 9)
            .await;
        f.send(&["rspc_gx_stop"]).await;
        // Only the song that is playing stays, after the one it interrupted.
        let queue = f.queue().await;
        assert_eq!(queue.len(), before.len() + 1);
        assert_eq!(Some(queue[2].0), f.current().await);
    }
    f.send(&["next"]).await;
    f.until("the borrowed song leaves", async |f: &Fixture| {
        f.queue().await == before
    })
    .await;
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
        f.send(&["rspc_gx_set", "artists", "Nobody Real"]).await;
        f.until("nothing fits", async |f: &Fixture| {
            f.upcoming().await == 0 && f.engine.gx.snapshot()["problem"].is_string()
        })
        .await;
        f.send(&["next"]).await;
        assert!(!f.engine.playback().await.playing);
    };
    run_dry().await;
    f.send(&["rspc_gx_set", "artists", ""]).await;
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
    f.send(&["rspc_gx_set", "artists", ""]).await;
    f.until("songs", async |f: &Fixture| f.upcoming().await >= 5)
        .await;
    assert!(!f.engine.playback().await.playing);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_from_before_a_crash_does_not_come_back_twice() {
    for playing in [false, true] {
        let f = Fixture::new().await;
        f.send(&["play", "1"]).await;
        let before = f.queue().await;
        f.send(&["rspc_gx_start"]).await;
        f.until("start", async |f: &Fixture| f.upcoming().await >= 9)
            .await;
        // The file with the queue was older than the one about GX.
        let aside = f.engine.gx.state().aside.clone().unwrap();
        {
            let mut player = f.engine.player.lock().await;
            let old = aside.entries.clone();
            player.queue.entries.splice(0..0, old);
            if playing {
                player.queue.current = aside.current;
            }
        }
        f.send(&["rspc_gx_stop"]).await;
        let mut queue = f.queue().await;
        if !playing {
            // The song of GX that still plays.
            queue.remove(2);
        }
        assert_eq!(queue, before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_queue_ends_the_session() {
    let f = Fixture::started().await;
    f.send(&["clear"]).await;
    f.send(&["add", "spotify:track:demo1"]).await;
    f.send(&["play", "0"]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.queue().await.len(), 1);
    assert_eq!(f.engine.gx.snapshot()["on"], false);
    f.send(&["rspc_gx_stop"]).await;
    assert_eq!(f.queue().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn songs_that_fail_are_passed_a_few_times_only() {
    let f = Fixture::started().await;
    for _ in 0..MAX_FAILED {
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
const MAX_FAILED: usize = 3;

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
    assert!(map["labels"].as_array().unwrap().len() > 8);
    for star in stars {
        let star: Vec<i32> = serde_json::from_value(star.clone()).unwrap();
        assert_eq!(star.len(), 12);
        assert!(star[..2].iter().all(|v| (-1000..=1000).contains(v)));
        assert!(star[4..].iter().all(|v| (-1..=1000).contains(v)));
        // Only known songs have a place in time.
        assert_eq!(star[2] == 0, star[7] == -1);
    }
    let gx: serde_json::Value =
        serde_json::from_str(f.send(&["rspc_gx"]).await.strip_prefix("gx: ").unwrap()).unwrap();
    assert_eq!(gx["on"], true);
    // Picks point at their stars.
    for pick in gx["picks"].as_array().unwrap() {
        let star = &stars[pick["star"].as_u64().unwrap() as usize];
        assert_eq!(star[2] == 1, pick["heard"].as_bool().unwrap());
        assert_eq!(
            star[0],
            (pick["at"][0].as_f64().unwrap() * 1000.0).round() as i64
        );
    }
    for scale in ["released", "plays", "listeners", "listened", "tempo"] {
        let scale: Vec<i64> = serde_json::from_value(map["scales"][scale].clone()).unwrap();
        assert!(scale.len() == 5 && scale.is_sorted());
    }
    assert_eq!(
        gx["heard"].as_u64().unwrap() + gx["new"].as_u64().unwrap(),
        stars.len() as u64
    );
    drop(f.tasks);
}

#[test]
fn ranks_spread_values_evenly() {
    let (places, quarters) = ranks([Some(5), None, Some(1), Some(9)].into_iter());
    assert_eq!(places, [500, -1, 166, 833]);
    assert_eq!(quarters, [1, 1, 5, 5, 9]);
    assert_eq!(ranks([Some(1), Some(1)].into_iter()).0, [500, 500]);
    assert_eq!(ranks(std::iter::empty()), (vec![], vec![]));
}
