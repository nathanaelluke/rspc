use super::super::{
    criteria::read,
    galaxy::{Collection, KnownSong, Store, tests as fixtures},
    history::Play,
    vibe::VibeResult,
};
use super::*;
use crate::gx::Inputs;
use rand::{SeedableRng, rngs::SmallRng};
use std::sync::Arc;

const NOW: i64 = 1_790_000_000;
const GENRES: [&str; 6] = ["folk", "house", "jazz", "metal", "opera", "trap"];

/// 60 songs per genre: every second one is known.
fn galaxy() -> Galaxy {
    let mut store = Store::default();
    let mut heard: HashMap<String, (TrackInfo, KnownSong)> = HashMap::new();
    for i in 0..360 {
        let genre = GENRES[i % 6];
        let known = i / 6 % 2 == 0;
        // New songs: half by artists with known songs, half by others.
        let artist = if known {
            format!("{genre} {}", i / 12 % 15)
        } else if i / 12 % 2 == 0 {
            format!("{genre} {}", i / 24 % 15)
        } else {
            format!("other {genre} {}", i / 24 % 15)
        };
        let title = format!("Song {i}");
        let mut track = fixtures::track(&i.to_string(), &title, &artist);
        track.release_date = Some((1980 + i % 40).to_string());
        fixtures::remember(&mut store, track.clone(), genre, !known);
        let entry = store.songs.get_mut(track.uri.as_ref().unwrap()).unwrap();
        entry.plays = Some((i as u64 + 1) * 10_000);
        if known {
            let added = Some(1_600_000_000 + i as i64 * 10 * DAY);
            heard.insert(
                super::super::history::key(&title, &artist),
                (
                    track,
                    KnownSong {
                        liked: true,
                        added,
                        ..Default::default()
                    },
                ),
            );
        }
    }
    let collection = Collection {
        heard,
        ..Default::default()
    };
    Galaxy::assemble(&collection, &mut store, NOW)
}
fn star<'a>(galaxy: &'a Galaxy, pick: &TrackInfo) -> &'a Star {
    galaxy
        .stars
        .iter()
        .find(|star| star.track.uri.as_ref() == pick.uri.as_ref())
        .unwrap()
}
fn criteria(set: &[(&str, &str)]) -> Criteria {
    let mut inputs = Inputs::default();
    for (name, value) in set {
        assert!(inputs.set(name, value));
    }
    let (criteria, problems) = read(&inputs, chrono::DateTime::from_timestamp(NOW, 0).unwrap());
    assert!(problems.is_empty(), "{problems:?}");
    criteria
}
fn batches(galaxy: &Galaxy, criteria: &Criteria, count: usize) -> Vec<Batch> {
    seeded(galaxy, criteria, count, 3)
}
fn seeded(galaxy: &Galaxy, criteria: &Criteria, count: usize, seed: u64) -> Vec<Batch> {
    let mut memory = PickHistory::default();
    let mut rng = SmallRng::seed_from_u64(seed);
    (0..count)
        .filter_map(|_| {
            let history = History::default();
            five(galaxy, criteria, &history, &mut memory, &mut rng)
        })
        .collect()
}
fn five(
    galaxy: &Galaxy,
    criteria: &Criteria,
    history: &History,
    memory: &mut PickHistory,
    rng: &mut SmallRng,
) -> Option<Batch> {
    let ask = BatchRequest {
        criteria,
        count: 5,
        repeat: true,
        without: &HashSet::new(),
        artists: &[],
        center: None,
        flow: false,
    };
    next_batch(galaxy, &ask, history, memory, NOW, rng)
}
fn genre<'a>(galaxy: &'a Galaxy, batch: &Batch) -> &'a str {
    &star(galaxy, &batch.tracks[0]).tags[0].0
}
fn share(batches: &[Batch], what: impl Fn(&TrackInfo) -> bool) -> f32 {
    let picks: Vec<_> = batches.iter().flat_map(|batch| &batch.tracks).collect();
    picks.iter().filter(|pick| what(pick)).count() as f32 / picks.len() as f32
}

