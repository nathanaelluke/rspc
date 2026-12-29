use super::*;
use crate::{daemon::gx::history::folded, model::ArtistRef};

const NOW: i64 = 1_790_000_000;

pub fn track(id: &str, title: &str, artist: &str) -> TrackInfo {
    TrackInfo {
        uri: Some(format!("spotify:track:{id}")),
        name: title.into(),
        artists: vec![artist.into()],
        artist_refs: vec![ArtistRef {
            id: Some(folded(artist)),
            name: artist.into(),
        }],
        release_date: Some("2015".into()),
        duration_ms: 200_000,
        ..Default::default()
    }
}
pub fn remember(store: &mut Store, track: TrackInfo, genre: &str, new: bool) {
    let uri = track.uri.clone().unwrap();
    if new {
        store.found.insert(uri.clone());
    }
    let known = Metadata {
        track: Arc::new(track),
        plays: Some(1000),
        checked: 0,
        tags: Arc::new(vec![(genre.into(), 0.9)]),
        at: None,
    };
    store.songs.insert(uri, known);
}

#[test]
fn known_songs_are_never_offered_as_new() {
    let mut store = Store::default();
    for (id, title, artist) in [
        ("a", "Liked", "One"),
        ("b", "Saved - Remastered", "One"),
        ("c", "Played", "Two"),
        ("d", "Followed", "Two"),
        ("e", "Skipped", "Two"),
        ("f", "Unheard", "Two"),
        ("g", "Unheard (Live)", "Two"),
        ("h", "Unwanted", "Three"),
    ] {
        remember(&mut store, track(id, title, artist), "folk", true);
    }
    store.banned.insert("spotify:artist:three".into());
    let library = GxLibrary {
        liked: vec![track("x", "Liked", "One")],
        saved: vec![track("y", "Saved", "One")],
        ..Default::default()
    };
    let mut history = History::default();
    for (title, ms, skipped) in [("Played", 200_000, false), ("Skipped", 2_000, true)] {
        history
            .add(super::super::history::Play {
                at: 1_700_000_000,
                uri: Some(format!("spotify:track:{}", if skipped { "e" } else { "c" })),
                title: title.into(),
                artist: "Two".into(),
                ms,
                skipped,
            })
            .unwrap();
    }
    let collection = Collection {
        seen: HashSet::from([key("Followed", "Two")]),
        ..Collection::new(library, history)
    };
    let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
    let names = |new: bool| {
        let mut names: Vec<_> = galaxy
            .stars
            .iter()
            .filter(|star| star.heard.is_none() == new)
            .map(|star| star.track.name.as_str())
            .collect();
        names.sort_unstable();
        names
    };
    // Moving on after two seconds does not make a song known.
    assert_eq!(names(true), ["Skipped", "Unheard"]);
    assert_eq!(names(false), ["Liked", "Played", "Saved"]);
    assert_eq!(galaxy.unheard(), 2);
    assert!(galaxy.artist_taste["one"] > galaxy.artist_taste["two"]);
    // Places survive for the next start.
    let again = Galaxy::assemble(&collection, &mut store, NOW);
    let place = |galaxy: &Galaxy| {
        let star = galaxy
            .stars
            .iter()
            .find(|star| star.track.name == "Unheard");
        star.unwrap().at
    };
    assert_eq!(place(&galaxy), place(&again));
}

