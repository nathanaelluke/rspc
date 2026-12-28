//! Finds songs the user has not heard yet. Each step starts from known songs,
//! asks Spotify for similar ones, and stores the results locally.
mod lookup;

use super::{
    criteria::{Criteria, SIZE_SHARES, artist_size},
    galaxy::{Collection, Galaxy, Metadata, Origin, Star, Store, artist_uri, artist_uris},
    picker::Filter,
    space::Position,
};
use crate::{daemon::catalog::Catalog, spotify::discover};
use anyhow::Result;
use futures::{StreamExt, stream};
use rand::{Rng, seq::SliceRandom};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub use lookup::{WEEK, is_known, look_up};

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
        .map(|chunk| async move { catalog.discover(discover::facts(&chunk)).await })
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
            let audiences = catalog.discover(discover::audiences(&chunk)).await;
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

/// Songs to send to Spotify in one recommendation request.
struct SeedRequest {
    /// The known song that this started from, shown as the reason for a pick.
    title: String,
    /// Number of steps from the known song.
    steps: u8,
    songs: Vec<String>,
}
/// Recommended songs, best first.
#[derive(Clone)]
pub struct Recommendations {
    title: Option<String>,
    steps: u8,
    songs: Vec<String>,
}

fn streamed(star: &Star) -> Option<&String> {
    let uri = star.track.uri.as_ref()?;
    uri.starts_with("spotify:track:").then_some(uri)
}

/// Pick seeds from different parts of the library, preferring songs the user
/// currently likes. Each seed comes with similar songs.
fn library_seeds(galaxy: &Galaxy, filter: &Filter, now: i64) -> Vec<SeedRequest> {
    let mut rng = rand::rng();
    let mut stars: Vec<(f32, &Star)> = galaxy
        .stars
        .iter()
        .filter(|star| {
            streamed(star).is_some() && !star.spot.direction.is_empty() && filter.allows(star)
        })
        .filter_map(|star| {
            let taste = star.heard.as_ref()?.taste(now);
            // Weighted sampling: the smallest keys win.
            let key = -rng.random_range(f32::MIN_POSITIVE..1.0_f32).ln() / (taste * taste);
            Some((key, star))
        })
        .collect();
    stars.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut chosen: Vec<&Star> = Vec::new();
    'enough: for limit in [0.3, 0.6, f32::INFINITY] {
        for (_, star) in &stars {
            if chosen.len() == SEEDS {
                break 'enough;
            }
            let near =
                |other: &&Star| other.key == star.key || other.spot.similarity(&star.spot) > limit;
            if !chosen.iter().any(near) {
                chosen.push(star);
            }
        }
    }
    chosen
        .into_iter()
        .map(|lead| {
            let company = galaxy.similar_known_songs(lead, SEEDS_PER_REQUEST - 1, |star| {
                streamed(star).is_some() && filter.allows(star)
            });
            SeedRequest {
                title: lead.track.name.clone(),
                steps: 1,
                songs: std::iter::once(lead)
                    .chain(company)
                    .filter_map(|star| streamed(star).cloned())
                    .collect(),
            }
        })
        .collect()
}

/// Pick seeds that match the criteria, including songs found earlier. If there
/// are too few, relax the popularity limits but keep the years. The picker
/// still applies the original limits.
fn matching_seeds(
    galaxy: &Galaxy,
    criteria: &Criteria,
    filter: &Filter,
    now: i64,
) -> Vec<SeedRequest> {
    let mut questions = library_seeds(galaxy, filter, now);
    questions.extend(found_seeds(galaxy, filter, SEEDS - questions.len()));
    let mut wider = criteria.clone();
    let mut used: HashSet<_> = questions
        .iter()
        .filter_map(|q| q.songs.first().cloned())
        .collect();
    let relax: [fn(&mut Criteria) -> bool; 3] = [
        |criteria| criteria.plays.take().is_some(),
        |criteria| criteria.listeners.take().is_some(),
        |criteria| criteria.released.take().is_some(),
    ];
    for relax in relax {
        if questions.len() >= MIN_SEEDS {
            break;
        }
        if !relax(&mut wider) {
            continue;
        }
        let nearby = Filter::new(galaxy, &wider);
        let mut more = library_seeds(galaxy, &nearby, now);
        more.extend(found_seeds(galaxy, &nearby, SEEDS - more.len()));
        questions.extend(
            more.into_iter()
                .filter(|q| q.songs.first().is_some_and(|uri| used.insert(uri.clone())))
                .take(SEEDS - questions.len()),
        );
    }
    questions
}

