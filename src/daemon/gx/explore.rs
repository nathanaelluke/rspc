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
use crate::{
    daemon::catalog::Catalog,
    spotify::{Client, discovery as discover},
};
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

/// The replies to many URIs, in as many requests as that takes.
struct Replies<T> {
    found: HashMap<String, T>,
    /// The URIs in requests that did not fail.
    answered: Vec<String>,
    problem: Option<anyhow::Error>,
}
impl<T> Replies<T> {
    fn result(self) -> Result<()> {
        self.problem.map_or(Ok(()), Err)
    }
}
async fn ask<T, F>(
    catalog: &Catalog,
    uris: &[String],
    request: impl Fn(Arc<Client>, Vec<String>) -> F,
) -> Replies<T>
where
    F: Future<Output = Result<HashMap<String, T>>>,
{
    let chunks: Vec<_> = uris.chunks(discover::BATCH).map(<[_]>::to_vec).collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async {
            let uris = chunk.clone();
            (
                chunk,
                catalog.discover(|client| request(client, uris)).await,
            )
        })
        .buffer_unordered(MAX_REQUESTS);
    let mut all = Replies {
        found: HashMap::new(),
        answered: Vec::new(),
        problem: None,
    };
    while let Some((chunk, reply)) = replies.next().await {
        match reply {
            Ok(found) => {
                all.found.extend(found);
                all.answered.extend(chunk);
            }
            Err(error) => all.problem = Some(error),
        }
    }
    all
}

/// Load missing metadata for these songs and their artists.
pub async fn load_metadata(
    catalog: &Catalog,
    store: &mut Store,
    uris: impl IntoIterator<Item = String>,
) -> Result<()> {
    let uris: HashSet<_> = uris.into_iter().collect();
    let songs = load_songs(catalog, store, &uris).await;
    songs.and(load_artists_of(catalog, store, &uris).await)
}
async fn load_songs(catalog: &Catalog, store: &mut Store, uris: &HashSet<String>) -> Result<()> {
    let is_missing = |uri: &&String| {
        let known = store.songs.get(*uri);
        uri.starts_with("spotify:track:") && known.is_none_or(|song| song.checked == 0)
    };
    let missing: Vec<_> = uris.iter().filter(is_missing).cloned().collect();
    let mut replies = ask(catalog, &missing, discover::facts).await;
    let songs = std::mem::take(&mut replies.found).into_iter();
    store.songs.extend(songs.map(|(uri, facts)| {
        let known = Metadata {
            track: Arc::new(facts.song),
            plays: facts.plays,
            tags: Arc::new(facts.tags),
            at: None,
            checked: super::now(),
        };
        (uri, known)
    }));
    replies.result()
}
async fn load_artists_of(
    catalog: &Catalog,
    store: &mut Store,
    songs: &HashSet<String>,
) -> Result<()> {
    let known = songs.iter().filter_map(|uri| store.songs.get(uri));
    let artists: Vec<_> = known.flat_map(|known| artist_uris(&known.track)).collect();
    load_artists(catalog, store, artists).await
}
/// Load listener counts and related artists.
async fn load_artists(
    catalog: &Catalog,
    store: &mut Store,
    artists: impl IntoIterator<Item = String>,
) -> Result<()> {
    let mut missing: Vec<_> = artists
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    missing.retain(|uri| !store.listeners.contains_key(uri));
    let mut replies = ask(catalog, &missing, discover::audiences).await;
    for artist in std::mem::take(&mut replies.answered) {
        let audience = replies.found.remove(&artist).unwrap_or_default();
        store.related.insert(artist.clone(), audience.related);
        store.listeners_checked.insert(artist.clone(), super::now());
        store.listeners.insert(artist, audience.monthly_listeners);
    }
    replies.result()
}

#[derive(Default)]
struct Found {
    songs: HashMap<String, Origin>,
    /// Build facts from playlist and search responses when the full metadata request
    /// failed.
    tracks: HashMap<String, crate::model::TrackInfo>,
    /// Songs that belong together.
    lists: Vec<Vec<String>>,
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
        let Some(songs) = finds.optional(songs.map(Some)) else {
            continue;
        };
        let origin = Origin::Near {
            title: question.title.clone(),
            steps: question.steps,
        };
        finds.add(songs.iter().cloned(), &origin);
        finds
            .lists
            .push(question.songs.into_iter().chain(songs.clone()).collect());
        answers.push(Recommendations {
            title: Some(question.title),
            steps: question.steps,
            songs,
        });
    }
    answers
}

/// Store what was found. Fails only if none of it could be loaded.
async fn store_found(catalog: &Catalog, store: &mut Store, mut finds: Found) -> Result<()> {
    for list in finds.lists {
        store.add_list(list);
    }
    if finds.songs.is_empty() {
        return finds.problem.map_or(Ok(()), Err);
    }
    if let Some(error) = finds.problem {
        log::debug!("GX: some searches failed: {error:#}");
    }
    let uris = finds.songs.keys().cloned().collect();
    let songs = load_songs(catalog, store, &uris).await;
    let mut kept = false;
    for (uri, origin) in finds.songs {
        if !store.songs.contains_key(&uri)
            && let Some(track) = finds.tracks.remove(&uri)
            && track.is_playable
            && !track.artists.is_empty()
        {
            // Leave plays, listeners and tags unknown. A later lookup retries
            // these records, and numeric filters still require real counts.
            let known = Metadata {
                track: Arc::new(track),
                ..Default::default()
            };
            store.songs.insert(uri.clone(), known);
        }
        if store.songs.contains_key(&uri) {
            kept = true;
            store.found.entry(uri).or_insert(origin);
        }
    }
    let artists = load_artists_of(catalog, store, &uris).await;
    match songs.and(artists) {
        Err(error) if kept => {
            log::debug!("GX: some songs are missing details: {error:#}");
            Ok(())
        }
        loaded => loaded,
    }
}