#[test]
fn default_batches_mix_known_and_new_similar_songs() {
    let galaxy = galaxy();
    let batches = batches(&galaxy, &Criteria::default(), 20);
    assert_eq!(batches.len(), 20);
    let mut genres = HashSet::new();
    let mut familiar = 0;
    let mut seen = HashSet::new();
    for batch in &batches {
        assert_eq!(batch.tracks.len(), 5);
        let stars: Vec<_> = batch
            .tracks
            .iter()
            .map(|pick| star(&galaxy, pick))
            .collect();
        assert!(
            stars
                .iter()
                .all(|star| star.tags[0].0 == genre(&galaxy, batch)),
            "{batch:?}"
        );
        genres.insert(genre(&galaxy, batch));
        familiar += usize::from(star(&galaxy, &batch.tracks[0]).heard.is_some());
        let artists: HashSet<_> = stars.iter().map(|star| &star.artist).collect();
        assert_eq!(artists.len(), 5);
        for star in stars {
            assert!(seen.insert(star.key.clone()), "{} repeats", star.key);
        }
    }
    assert_eq!(genres.len(), 6);
    // Once the familiar songs of a genre are used up, a new one may begin.
    // Rounding differs between systems, and so does whether that happens.
    assert!(familiar >= 19, "{familiar}");
    assert!((share(&batches, |pick| star(&galaxy, pick).heard.is_some()) - 0.5).abs() < 0.03);
}

#[test]
fn long_lists_stay_similar_and_can_be_continued() {
    let galaxy = galaxy();
    let everything = Criteria::default();
    for seed in 0..5 {
        let mut memory = PickHistory::default();
        let mut rng = SmallRng::seed_from_u64(seed);
        let mut without = HashSet::new();
        let mut center: Option<String> = None;
        let mut artists = Vec::new();
        for count in [15, 5] {
            let ask = BatchRequest {
                criteria: &everything,
                count,
                repeat: false,
                without: &without,
                artists: &[],
                center: center.as_deref(),
                flow: false,
            };
            let history = History::default();
            let batch = next_batch(&galaxy, &ask, &history, &mut memory, NOW, &mut rng);
            let batch = batch.unwrap();
            assert_eq!(batch.tracks.len(), count);
            assert_eq!(center.get_or_insert(batch.center.clone()), &batch.center);
            for pick in &batch.tracks {
                let star = star(&galaxy, pick);
                assert_eq!(star.tags[0].0, genre(&galaxy, &batch));
                assert!(without.insert(pick.uri.clone().unwrap()));
                artists.push(star.artist.clone());
            }
        }
        for near in artists[..15].windows(ARTIST_GAP) {
            assert_eq!(near.iter().collect::<HashSet<_>>().len(), ARTIST_GAP);
        }
    }
}

#[test]
fn excluded_words_are_never_picked() {
    let mut galaxy = galaxy();
    for (i, star) in galaxy.stars.iter_mut().enumerate() {
        if i % 9 == 0 {
            Arc::make_mut(&mut star.track).name.push_str(" (Remix)");
        }
        Arc::make_mut(&mut star.tags).push((["sad", "happy"][i % 2].into(), 0.4));
    }
    galaxy.words =
        super::super::space::Vocabulary::new(galaxy.stars.iter().map(|star| star.tags.as_slice()));
    for (text, wrong) in [
        ("no folk, no remixes", ["folk", "folk"]),
        ("sad but not jazz or metal", ["jazz", "metal"]),
        ("but not Opera 4", ["opera4", "opera4"]),
    ] {
        let batches = batches(&galaxy, &criteria(&[("sound", text)]), 12);
        assert_eq!(batches.len(), 12, "{text}");
        for pick in batches.iter().flat_map(|batch| &batch.tracks) {
            let star = star(&galaxy, pick);
            assert!(
                !wrong.contains(&star.tags[0].0.as_str()),
                "{text}: {star:?}"
            );
            assert!(!wrong.contains(&star.artist.as_str()), "{text}: {star:?}");
            assert!(!text.contains("remixes") || !star.track.name.contains("Remix"));
            assert!(!text.contains("sad") || star.tags[1].0 == "sad");
        }
    }
    // Both words count, and in any order.
    for batch in batches(
        &galaxy,
        &criteria(&[("sound", "something jazzy and sad")]),
        4,
    ) {
        for pick in &batch.tracks {
            let star = star(&galaxy, pick);
            assert_eq!(
                (star.tags[0].0.as_str(), star.tags[1].0.as_str()),
                ("jazz", "sad")
            );
        }
    }
    let typed = criteria(&[("sound", "sad, xqzwv")]);
    assert_eq!(Filter::new(&galaxy, &typed).unknown(&galaxy), Some("xqzwv"));
}

