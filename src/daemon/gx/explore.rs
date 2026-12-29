//! Finds songs the user has not heard yet. Each step starts from known songs,
//! asks Spotify for similar ones, and stores the results locally.
mod lookup;
mod maintenance;
mod seeds;

use super::{
    criteria::Criteria,
    galaxy::{Galaxy, Metadata, Origin, Store, artist_uri, artist_uris},
    picker::Filter,
};
use crate::{daemon::catalog::Catalog, spotify::discovery as discover};
use anyhow::Result;
use futures::{StreamExt, stream};
use rand::{Rng, seq::SliceRandom};
use seeds::{SeedRequest, choose_artists, follow_up, matching_seeds};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub use lookup::{WEEK, is_known, look_up};
pub use maintenance::{drop_unused_metadata, refresh, trim};
pub use seeds::Recommendations;

const MAX_REQUESTS: usize = 8;
/// Seeds per search step.
const SEEDS: usize = 24;
/// Songs sent in one recommendation request.
const SEEDS_PER_REQUEST: usize = 5;
/// With fewer matching seeds, the whole library is used as well.
const MIN_SEEDS: usize = 6;
/// Recommendations to follow up when no popularity is set.
const FOLLOW_UPS: usize = 12;
const ARTISTS_PER_STEP: usize = 40;
/// Artists considered as candidates in each step.
const ARTIST_CANDIDATES: usize = 400;
/// Artists to load per step: related to the user's own artists, and one step
/// further.
const RELATED_PER_STEP: [usize; 2] = [90, 70];
/// Limits the size of the map and its file.
pub const MAX_FOUND: usize = 7000;
// What to keep when there are too many. The similarity to a liked song is at most
// 1, so a song that was searched for always wins.
const KEEP_MATCH: f32 = 6.0;
const KEEP_EARLIER_MATCH: f32 = 3.0;
/// Largest random bonus.
const KEEP_CHANCE: f32 = 0.2;

/// Load missing metadata for these songs and their artists.
pub async fn load_metadata(
    catalog: &Catalog,
    store: &mut Store,
    uris: impl IntoIterator<Item = String>,
) -> Result<()> {
    let requested: Vec<String> = uris.into_iter().collect();
    if requested.is_empty() {
        return Ok(());
    }
    let problem = load_song_facts(catalog, &mut store.songs, requested.iter().cloned())
        .await
        .err();
    let artists: HashSet<String> = requested
        .iter()
        .filter_map(|uri| store.songs.get(uri))
        .flat_map(|known| artist_uris(&known.track))
        .collect();
    let loaded = load_artists(catalog, store, artists).await;
    problem.map_or(loaded, Err)
}