/// One search. Each step makes its songs available before the next one starts.
pub struct Search<'a> {
    catalog: &'a Catalog,
    galaxy: &'a Galaxy,
    filter: Filter<'a>,
    questions: Vec<SeedRequest>,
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
            step: 0,
            // Recommendations are about as popular as their seeds, so reaching a
            // different popularity takes several steps.
            steps: if criteria.sized() { 3 } else { 2 },
        }
    }

    /// Returns whether more steps remain. Fails only if the step found nothing.
    pub async fn step(&mut self, store: &mut Store, now: i64) -> Result<bool> {
        let questions = std::mem::take(&mut self.questions);
        let mut finds = Found::default();
        self.step += 1;
        let last = self.step == self.steps;
        let answers = if self.step == 1 {
            let mut others = Found::default();
            let (answers, searched) = tokio::join!(
                recommend(self.catalog, questions, &mut finds),
                self.search_artists(store, &mut others, now)
            );
            finds.problem = others.problem.or(searched.err()).or(finds.problem);
            finds.merge(others.songs);
            answers
        } else {
            recommend(self.catalog, questions, &mut finds).await
        };
        store_found(self.catalog, store, finds).await?;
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

    /// Search by artist: more by the user's artists, then by related ones, then by
    /// those related to the small ones among them.
    async fn search_artists(&self, store: &mut Store, finds: &mut Found, now: i64) -> Result<()> {
        let mut favorites: HashMap<String, f32> = HashMap::new();
        let mut known: HashSet<String> = HashSet::new();
        for star in &self.galaxy.stars {
            if let (Some(heard), Some(uri)) = (&star.heard, artist_uri(&star.track)) {
                if self.filter.matches_vibe(star) {
                    *favorites.entry(uri.clone()).or_default() += heard.taste(now);
                }
                known.insert(uri);
            }
        }
        let mut favorites: Vec<_> = favorites
            .into_iter()
            .map(|(uri, love)| (love.sqrt() * rand::rng().random_range(0.3..1.0_f32), uri))
            .collect();
        favorites.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        favorites.truncate(ARTISTS_PER_STEP);
        let favorites: Vec<_> = favorites.into_iter().map(|(_, uri)| uri).collect();
        let replies = ask(self.catalog, &favorites, discover::neighbors).await;
        let artists = replies.found;
        // The known artist that led to each related artist.
        let mut trail: HashMap<String, String> = HashMap::new();
        for artist in artists.values() {
            for uri in artist.related.iter().filter(|uri| !known.contains(*uri)) {
                trail.insert(uri.clone(), artist.name.clone());
            }
        }
        let by_favorites = artists.into_values().map(|artist| (artist, Origin::Artist));
        songs_by(self.catalog, by_favorites, 10, 4, finds).await;
        if let Some(error) = replies.problem {
            return Err(error);
        }
        for (steps, count) in (1..).zip(RELATED_PER_STEP) {
            let strangers = sample(trail.keys().cloned().collect(), ARTIST_CANDIDATES);
            load_artists(self.catalog, store, strangers.iter().cloned()).await?;
            // The second step fills the sizes that the first one rarely reaches.
            let chosen = choose_artists(strangers, store, &self.filter, count, steps > 1);
            let replies = ask(self.catalog, &chosen, discover::neighbors).await;
            let others = replies.found.into_iter().filter_map(|(uri, artist)| {
                let origin = Origin::Related {
                    artist: trail.get(&uri)?.clone(),
                    steps,
                };
                Some((artist, origin))
            });
            songs_by(self.catalog, others, 4, 1, finds).await;
            if let Some(error) = replies.problem {
                return Err(error);
            }
            known.extend(trail.keys().cloned());
            let mut next: HashMap<String, String> = HashMap::new();
            for uri in &chosen {
                let listeners = store.listeners.get(uri).copied().flatten();
                if !self.filter.artist_can_seed(listeners) {
                    continue;
                }
                for other in store.related.get(uri).into_iter().flatten() {
                    if !known.contains(other) {
                        next.insert(other.clone(), trail[uri].clone());
                    }
                }
            }
            trail = next;
        }
        Ok(())
    }
}

/// Take top songs and some album tracks, so that the results are not only hits.
async fn songs_by(
    catalog: &Catalog,
    artists: impl Iterator<Item = (discover::Neighbors, Origin)>,
    top: usize,
    albums: usize,
    finds: &mut Found,
) {
    let mut wanted: HashMap<String, Origin> = HashMap::new();
    for (artist, origin) in artists {
        finds.add(artist.top_tracks.into_iter().take(top), &origin);
        let albums = sample(artist.albums, albums);
        wanted.extend(albums.into_iter().map(|album| (album, origin.clone())));
    }
    let albums: Vec<_> = wanted.keys().cloned().collect();
    let replies = ask(catalog, &albums, discover::album_songs).await;
    for (album, songs) in replies.found {
        finds.add(sample(songs, 3), &wanted[&album]);
    }
    finds.problem = replies.problem.or(finds.problem.take());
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
