//! An invented library, for demo mode and tests.
use super::{
    galaxy::{Collection, Galaxy, Known, Origin, Store},
    history::{History, Play},
    now,
};
use crate::{
    daemon::catalog::GxLibrary,
    model::{ArtistRef, TrackInfo},
};
use rand::{RngExt, SeedableRng, rngs::SmallRng};
use std::collections::HashSet;

/// Each region with the tags that its songs may have besides the first. Regions
/// that follow each other have songs in common.
const REGIONS: &[(&str, &[&str])] = &[
    (
        "indie folk",
        &["folk", "singer-songwriter", "acoustic", "calm", "folk pop"],
    ),
    (
        "country",
        &["americana", "roots rock", "country rock", "nostalgia"],
    ),
    (
        "classic rock",
        &["rock", "soft rock", "rock and roll", "energetic"],
    ),
    ("metal", &["hard rock", "rock", "fast", "dark"]),
    (
        "shoegaze",
        &["dream pop", "indie rock", "ethereal", "moody"],
    ),
    (
        "indie pop",
        &["indie", "electropop", "pop", "happy", "alternative pop"],
    ),
    (
        "house",
        &["electro", "dance", "club", "deep house", "energetic"],
    ),
    (
        "hip hop",
        &["rap", "beats", "trap", "pump up", "alternative hip hop"],
    ),
    (
        "chill beats",
        &["downtempo", "electronica", "chill", "beats", "rain"],
    ),
    (
        "ambient",
        &["new age", "minimalism", "calm", "ethereal", "tranquil"],
    ),
    (
        "classical piano",
        &["classical", "minimalism", "quiet", "gentle"],
    ),
    (
        "soundtrack",
        &["orchestral", "symphony", "epic", "classical"],
    ),
    (
        "jazz",
        &["swing music", "big band", "lounge", "classy", "smooth jazz"],
    ),
    ("soul", &["motown", "soul funk", "soulful", "jazz blues"]),
];
const FIRST: &[&str] = &[
    "Paper", "Northern", "Slow", "Glass", "Second", "Hollow", "Golden", "Quiet", "Electric",
    "Distant", "Velvet", "Empty", "Silver", "Broken", "Summer", "Midnight", "Wooden", "Early",
];
const LAST: &[&str] = &[
    "Harbor",
    "Lanterns",
    "Weather",
    "Rooms",
    "Orchard",
    "Signals",
    "Avenue",
    "Satellites",
    "Rivers",
    "Letters",
    "Machines",
    "Garden",
    "Mirrors",
    "Coastline",
    "Engines",
    "Parade",
    "Winter",
    "Horses",
    "Static",
];

pub fn galaxy() -> (Galaxy, History) {
    // Every test needs it, and drawing takes long without optimization.
    #[cfg(test)]
    {
        static ONCE: std::sync::OnceLock<(Galaxy, History)> = std::sync::OnceLock::new();
        ONCE.get_or_init(invent).clone()
    }
    #[cfg(not(test))]
    invent()
}

fn invent() -> (Galaxy, History) {
    let mut rng = SmallRng::seed_from_u64(42);
    let mut store = Store::default();
    let mut library = GxLibrary::default();
    let mut history = History::default();
    let word = |words: &[&'static str], rng: &mut SmallRng| words[rng.random_range(0..words.len())];
    let end = now();
    for (region, (genre, others)) in REGIONS.iter().enumerate() {
        let artists: Vec<_> = (0..16)
            .map(|i| {
                let name = format!("{} {}", word(FIRST, &mut rng), word(LAST, &mut rng));
                let listeners = 10_f32.powf(rng.random_range(3.0..7.5)) as u64;
                (format!("demo{region}x{i}"), name, listeners)
            })
            .collect();
        for index in 0..rng.random_range(70..160) {
            let id = format!("demo{region}y{index}");
            let new = rng.random_range(0..5) < 2;
            // Later artists only have new songs, so nobody knows them yet.
            let artist = &artists[rng.random_range(if new { 4..16 } else { 0..10 })];
            let mut tags = vec![((*genre).to_owned(), rng.random_range(0.75..0.98))];
            for tag in *others {
                if rng.random_range(0..10) < 5 {
                    tags.push(((*tag).to_owned(), rng.random_range(0.3..0.9)));
                }
            }
            if rng.random_range(0..10) < 5 {
                let step = [1, 1, REGIONS.len() - 1, 3][rng.random_range(0..4)];
                let (genre, others) = REGIONS[(region + step) % REGIONS.len()];
                tags[0].1 = rng.random_range(0.5..0.9);
                tags.push((genre.to_owned(), rng.random_range(0.2..0.7)));
                tags.push((
                    word(others, &mut rng).to_owned(),
                    rng.random_range(0.3..0.9),
                ));
            }
            let mut seen = HashSet::new();
            tags.retain(|(tag, _)| seen.insert(tag.clone()));
            let track = TrackInfo {
                uri: Some(format!("spotify:track:{id}")),
                id: Some(id),
                name: match rng.random_range(0..3) {
                    0 => word(LAST, &mut rng).to_owned(),
                    1 => format!("{} {}", word(FIRST, &mut rng), word(LAST, &mut rng)),
                    _ => format!("{} for {}", word(LAST, &mut rng), word(LAST, &mut rng)),
                },
                artists: vec![artist.1.clone()],
                artist_refs: vec![ArtistRef {
                    id: Some(artist.0.clone()),
                    name: artist.1.clone(),
                }],
                album: format!("{} {}", word(FIRST, &mut rng), word(LAST, &mut rng)),
                release_date: Some(rng.random_range(1968..2026).to_string()),
                duration_ms: rng.random_range(130_000..330_000),
                added_at: chrono::DateTime::from_timestamp(
                    end - rng.random_range(0..6 * 365 * 24 * 3600),
                    0,
                ),
                ..Default::default()
            };
            store
                .listeners
                .insert(format!("spotify:artist:{}", artist.0), Some(artist.2));
            let uri = track.uri.clone().unwrap_or_default();
            store.songs.insert(
                uri.clone(),
                Known {
                    track: track.clone(),
                    plays: Some((artist.2 as f32 * rng.random_range(0.2..30.0)) as u64),
                    tags,
                    tempo: Some(rng.random_range(70.0..170.0)),
                    at: None,
                },
            );
            if new {
                let origin = if rng.random_range(0..2) == 0 {
                    Origin::Related {
                        artist: artists[rng.random_range(0..4)].1.clone(),
                        steps: rng.random_range(1..3),
                    }
                } else {
                    Origin::Near {
                        steps: rng.random_range(1..3),
                        title: format!("{} {}", word(FIRST, &mut rng), word(LAST, &mut rng)),
                    }
                };
                store.found.insert(uri, origin);
                continue;
            }
            let added = track.added_at.map_or(end, |at| at.timestamp());
            for _ in 0..rng.random_range(0..9_u32).saturating_sub(3) {
                let play = Play {
                    at: rng.random_range(added..=end),
                    uri: Some(uri.clone()),
                    title: track.name.clone(),
                    artist: artist.1.clone(),
                    ms: 180_000,
                    skipped: false,
                };
                // Nothing is written without a file.
                let _ = history.add(play);
            }
            if rng.random_range(0..2) == 0 {
                library.liked.push(track);
            } else {
                library.saved.push(track);
            }
        }
    }
    let collection = Collection::new(library, history);
    let galaxy = Galaxy::assemble(&collection, &mut store, end);
    (galaxy, collection.history)
}