/// New songs that match, used as seeds beyond the library.
fn found_seeds(galaxy: &Galaxy, filter: &Filter, count: usize) -> Vec<SeedRequest> {
    if count == 0 {
        return Vec::new();
    }
    let mut stars: Vec<&Star> = (galaxy.stars.iter())
        .filter(|star| star.heard.is_none() && streamed(star).is_some())
        .filter(|star| !star.spot.direction.is_empty() && filter.allows(star))
        .collect();
    stars.shuffle(&mut rand::rng());
    let around = |lead: &&Star| {
        let mut near: Vec<(i64, &Star)> = stars
            .iter()
            .map(|&star| ((-1e6 * star.spot.similarity(&lead.spot)) as i64, star))
            .collect();
        let prefix = (SEEDS_PER_REQUEST * 8).min(near.len());
        if prefix < near.len() {
            near.select_nth_unstable_by_key(prefix, |(score, _)| *score);
            near.truncate(prefix);
        }
        near.sort_unstable_by_key(|(score, _)| *score);
        let mut artists = HashSet::new();
        SeedRequest {
            title: lead.track.name.clone(),
            steps: 2,
            songs: near
                .into_iter()
                .filter(|(_, star)| artists.insert(&star.artist))
                .take(SEEDS_PER_REQUEST)
                .filter_map(|(_, star)| streamed(star).cloned())
                .collect(),
        }
    };
    let questions = stars.iter().take(count).map(around);
    // One or two songs are too few to describe a style.
    questions
        .filter(|question| question.songs.len() > 2)
        .collect()
}