#[test]
fn all_artists_of_a_song_are_known_artists() {
    let mut store = Store::default();
    let together = |id: &str, artists: &[&str]| {
        let mut song = track(id, id, artists[0]);
        let all = artists.iter().map(|name| track(id, id, name));
        song.artist_refs = all.flat_map(|track| track.artist_refs).collect();
        song.artists = artists.iter().map(|name| (*name).to_owned()).collect();
        song
    };
    for song in [
        together("alone", &["small"]),
        together("guest", &["small", "star"]),
        together("stranger", &["small", "nobody"]),
    ] {
        remember(&mut store, song, "folk", true);
    }
    for (artist, listeners) in [("small", Some(900)), ("star", Some(9_000_000))] {
        let uri = format!("spotify:artist:{artist}");
        store.listeners.insert(uri, listeners);
    }
    let library = GxLibrary {
        liked: vec![track("x", "Liked", "Star")],
        ..Default::default()
    };
    let collection = Collection::new(library, History::default());
    let mut galaxy = Galaxy::assemble(&collection, &mut store, NOW);
    let find = |galaxy: &Galaxy, name: &str| {
        let star = galaxy.stars.iter().find(|star| star.track.name == name);
        star.map(|star| (star.listeners, star.known_artist))
    };
    assert_eq!(find(&galaxy, "alone"), Some((Some(900), false)));
    assert_eq!(find(&galaxy, "guest"), Some((Some(9_000_000), true)));
    assert_eq!(find(&galaxy, "stranger"), Some((None, false)));

    // Newer numbers count without another map.
    store
        .listeners
        .insert("spotify:artist:nobody".into(), Some(5));
    store
        .listeners
        .insert("spotify:artist:small".into(), Some(1200));
    store.songs.get_mut("spotify:track:alone").unwrap().plays = Some(7);
    galaxy.recount(&store);
    assert_eq!(find(&galaxy, "alone"), Some((Some(1200), false)));
    assert_eq!(find(&galaxy, "stranger"), Some((Some(1200), false)));
    let alone = galaxy.stars.iter().find(|star| star.track.name == "alone");
    assert_eq!(alone.unwrap().plays, Some(7));
}

#[test]
fn songs_from_yearly_playlists_are_known() {
    let mut store = Store::default();
    for id in ["a", "b", "c"] {
        remember(&mut store, track(id, id, "One"), "folk", true);
    }
    let library = GxLibrary {
        played: vec![
            (track("x", "a", "One"), Played::In(2022)),
            (track("x", "a", "One"), Played::In(2023)),
            (track("b", "b", "One"), Played::Once),
        ],
        ..Default::default()
    };
    let collection = Collection::new(library, History::default());
    let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
    let heard = |name: &str| {
        let mut stars = galaxy.stars.iter();
        let star = stars.find(|star| star.track.name == name).unwrap();
        star.heard.as_ref()
    };
    let (a, b) = (heard("a").unwrap(), heard("b").unwrap());
    assert!(heard("c").is_none());
    assert_eq!(a.best, BTreeSet::from([2022, 2023]));
    assert_eq!((a.last(), b.last()), (Some(middle(2023)), None));
    assert!(a.taste(NOW) > b.taste(NOW) + 0.3);
}

#[test]
fn own_files_replace_the_stream_and_keep_its_dates() {
    let mut file = track("", "Same", "One");
    file.uri = Some("mpd:music/same.flac".into());
    file.genres = vec!["Folk; Jazz".into()];
    let mut liked = track("a", "Same", "One");
    liked.added_at = chrono::DateTime::from_timestamp(1_600_000_000, 0);
    let library = GxLibrary {
        liked: vec![liked],
        saved: vec![file],
        ..Default::default()
    };
    let collection = Collection::new(library, History::default());
    let (track, listened) = &collection.heard[&key("Same", "One")];
    assert!(is_local(track) && listened.liked);
    assert_eq!(listened.added, Some(1_600_000_000));
    let galaxy = Galaxy::assemble(&collection, &mut Store::default(), NOW);
    let tags: Vec<_> = galaxy.stars[0]
        .tags
        .iter()
        .map(|(tag, _)| tag.as_str())
        .collect();
    assert_eq!(tags, ["folk", "jazz"]);
}

#[test]
fn genreless_songs_placed_by_playlists() {
    let mut store = Store::default();
    let mut tracks = Vec::new();
    for i in 0..40 {
        let genre = ["folk", "metal"][i % 2];
        let track = track(
            &i.to_string(),
            &format!("{i}"),
            &format!("{genre} {}", i / 8),
        );
        remember(&mut store, track.clone(), genre, false);
        tracks.push(track);
    }
    for uri in ["spotify:track:0", "spotify:track:1", "spotify:track:2"] {
        store.songs.get_mut(uri).unwrap().tags = Tags::default();
    }
    let list = [2, 4, 6, 20, 22].map(|i| format!("spotify:track:{i}"));
    store.add_list(list.to_vec());
    let library = GxLibrary {
        liked: tracks,
        ..Default::default()
    };
    let collection = Collection::new(library, History::default());
    let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
    let spot = |i: usize| {
        let mut stars = galaxy.stars.iter();
        &stars.find(|s| s.track.name == i.to_string()).unwrap().spot
    };
    // By their artists, and by a list.
    for (i, folk, metal) in [(0, 10, 11), (1, 11, 10), (2, 30, 31)] {
        let (same, other) = (
            spot(i).similarity(spot(folk)),
            spot(i).similarity(spot(metal)),
        );
        assert!(same > other + 0.1, "{i}: {same} {other}");
    }
}