#[test]
fn hits_are_rare_unless_requested() {
    let mut galaxy = galaxy();
    for (i, star) in galaxy.stars.iter_mut().enumerate() {
        star.plays = Some([2_000_000, 1_500_000_000][i / 6 % 4 / 2]);
    }
    let hits = |criteria: &Criteria| {
        share(&batches(&galaxy, criteria, 10), |pick| {
            star(&galaxy, pick).plays.unwrap() > 1_000_000_000
        })
    };
    let new = hits(&criteria(&[("heard", "none")]));
    assert!(new < 0.25, "{new}");
    assert_eq!(
        hits(&criteria(&[("heard", "none"), ("plays", "hits")])),
        1.0
    );
}

#[test]
fn consecutive_batches_rarely_share_a_genre() {
    let galaxy = galaxy();
    // One run says little: rounding differs between processors, and with it
    // every choice that follows. Blind choice would repeat 16 times.
    let repeats: usize = (0..5)
        .map(|seed| {
            seeded(&galaxy, &Criteria::default(), 20, seed)
                .windows(2)
                .filter(|pair| genre(&galaxy, &pair[0]) == genre(&galaxy, &pair[1]))
                .count()
        })
        .sum();
    assert!(repeats <= 12, "{repeats}");
}

#[test]
fn shares_of_zero_and_all_are_strict() {
    let galaxy = galaxy();
    for (share, heard) in [("none", false), ("all", true)] {
        let criteria = criteria(&[("sound", "jazz"), ("plays", "to 400k"), ("heard", share)]);
        let filter = Filter::new(&galaxy, &criteria);
        let fitting = |star: &&Star| filter.allows(star) && star.heard.is_some() == heard;
        let most = galaxy.stars.iter().filter(fitting).count();
        assert!((1..5).contains(&most), "{most}");
        for batch in batches(&galaxy, &criteria, 4) {
            assert_eq!(batch.tracks.len(), most);
            assert!(
                batch
                    .tracks
                    .iter()
                    .all(|pick| star(&galaxy, pick).heard.is_some() == heard)
            );
        }
    }
    let criteria = criteria(&[("sound", "jazz"), ("heard", "none"), ("known", "none")]);
    for batch in batches(&galaxy, &criteria, 8) {
        for pick in &batch.tracks {
            assert!(star(&galaxy, pick).artist.starts_with("other"));
        }
    }
}

#[test]
fn shares_are_kept_exactly() {
    let galaxy = galaxy();
    for (text, expected) in [("none", 0.0), ("20", 0.2), ("70%", 0.7), ("all", 1.0)] {
        let batches = batches(&galaxy, &criteria(&[("heard", text)]), 12);
        let heard = share(&batches, |pick| star(&galaxy, pick).heard.is_some());
        assert!((heard - expected).abs() < 0.02, "{text}: {heard}");
    }
    // The same for artists, with songs that the user knows and without.
    let known = |pick: &TrackInfo| star(&galaxy, pick).known_artist;
    for (artists, songs, by_known, heard) in [
        ("none", "none", 0.0, 0.0),
        ("all", "none", 1.0, 0.0),
        ("none", "", 0.0, 0.0),
        ("30", "", 0.3, 0.2),
        ("60%", "", 0.6, 0.4),
        ("all", "", 1.0, 0.5),
        ("60%", "20%", 0.6, 0.2),
        ("all", "all", 1.0, 1.0),
        ("", "", 0.75, 0.5),
    ] {
        let batches = batches(
            &galaxy,
            &criteria(&[("known", artists), ("heard", songs)]),
            12,
        );
        let shares = [
            share(&batches, known),
            share(&batches, |pick| star(&galaxy, pick).heard.is_some()),
        ];
        for (share, expected) in shares.into_iter().zip([by_known, heard]) {
            assert!(
                (share - expected).abs() < 0.04,
                "{artists}, {songs}: {shares:?}"
            );
        }
    }
    let never = criteria(&[("known", "none"), ("heard", "all")]);
    assert!(batches(&galaxy, &never, 1).is_empty());
}

#[test]
fn typed_limits_hold_for_every_pick() {
    let galaxy = galaxy();
    type Check = fn(&Star) -> bool;
    let checks: [(&str, &str, Check); 4] = [
        ("sound", "folk, jazz", |s| {
            ["folk", "jazz"].contains(&s.tags[0].0.as_str())
        }),
        ("released", "90s", |s| {
            s.year.is_some_and(|y| (1990..2000).contains(&y))
        }),
        ("plays", "under 1m", |s| s.plays.unwrap() <= 1_000_000),
        ("plays", "over 2m", |s| s.plays.unwrap() >= 2_000_000),
    ];
    for (name, text, check) in checks {
        let batches = batches(&galaxy, &criteria(&[(name, text)]), 6);
        assert_eq!(batches.len(), 6, "{name}");
        for pick in batches.iter().flat_map(|batch| &batch.tracks) {
            assert!(check(star(&galaxy, pick)), "{name} {text}: {pick:?}");
        }
    }
}