/// Use the best recommendations with the right popularity as new seeds.
fn follow_up(answer: &Recommendations, store: &Store, filter: &Filter) -> Option<SeedRequest> {
    let mut artists = HashSet::new();
    let songs: Vec<&String> = answer
        .songs
        .iter()
        .filter(|uri| {
            let Some(known) = store.songs.get(*uri) else {
                return false;
            };
            filter.can_seed(known, store.listeners(&known.track))
                && artists.insert(known.track.artists.first())
        })
        .take(SEEDS_PER_REQUEST)
        .collect();
    let first = songs.first()?;
    // One or two songs are too few to describe a style.
    (songs.len() > 2).then(|| SeedRequest {
        title: answer
            .title
            .clone()
            .unwrap_or_else(|| store.songs[*first].track.name.clone()),
        steps: answer.steps + 1,
        songs: songs.into_iter().cloned().collect(),
    })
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
            let songs = catalog.discover(discover::more_like(&question.songs)).await;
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

/// Refresh play and listener counts older than a week, oldest first. Returns
/// whether any were due.
pub async fn refresh(catalog: &Catalog, store: &mut Store, now: i64) -> Result<bool> {
    const MAX_REFRESHED: usize = MAX_REQUESTS * discover::BATCH;
    fn oldest<'a>(items: impl Iterator<Item = (i64, &'a String)>, now: i64) -> Vec<String> {
        let mut old: Vec<_> = items.filter(|(at, _)| now - at >= WEEK).collect();
        old.sort_unstable();
        let old = old.into_iter().take(MAX_REFRESHED);
        old.map(|(_, uri)| uri.clone()).collect()
    }
    let songs = store.songs.iter().map(|(uri, known)| (known.checked, uri));
    let songs = oldest(songs, now);
    let asked = |uri: &String| store.listeners_checked.get(uri).copied().unwrap_or(0);
    let artists = oldest(store.listeners.keys().map(|uri| (asked(uri), uri)), now);
    if songs.is_empty() && artists.is_empty() {
        return Ok(false);
    }
    let facts = songs.chunks(discover::BATCH).map(|chunk| async move {
        let result = catalog.discover(discover::facts(chunk)).await;
        (chunk, result)
    });
    let audiences = artists.chunks(discover::BATCH).map(|chunk| async move {
        let result = catalog.discover(discover::audiences(chunk)).await;
        (chunk, result)
    });
    let (facts, audiences) = tokio::join!(
        futures::future::join_all(facts),
        futures::future::join_all(audiences),
    );
    let mut problem = None;
    for (chunk, result) in facts {
        match result {
            Ok(batch) => {
                for (uri, facts) in batch {
                    let Some(known) = store.songs.get_mut(&uri) else {
                        continue;
                    };
                    known.plays = facts.plays.or(known.plays);
                    if !facts.tags.is_empty() {
                        known.tags = Arc::new(facts.tags);
                    }
                    known.track = Arc::new(facts.song);
                }
                // Songs that no longer exist are retried after a week, like the others.
                for uri in chunk {
                    if let Some(known) = store.songs.get_mut(uri) {
                        known.checked = now;
                    }
                }
            }
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    for (chunk, result) in audiences {
        match result {
            Ok(batch) => {
                for (uri, audience) in batch {
                    if audience.monthly_listeners.is_some() {
                        store
                            .listeners
                            .insert(uri.clone(), audience.monthly_listeners);
                    }
                    if !audience.related.is_empty() {
                        store.related.insert(uri, audience.related);
                    }
                }
                store
                    .listeners_checked
                    .extend(chunk.iter().map(|uri| (uri.clone(), now)));
            }
            Err(error) => {
                problem.get_or_insert(error);
            }
        }
    }
    if let Some(error) = problem {
        return Err(error);
    }
    Ok(true)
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
        let mut songs = finds.optional(catalog.discover(discover::album_songs(&albums)).await);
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
    let artists = catalog.discover(discover::neighbors(&favorites)).await?;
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
            let found = catalog.discover(discover::neighbors(chunk)).await?;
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

/// Artists whose size matches the criteria, or all sizes if none is set.
fn choose_artists(
    artists: Vec<String>,
    cache: &ArtistCache<'_>,
    filter: &Filter,
    count: usize,
    onward: bool,
) -> Vec<String> {
    let listeners = |uri: &String| cache.listeners.get(uri).copied().flatten();
    if onward || filter.limits_artist_size() {
        let mut artists = artists;
        artists.retain(|uri| filter.artist_can_seed(listeners(uri)));
        artists.truncate(count);
        return artists;
    }
    let sizes = artists
        .into_iter()
        .map(|uri| (listeners(&uri).map_or(0, artist_size), uri));
    by_size(sizes, count)
}

/// Take artists in the default size proportions. Unused places go to the other
/// sizes.
fn by_size<T>(items: impl IntoIterator<Item = (usize, T)>, count: usize) -> Vec<T> {
    let mut left = SIZE_SHARES.map(|share| (share * count as f32).round() as usize);
    let (mut chosen, mut rest) = (Vec::new(), Vec::new());
    for (size, item) in items {
        if left[size] > 0 {
            left[size] -= 1;
            chosen.push(item);
        } else {
            rest.push(item);
        }
    }
    chosen.extend(rest);
    chosen.truncate(count);
    chosen
}

/// Songs for recent Vibe texts, newest first, limited to leave space for
/// others.
fn recent_vibe_songs(store: &Store) -> HashSet<&String> {
    let mut terms: Vec<_> = (store.about.iter())
        .filter_map(|(term, about)| Some((store.searched.get(term)?, term, about)))
        .collect();
    terms.sort_unstable_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));
    let mut songs = HashSet::new();
    for (_, _, about) in terms {
        if songs.len() + about.songs.len() > MAX_FOUND / 2 {
            break;
        }
        songs.extend(&about.songs);
    }
    songs
}