async fn load_song_facts(
    catalog: &Catalog,
    songs: &mut HashMap<String, Metadata>,
    uris: impl IntoIterator<Item = String>,
) -> Result<()> {
    let missing: Vec<String> = uris
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|uri| {
            uri.starts_with("spotify:track:") && songs.get(uri).is_none_or(|song| song.checked == 0)
        })
        .collect();
    let chunks: Vec<Vec<String>> = missing
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move {
            catalog
                .discover(|client| discover::facts(client, &chunk))
                .await
        })
        .buffer_unordered(MAX_REQUESTS);
    let mut problem = None;
    while let Some(facts) = replies.next().await {
        match facts {
            Ok(facts) => {
                for (uri, facts) in facts {
                    let known = Metadata {
                        track: Arc::new(facts.song),
                        plays: facts.plays,
                        tags: Arc::new(facts.tags),
                        at: None,
                        checked: super::now(),
                    };
                    songs.insert(uri, known);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    problem.map_or(Ok(()), Err)
}

/// Borrowed view of the artist-only maps in `Store`, allowing artist search to
/// run concurrently with song lookups without cloning the maps.
struct ArtistCache<'a> {
    listeners: &'a mut HashMap<String, Option<u64>>,
    related: &'a mut HashMap<String, Vec<String>>,
    listeners_checked: &'a mut HashMap<String, i64>,
}

/// Load listener counts and related artists.
async fn load_artists(
    catalog: &Catalog,
    store: &mut Store,
    artists: impl IntoIterator<Item = String>,
) -> Result<()> {
    let mut cache = ArtistCache {
        listeners: &mut store.listeners,
        related: &mut store.related,
        listeners_checked: &mut store.listeners_checked,
    };
    load_artist_cache(catalog, &mut cache, artists).await
}

async fn load_artist_cache(
    catalog: &Catalog,
    cache: &mut ArtistCache<'_>,
    artists: impl IntoIterator<Item = String>,
) -> Result<()> {
    let mut seen = HashSet::new();
    let missing: Vec<String> = artists
        .into_iter()
        .filter(|uri| !cache.listeners.contains_key(uri) && seen.insert(uri.clone()))
        .collect();
    let chunks: Vec<Vec<String>> = missing
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move {
            let audiences = catalog
                .discover(|client| discover::audiences(client, &chunk))
                .await;
            (chunk, audiences)
        })
        .buffer_unordered(MAX_REQUESTS);
    let mut problem = None;
    while let Some((chunk, audiences)) = replies.next().await {
        match audiences {
            Ok(mut audiences) => {
                for artist in chunk {
                    let audience = audiences.remove(&artist).unwrap_or_default();
                    cache.related.insert(artist.clone(), audience.related);
                    cache.listeners_checked.insert(artist.clone(), super::now());
                    cache.listeners.insert(artist, audience.monthly_listeners);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    problem.map_or(Ok(()), Err)
}

#[derive(Default)]
struct Found {
    songs: HashMap<String, Origin>,
    /// Build facts from playlist and search responses when the full metadata request
    /// failed.
    tracks: HashMap<String, crate::model::TrackInfo>,
    problem: Option<anyhow::Error>,
}
impl Found {
    fn add(&mut self, uris: impl IntoIterator<Item = String>, origin: &Origin) {
        for uri in uris {
            self.songs.entry(uri).or_insert_with(|| origin.clone());
        }
    }
    fn merge(&mut self, songs: HashMap<String, Origin>) {
        for (uri, origin) in songs {
            self.songs.entry(uri).or_insert(origin);
        }
    }
    fn optional<T: Default>(&mut self, result: Result<T>) -> T {
        result.unwrap_or_else(|error| {
            self.problem = Some(error);
            T::default()
        })
    }
}

fn sample(mut items: Vec<String>, count: usize) -> Vec<String> {
    items.shuffle(&mut rand::rng());
    items.truncate(count);
    items
}

async fn recommend(
    catalog: &Catalog,
    questions: Vec<SeedRequest>,
    lists: &mut std::collections::VecDeque<Vec<String>>,
    finds: &mut Found,
) -> Vec<Recommendations> {
    let mut replies = stream::iter(questions)
        .map(|question| async move {
            let songs = catalog
                .discover(|client| discover::more_like(client, &question.songs))
                .await;
            (question, songs)
        })
        .buffer_unordered(MAX_REQUESTS);
    let mut answers = Vec::new();
    while let Some((question, songs)) = replies.next().await {
        match songs {
            Ok(songs) => {
                let origin = Origin::Near {
                    title: question.title.clone(),
                    steps: question.steps,
                };
                finds.add(songs.iter().cloned(), &origin);
                lists.push_back(question.songs.into_iter().chain(songs.clone()).collect());
                while lists.len() > super::galaxy::MAX_RECOMMENDATIONS {
                    lists.pop_front();
                }
                answers.push(Recommendations {
                    title: Some(question.title),
                    steps: question.steps,
                    songs,
                });
            }
            Err(error) => finds.problem = Some(error),
        }
    }
    answers
}

/// Store recommendations. Fails only if none of them could be loaded.
async fn store_found(catalog: &Catalog, store: &mut Store, finds: Found) -> Result<()> {
    let mut artists = ArtistCache {
        listeners: &mut store.listeners,
        related: &mut store.related,
        listeners_checked: &mut store.listeners_checked,
    };
    let added = store_found_songs(catalog, &mut store.songs, &mut store.found, finds).await?;
    let kept = !added.is_empty();
    let artist_uris: HashSet<String> = added
        .iter()
        .filter_map(|uri| store.songs.get(uri))
        .flat_map(|known| artist_uris(&known.track))
        .collect();
    match load_artist_cache(catalog, &mut artists, artist_uris).await {
        Err(error) if kept => {
            log::debug!("GX: some songs are missing details: {error:#}");
            Ok(())
        }
        loaded => loaded,
    }
}

async fn store_found_songs(
    catalog: &Catalog,
    songs: &mut HashMap<String, Metadata>,
    found: &mut HashMap<String, Origin>,
    mut finds: Found,
) -> Result<Vec<String>> {
    if finds.songs.is_empty() {
        return finds.problem.map_or(Ok(Vec::new()), Err);
    }
    if let Some(error) = finds.problem {
        log::debug!("GX: some searches failed: {error:#}");
    }
    let learned = load_song_facts(catalog, songs, finds.songs.keys().cloned()).await;
    let mut kept = Vec::new();
    for (uri, origin) in finds.songs {
        if !songs.contains_key(&uri)
            && let Some(track) = finds.tracks.remove(&uri)
            && track.is_playable
            && !track.artists.is_empty()
        {
            // Leave plays, listeners and tags unknown. A later lookup retries
            // these records, and numeric filters still require real counts.
            songs.insert(
                uri.clone(),
                Metadata {
                    track: Arc::new(track),
                    ..Default::default()
                },
            );
        }
        if songs.contains_key(&uri) {
            kept.push(uri.clone());
            found.entry(uri).or_insert(origin);
        }
    }
    match learned {
        Err(error) if !kept.is_empty() => {
            log::debug!("GX: some songs are missing details: {error:#}");
            Ok(kept)
        }
        Ok(()) => Ok(kept),
        Err(error) => Err(error),
    }
}

/// One search. Each step makes its songs available before the next one starts.
pub struct Search<'a> {
    catalog: &'a Catalog,
    galaxy: &'a Galaxy,
    filter: Filter<'a>,
    questions: Vec<SeedRequest>,
    /// Songs found through artists, stored by the next step.
    waiting: Found,
    step: usize,
    steps: usize,
}
impl<'a> Search<'a> {
    pub fn new(
        catalog: &'a Catalog,
        galaxy: &'a Galaxy,
        criteria: &'a Criteria,
        playlists: &[Recommendations],
        store: &Store,
        now: i64,
    ) -> Self {
        let filter = Filter::new(galaxy, criteria);
        let mut questions = matching_seeds(galaxy, criteria, &filter, now);
        let next = |answer: &Recommendations| follow_up(answer, store, &filter);
        questions.extend(playlists.iter().filter_map(next));
        Self {
            catalog,
            galaxy,
            filter,
            questions,
            waiting: Found::default(),
            step: 0,
            // Recommendations are about as popular as their seeds, so reaching a
            // different popularity takes several steps.
            steps: if criteria.sized() { 3 } else { 2 },
        }
    }

    /// Returns whether more steps remain. Fails only if the step found nothing.
    pub async fn step(&mut self, store: &mut Store, now: i64) -> Result<bool> {
        let questions = std::mem::take(&mut self.questions);
        let mut finds = std::mem::take(&mut self.waiting);
        self.step += 1;
        let last = self.step == self.steps;
        let answers = if self.step == 1 {
            // Songs and artists touch disjoint maps of `Store`, so search both
            // concurrently without cloning the artist caches.
            let (catalog, filter) = (self.catalog, &self.filter);
            let mut artists = ArtistCache {
                listeners: &mut store.listeners,
                related: &mut store.related,
                listeners_checked: &mut store.listeners_checked,
            };
            let songs = async {
                let answers = recommend(catalog, questions, &mut store.lists, &mut finds).await;
                let found = std::mem::take(&mut finds);
                let kept =
                    store_found_songs(catalog, &mut store.songs, &mut store.found, found).await;
                (answers, kept)
            };
            let waiting = &mut self.waiting;
            let trail = search_artists(catalog, self.galaxy, filter, &mut artists, waiting, now);
            let ((answers, kept), trail) = tokio::join!(songs, trail);
            let added = kept.as_ref().map(Vec::as_slice).unwrap_or(&[]);
            let artist_uris: HashSet<String> = added
                .iter()
                .filter_map(|uri| store.songs.get(uri))
                .flat_map(|known| artist_uris(&known.track))
                .collect();
            let artists_loaded = load_artist_cache(catalog, &mut artists, artist_uris).await;
            self.waiting.optional(trail);
            match kept {
                Ok(added) if !added.is_empty() => {
                    if let Err(error) = artists_loaded {
                        log::debug!("GX: some songs are missing details: {error:#}");
                    }
                }
                Ok(_) => {
                    if let Err(error) = artists_loaded {
                        self.waiting.problem = Some(error);
                    }
                }
                Err(error) => self.waiting.problem = Some(error),
            }
            answers
        } else {
            let answers = recommend(self.catalog, questions, &mut store.lists, &mut finds).await;
            store_found(self.catalog, store, finds).await?;
            answers
        };
        if !last {
            self.plan_follow_ups(answers, store);
        }
        Ok(!last)
    }

    fn plan_follow_ups(&mut self, mut answers: Vec<Recommendations>, store: &Store) {
        let sized = self.filter.sized();
        if !sized {
            answers.shuffle(&mut rand::rng());
        }
        self.questions = answers
            .iter()
            .filter_map(|answer| follow_up(answer, store, &self.filter))
            .take(if sized { SEEDS } else { FOLLOW_UPS })
            .collect();
    }
}

/// Take top songs and some album tracks, so that the results are not only hits.
async fn songs_by(
    catalog: &Catalog,
    artists: Vec<(discover::Neighbors, Origin)>,
    top: usize,
    albums: usize,
    finds: &mut Found,
) {
    let mut wanted: Vec<(String, Origin)> = Vec::new();
    for (artist, origin) in artists {
        finds.add(artist.top_tracks.into_iter().take(top), &origin);
        let chosen = sample(artist.albums, albums);
        wanted.extend(chosen.into_iter().map(|album| (album, origin.clone())));
    }
    for chunk in wanted.chunks(discover::BATCH) {
        let albums: Vec<_> = chunk.iter().map(|(album, _)| album.clone()).collect();
        let mut songs = finds.optional(
            catalog
                .discover(|client| discover::album_songs(client, &albums))
                .await,
        );
        for (album, origin) in chunk {
            finds.add(sample(songs.remove(album).unwrap_or_default(), 3), origin);
        }
    }
}

/// Search by artist: more by the user's artists, then by related ones, then by
/// those related to the small ones among them.
async fn search_artists(
    catalog: &Catalog,
    galaxy: &Galaxy,
    filter: &Filter<'_>,
    artists_cache: &mut ArtistCache<'_>,
    finds: &mut Found,
    now: i64,
) -> Result<()> {
    let mut favorites: HashMap<String, f32> = HashMap::new();
    let mut known: HashSet<String> = HashSet::new();
    for star in &galaxy.stars {
        if let (Some(heard), Some(uri)) = (&star.heard, artist_uri(&star.track)) {
            if filter.matches_vibe(star) {
                *favorites.entry(uri.clone()).or_default() += heard.taste(now);
            }
            known.insert(uri);
        }
    }
    let mut favorites: Vec<_> = {
        let mut rng = rand::rng();
        favorites
            .into_iter()
            .map(|(uri, love)| (love.sqrt() * rng.random_range(0.3..1.0_f32), uri))
            .collect()
    };
    favorites.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let favorites: Vec<_> = favorites
        .into_iter()
        .take(ARTISTS_PER_STEP)
        .map(|(_, uri)| uri)
        .collect();
    if favorites.is_empty() {
        return Ok(());
    }
    let artists = catalog
        .discover(|client| discover::neighbors(client, &favorites))
        .await?;
    // The known artist that led to each related artist.
    let mut trail: HashMap<String, String> = HashMap::new();
    for artist in artists.values() {
        for uri in artist.related.iter().filter(|uri| !known.contains(*uri)) {
            trail.insert(uri.clone(), artist.name.clone());
        }
    }
    let by_favorites = artists
        .into_values()
        .map(|artist| (artist, Origin::Artist))
        .collect();
    songs_by(catalog, by_favorites, 10, 4, finds).await;
    for (steps, count) in (1..).zip(RELATED_PER_STEP) {
        let strangers = sample(trail.keys().cloned().collect(), ARTIST_CANDIDATES);
        load_artist_cache(catalog, artists_cache, strangers.iter().cloned()).await?;
        // The second step fills the sizes that the first one rarely reaches.
        let chosen = choose_artists(strangers, artists_cache, filter, count, steps > 1);
        for chunk in chosen.chunks(discover::BATCH) {
            let found = catalog
                .discover(|client| discover::neighbors(client, chunk))
                .await?;
            let others = found
                .into_iter()
                .filter_map(|(uri, artist)| {
                    let origin = Origin::Related {
                        artist: trail.get(&uri)?.clone(),
                        steps,
                    };
                    Some((artist, origin))
                })
                .collect();
            songs_by(catalog, others, 4, 1, finds).await;
        }
        known.extend(trail.keys().cloned());
        let mut next: HashMap<String, String> = HashMap::new();
        for uri in &chosen {
            let listeners = artists_cache.listeners.get(uri).copied().flatten();
            if !filter.artist_can_seed(listeners) {
                continue;
            }
            for other in artists_cache.related.get(uri).into_iter().flatten() {
                if !known.contains(other) {
                    next.insert(other.clone(), trail[uri].clone());
                }
            }
        }
        trail = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        maintenance::{allow_new_search, recent_vibe_songs},
        seeds::{by_size, streamed},
        *,
    };
    use crate::{daemon::gx::galaxy::tests as fixtures, spotify::Account};

    #[tokio::test]
    async fn known_songs_are_kept_when_metadata_requests_fail() {
        // Without a connection, nothing new can be learned.
        let catalog = Catalog::new(Account::demo(), None);
        let mut store = Store::default();
        let known = fixtures::track("known", "Known", "One");
        fixtures::remember(&mut store, known, "folk", None);
        let finds = |songs: &[&str]| {
            let mut finds = Found::default();
            let uris = songs.iter().map(|id| format!("spotify:track:{id}"));
            finds.add(uris, &Origin::Artist);
            finds
        };
        let some = finds(&["known", "unknown"]);
        store_found(&catalog, &mut store, some).await.unwrap();
        let found: Vec<_> = store.found.keys().collect();
        assert_eq!(found, ["spotify:track:known"]);
        let none = finds(&["unknown"]);
        assert!(store_found(&catalog, &mut store, none).await.is_err());
    }

    #[tokio::test]
    async fn playlist_metadata_supplies_a_song() {
        let catalog = Catalog::new(Account::demo(), None);
        let mut store = Store::default();
        let mut finds = Found::default();
        for id in ["playable", "unavailable"] {
            let mut track = fixtures::track(id, "Song", "Artist");
            track.is_playable = id == "playable";
            let uri = track.uri.clone().unwrap();
            finds.add([uri.clone()], &Origin::Artist);
            finds.tracks.insert(uri, track);
        }
        store_found(&catalog, &mut store, finds).await.unwrap();
        assert_eq!(store.found.len(), 1);
        let known = &store.songs["spotify:track:playable"];
        assert_eq!(known.checked, 0);
        assert_eq!(known.plays, None);
        assert!(known.tags.is_empty());
    }

    #[test]
    fn narrow_search_starts_with_matching_finds() {
        use crate::daemon::gx::{criteria, demo};
        let (mut galaxy, _) = demo::galaxy();
        let inputs = criteria::Inputs {
            sound: "hip hop".into(),
            released: "1990-2000".into(),
            plays: "20k-100k".into(),
            listeners: "200k".into(),
            ..Default::default()
        };
        let (criteria, errors) = criteria::read(&inputs, chrono::Utc::now());
        assert!(errors.is_empty());
        let mut exact = HashSet::new();
        let mut artists = HashSet::new();
        for star in &mut galaxy.stars {
            star.year = Some(2020);
            if star.heard.is_none()
                && star.tags.iter().any(|(tag, _)| tag == "hip hop")
                && exact.len() < MIN_SEEDS
                && artists.insert(star.artist.clone())
            {
                star.year = Some(1996);
                star.plays = Some(50_000);
                star.listeners = Some(100_000);
                exact.insert(streamed(star).unwrap().clone());
            }
        }
        let filter = Filter::new(&galaxy, &criteria);
        let questions = matching_seeds(&galaxy, &criteria, &filter, super::super::now());
        assert_eq!(questions.len(), MIN_SEEDS);
        assert!(
            questions
                .iter()
                .flat_map(|q| &q.songs)
                .all(|uri| exact.contains(uri))
        );
        let ask = crate::daemon::gx::picker::BatchRequest {
            criteria: &criteria,
            count: 5,
            repeat: true,
            without: &HashSet::new(),
            artists: &[],
            center: None,
            flow: false,
        };
        let batch = crate::daemon::gx::picker::next_batch(
            &galaxy,
            &ask,
            &Default::default(),
            &mut Default::default(),
            super::super::now(),
            &mut rand::rng(),
        )
        .unwrap();
        assert_eq!(batch.picks.len(), 5);
        assert!(batch.picks.iter().all(|pick| exact.contains(&pick.uri)));
    }

    #[test]
    fn songs_of_recent_vibe_texts_are_kept() {
        let mut store = Store::default();
        for (term, at, count) in [("old", 1, 2000), ("new", 2, 1000), ("newer", 3, 2000)] {
            let about = crate::daemon::gx::vibe::VibeResult {
                songs: (0..count).map(|i| format!("{term} {i}")).collect(),
                ..Default::default()
            };
            store.about.insert(term.into(), about);
            store.searched.insert(term.into(), at);
        }
        let songs = recent_vibe_songs(&store);
        assert_eq!(songs.len(), 3000);
        assert!(!songs.contains(&"old 1".to_owned()));
    }

    #[test]
    fn vibe_texts_without_songs_can_be_searched_again() {
        let mut store = Store::default();
        for (term, songs) in [("kept", ["a", "b", "c"]), ("lost", ["c", "d", "e"])] {
            let about = crate::daemon::gx::vibe::VibeResult {
                songs: songs.map(str::to_owned).into(),
                ..Default::default()
            };
            store.about.insert(term.into(), about);
        }
        let (now, before) = (Criteria::default(), "other wishes");
        let current = now.key();
        for asked in ["kept", "lost", before, &current] {
            store.searched.insert(asked.into(), 1);
        }
        allow_new_search(&HashSet::from(["a", "b", "c"]), &now, &mut store);
        let mut left: Vec<_> = store.searched.keys().cloned().collect();
        left.sort_unstable();
        assert_eq!(left, ["kept".into(), current]);
    }

    #[test]
    fn unused_places_go_to_other_artist_sizes() {
        let items = |sizes: [usize; 3]| {
            (0..3).flat_map(move |size| std::iter::repeat_n((size, size), sizes[size]))
        };
        let count =
            |chosen: &[usize]| [0, 1, 2].map(|size| chosen.iter().filter(|s| **s == size).count());
        assert_eq!(count(&by_size(items([50, 50, 50]), 10)), [4, 4, 2]);
        assert_eq!(count(&by_size(items([1, 50, 50]), 10)), [1, 7, 2]);
        assert_eq!(by_size(items([1, 0, 1]), 10).len(), 2);
    }
}