#[test]
fn vibe_can_name_an_artist() {
    let galaxy = galaxy();
    let by = |pick: &TrackInfo| star(&galaxy, pick).artist == "opera4";
    for text in ["Opera 4", "the OPERA-4"] {
        let opera = batches(&galaxy, &criteria(&[("sound", text)]), 3);
        assert_eq!(opera.len(), 3);
        assert!(opera.iter().all(|batch| genre(&galaxy, batch) == "opera"));
        assert!(share(&opera, by) > 0.1, "{text}");
    }
    assert_eq!(
        batches(&galaxy, &criteria(&[("sound", "Nobody Real")]), 1),
        []
    );
    // Next to a genre, both have their turn.
    let both = batches(&galaxy, &criteria(&[("sound", "Opera 4, folk")]), 12);
    let names: HashSet<_> = both.iter().map(|batch| genre(&galaxy, batch)).collect();
    assert_eq!(names, HashSet::from(["opera", "folk"]));
}

#[test]
fn vibe_can_match_search_results() {
    let mut galaxy = galaxy();
    let metal = galaxy.stars.iter().filter(|star| star.tags[0].0 == "metal");
    let about = VibeResult {
        artist: None,
        means: None,
        songs: metal.step_by(4).map(|star| star.key.clone()).collect(),
    };
    let some = about.songs.clone();
    galaxy.about.insert("night drive".into(), about);
    let found = batches(&galaxy, &criteria(&[("sound", "Night  Drive")]), 4);
    let picks: Vec<_> = found.iter().flat_map(|batch| &batch.tracks).collect();
    assert_eq!(picks.len(), 20);
    assert!(
        picks
            .iter()
            .all(|pick| star(&galaxy, pick).tags[0].0 == "metal")
    );
    // Others that are just like them fit as well.
    assert!(
        picks
            .iter()
            .any(|pick| !some.contains(&star(&galaxy, pick).key))
    );
}

#[test]
fn picker_handles_small_and_empty_pools() {
    let galaxy = galaxy();
    let small = criteria(&[
        ("sound", "folk"),
        ("released", "1980-1999"),
        ("heard", "all"),
    ]);
    let repeated = batches(&galaxy, &small, 30);
    assert_eq!(repeated.len(), 30);
    // In turns, and not some of them again and again.
    let filter = Filter::new(&galaxy, &small);
    let fits = |star: &&Star| star.heard.is_some() && filter.allows(star);
    let songs = galaxy.stars.iter().filter(fits).count();
    assert!((11..25).contains(&songs), "{songs}");
    let picks: Vec<_> = repeated.iter().flat_map(|b| &b.tracks).collect();
    for (at, pick) in picks.iter().enumerate() {
        let recent = &picks[at.saturating_sub(songs / 3)..at];
        assert!(!recent.iter().any(|p| p.uri == pick.uri), "{at}");
    }
    assert!(batches(&galaxy, &criteria(&[("sound", "polka")]), 1).is_empty());
    assert!(batches(&Galaxy::default(), &Criteria::default(), 1).is_empty());
    // Unknown numbers do not pass a limit.
    assert!(batches(&galaxy, &criteria(&[("listeners", "niche")]), 1).is_empty());
    let mut unknown = galaxy.clone();
    unknown.stars.iter_mut().for_each(|star| star.plays = None);
    assert!(batches(&unknown, &criteria(&[("plays", "to 10k")]), 1).is_empty());
    // Spotify hides small ones, which is not the same.
    let mut hidden = galaxy.clone();
    hidden
        .stars
        .iter_mut()
        .for_each(|star| star.plays = Some(0));
    for (text, fits) in [
        ("-1000", true),
        ("0-5k", true),
        ("under 10k", true),
        // From 1,000 on.
        ("1-5k", false),
        ("2k-", false),
        ("", true),
    ] {
        let found = batches(&hidden, &criteria(&[("plays", text)]), 1);
        assert_eq!(!found.is_empty(), fits, "{text}");
    }
}