#[test]
fn audiobooks_excluded_genreless_music_kept() {
    let mut store = Store::default();
    remember(&mut store, track("0", "Tune", "Known"), "folk", true);
    for (id, artist, related) in [
        ("1", "Reader", vec!["other reader"]),
        ("2", "Obscure", vec!["other reader", "known"]),
        ("3", "Alone", vec![]),
        ("4", "Unknown", vec!["known"]),
        ("5", "Pending", vec![]),
    ] {
        remember(&mut store, track(id, artist, artist), "", true);
        let song = format!("spotify:track:{id}");
        let known = store.songs.get_mut(&song).unwrap();
        known.tags = Tags::default();
        // Missing descriptors do not tell us that a track lacks genres.
        if artist == "Pending" {
            known.plays = None;
        } else {
            known.checked = NOW;
        }
        let uri = |name: &str| format!("spotify:artist:{}", folded(name));
        let related = related.into_iter().map(uri).collect();
        store.related.insert(uri(artist), related);
    }
    store.related.remove("spotify:artist:unknown");
    let collection = Collection::new(GxLibrary::default(), History::default());
    let galaxy = Galaxy::assemble(&collection, &mut store, NOW);
    let names: Vec<_> = galaxy.stars.iter().map(|s| s.track.name.as_str()).collect();
    assert_eq!(names, ["Obscure", "Pending", "Tune", "Unknown"]);
}

#[test]
fn recent_signs_count_more_and_skips_never_count() {
    let heard = |ages: &[i64], skipped: bool| {
        let mut history = History::default();
        for age in ages {
            let play = super::super::history::Play {
                at: NOW - age * 30 * 86_400,
                uri: None,
                title: "A".into(),
                artist: "B".into(),
                ms: 100_000,
                skipped,
            };
            history.add(play).unwrap();
        }
        KnownSong {
            listening: history.songs()[&key("A", "B")].clone(),
            ..Default::default()
        }
    };
    let taste = |ages: &[i64], skipped| heard(ages, skipped).taste(NOW);
    assert!(taste(&[1, 1], false) > taste(&[1], false));
    assert!(taste(&[1], false) > taste(&[30], false) + 0.3);
    assert!(taste(&[30], false) > KnownSong::default().taste(NOW));
    assert_eq!(taste(&[0, 0, 0], true), KnownSong::default().taste(NOW));
}

#[test]
fn stores_of_older_versions_are_discarded() {
    let old: Store = serde_json::from_str(r#"{"explored":5}"#).unwrap();
    let store = old.current();
    assert_eq!(store.explored, 0);
    let mut again: Store = serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
    again.explored = 7;
    assert_eq!(again.current().explored, 7);
}

#[test]
fn initial_map_only_shows_familiar_songs_and_leaves_positions_for_the_full_map() {
    let mut store = Store::default();
    let liked = track("a", "Liked", "One");
    remember(&mut store, liked.clone(), "folk", false);
    remember(&mut store, track("b", "Suggestion", "Two"), "rock", true);
    let library = GxLibrary {
        liked: vec![liked],
        ..Default::default()
    };
    let initial = Galaxy::initial(&library, &History::default(), &store, NOW);
    assert_eq!(initial.stars.len(), 1);
    assert_eq!(initial.unheard(), 0);
    assert!(store.songs.values().all(|song| song.at.is_none()));
    let full = Galaxy::assemble(
        &Collection::new(library, History::default()),
        &mut store,
        NOW,
    );
    assert_eq!(full.stars.len(), 2);
    assert_eq!(full.unheard(), 1);
    assert!(store.songs.values().all(|song| song.at.is_some()));
}

#[test]
fn songs_that_older_versions_found_are_kept() {
    let old = r#"{"found": {"a": "Artist", "b": {"Near": {"title": "A", "steps": 1}}}}"#;
    let store: Store = serde_json::from_str(old).unwrap();
    assert_eq!(store.found, HashSet::from(["a".into(), "b".into()]));
    let saved = serde_json::to_string(&store).unwrap();
    assert_eq!(
        serde_json::from_str::<Store>(&saved).unwrap().found.len(),
        2
    );
}