/// Trim stored songs to the limit. Matches for the criteria are kept first,
/// then earlier searches and songs that suit the user, across all artist sizes.
pub fn trim(galaxy: &mut Galaxy, criteria: &Criteria, store: &mut Store) {
    if store.found.len() <= MAX_FOUND {
        return;
    }
    let filter = Filter::new(galaxy, criteria);
    let typed = *criteria != Criteria::default();
    let liked: Vec<&Position> = {
        let mut stars: Vec<_> = galaxy
            .stars
            .iter()
            .filter(|star| star.heard.as_ref().is_some_and(|heard| heard.liked))
            .collect();
        stars.shuffle(&mut rand::rng());
        stars.iter().take(300).map(|star| &star.spot).collect()
    };
    let typed_before = recent_vibe_songs(store);
    let mut fit: Vec<(f32, usize, &String)> = galaxy
        .stars
        .iter()
        .filter(|star| star.heard.is_none())
        .filter_map(|star| {
            let nearest = liked
                .iter()
                .map(|other| other.similarity(&star.spot))
                .fold(-1.0, f32::max);
            let mut score = nearest + rand::rng().random_range(0.0..KEEP_CHANCE);
            if typed && filter.allows(star) {
                score += KEEP_MATCH;
            }
            if typed_before.contains(&star.key) {
                score += KEEP_EARLIER_MATCH;
            }
            Some((
                score,
                star.listeners.map_or(0, artist_size),
                star.track.uri.as_ref()?,
            ))
        })
        .collect();
    fit.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let kept: HashSet<&String> =
        by_size(fit.into_iter().map(|(_, size, uri)| (size, uri)), MAX_FOUND)
            .into_iter()
            .collect();
    store.found.retain(|uri, _| kept.contains(uri));
    galaxy.retain(|star| {
        let uri = star.track.uri.as_ref();
        star.heard.is_some() || uri.is_some_and(|uri| store.found.contains_key(uri))
    });
    let left = galaxy.stars.iter().map(|star| star.key.as_str()).collect();
    allow_new_search(&left, criteria, store);
}

/// Allow another search for texts that lost most of their songs.
fn allow_new_search(left: &HashSet<&str>, criteria: &Criteria, store: &mut Store) {
    let Store {
        about, searched, ..
    } = store;
    let current = criteria.key();
    searched.retain(|asked, _| match about.get(asked) {
        Some(about) => {
            let songs = about.songs.iter();
            let kept = songs.filter(|key| left.contains(key.as_str())).count();
            2 * kept >= about.songs.len()
        }
        None => *asked == current,
    });
}

/// Drop metadata of songs that are no longer in the library or the results.
pub fn drop_unused_metadata(store: &mut Store, collection: &Collection) {
    let library: HashSet<&String> = collection
        .heard
        .values()
        .flat_map(|(track, heard)| {
            track
                .uri
                .as_ref()
                .into_iter()
                .chain(heard.spotify_uri.as_ref())
        })
        .collect();
    let found = &store.found;
    store
        .songs
        .retain(|uri, _| found.contains_key(uri) || library.contains(uri));
    let artists: HashSet<String> = store
        .songs
        .values()
        .flat_map(|known| artist_uris(&known.track))
        .collect();
    store
        .listeners_checked
        .retain(|uri, _| artists.contains(uri));
    store.listeners.retain(|uri, _| artists.contains(uri));
    store.related.retain(|uri, _| artists.contains(uri));
}

#[cfg(test)]
mod tests {
    use super::*;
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