#[test]
fn recently_played_songs_are_not_picked() {
    let galaxy = galaxy();
    let mut history = History::default();
    for star in galaxy.stars.iter().filter(|star| star.tags[0].0 == "folk") {
        history
            .add(Play {
                at: NOW - DAY,
                uri: star.track.uri.clone(),
                title: star.track.name.clone(),
                artist: star.track.artists[0].clone(),
                ms: 200_000,
                skipped: false,
            })
            .unwrap();
    }
    let mut memory = PickHistory::default();
    let mut rng = SmallRng::seed_from_u64(1);
    for _ in 0..20 {
        let anything = Criteria::default();
        let batch = five(&galaxy, &anything, &history, &mut memory, &mut rng).unwrap();
        assert_ne!(genre(&galaxy, &batch), "folk");
    }
    let folk = criteria(&[("sound", "folk"), ("heard", "none")]);
    let batch = five(&galaxy, &folk, &history, &mut memory, &mut rng);
    assert!(batch.is_none());
}

#[test]
fn skipped_songs_may_come_back_later() {
    let galaxy = galaxy();
    let mut history = History::default();
    let new = |star: &&Star| star.heard.is_none() && star.tags[0].0 == "folk";
    for star in galaxy.stars.iter().filter(new) {
        let play = Play {
            at: NOW - DAY,
            uri: star.track.uri.clone(),
            title: star.track.name.clone(),
            artist: star.track.artists[0].clone(),
            ms: 5_000,
            skipped: true,
        };
        history.add(play).unwrap();
    }
    let criteria = criteria(&[("sound", "folk"), ("heard", "none")]);
    let mut rng = SmallRng::seed_from_u64(1);
    let mut memory = PickHistory::default();
    let batch = five(&galaxy, &criteria, &history, &mut memory, &mut rng);
    assert!(
        batch
            .unwrap()
            .tracks
            .iter()
            .all(|pick| !star(&galaxy, pick).heard.is_some())
    );
}

#[test]
fn new_songs_cover_all_artist_sizes() {
    let mut galaxy = galaxy();
    // Most of what is there is popular, as in what Spotify offers.
    for (i, star) in galaxy.stars.iter_mut().enumerate() {
        star.listeners = Some([20_000, 700_000, 9_000_000, 30_000_000][i % 4]);
    }
    let sizes = |batches: &[Batch]| {
        let mut count = [0.0; 3];
        for pick in batches.iter().flat_map(|batch| &batch.tracks) {
            if !star(&galaxy, pick).heard.is_some() {
                count[artist_size(star(&galaxy, pick).listeners.unwrap())] += 1.0;
            }
        }
        let all: f32 = count.iter().sum();
        count.map(|n| n / all)
    };
    let mixed = sizes(&batches(&galaxy, &Criteria::default(), 16));
    for (found, share) in mixed.iter().zip(SIZE_SHARES) {
        assert!((found - share).abs() < 0.12, "{mixed:?}");
    }
    let niche = criteria(&[("listeners", "niche")]);
    assert_eq!(sizes(&batches(&galaxy, &niche, 8)), [1.0, 0.0, 0.0]);
}

#[test]
fn known_artists_do_not_dominate_small_selections() {
    let mut galaxy = galaxy();
    // Only trap has known songs and artists small enough.
    for star in &mut galaxy.stars {
        let known = galaxy.artist_taste.contains_key(&star.artist);
        let small = star.tags[0].0 == "trap" || star.tags[0].0 == "jazz" && !known;
        star.listeners = Some(if small { 5_000 } else { 5_000_000 });
    }
    let small = [("listeners", "-10k"), ("sound", "jazz, trap")];
    let mut jazz = false;
    for seed in 0..5 {
        for batch in seeded(&galaxy, &criteria(&small), 2, seed) {
            let mut picks = batch.tracks.iter().map(|pick| star(&galaxy, pick));
            jazz |= genre(&galaxy, &batch) == "jazz";
            assert!(
                picks.all(|star| star.tags[0].0 == genre(&galaxy, &batch)),
                "{batch:?}"
            );
        }
        // A share that was typed holds all the same.
        let typed = criteria(&[small[0], small[1], ("heard", "all")]);
        let batches = seeded(&galaxy, &typed, 2, seed);
        assert!(
            batches
                .iter()
                .flat_map(|batch| &batch.tracks)
                .all(|pick| star(&galaxy, pick).heard.is_some())
        );
    }
    assert!(jazz);
}
