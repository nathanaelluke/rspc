//! Reads the library and looks for songs the user has not heard yet, one step
//! after another away from what they like. All results stay in a file on this
//! computer.
mod lookup;

use super::{
    galaxy::{Collection, Galaxy, Known, Origin, Star, Store, artist_uri, artist_uris},
    picker::Filter,
    space::Spot,
    wishes::{SHARES, Wishes, artist_size},
};
use crate::{
    daemon::catalog::{Catalog, track_from_json},
    spotify::discover,
};
use anyhow::Result;
use futures::{StreamExt, stream};
use rand::{RngExt, seq::SliceRandom};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub use lookup::{WEEK, is_known, look_up};

const PARALLEL: usize = 8;
/// Places in the library to start from.
const LEADS: usize = 24;
/// Songs in one question. Several say better than one what is meant.
const TOGETHER: usize = 5;
/// Fewer places than this to start from do not say much.
const FEW_LEADS: usize = 6;
/// Answers to go on from when no size is typed.
const ONWARD: usize = 12;
const ARTISTS: usize = 40;
/// Artists to look at for the ones to choose from.
const STRANGERS: usize = 400;
/// Artists to choose, right next to the user's own and one step further.
const RELATED: [usize; 2] = [90, 70];
/// Keeps the map readable and its file small.
pub const MAX_FOUND: usize = 7000;

/// Load what is not known yet about these songs and their artists.
pub async fn learn(
    catalog: &Catalog,
    store: &mut Store,
    uris: impl IntoIterator<Item = String>,
) -> Result<()> {
    let missing: Vec<String> = uris
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|uri| {
            uri.starts_with("spotify:track:")
                && store.songs.get(uri).is_none_or(|song| song.checked == 0)
        })
        .collect();
    let chunks: Vec<Vec<String>> = missing
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move { catalog.discover(discover::facts(&chunk)).await })
        .buffer_unordered(PARALLEL);
    let mut problem = None;
    while let Some(facts) = replies.next().await {
        match facts {
            Ok(facts) => {
                for (uri, facts) in facts {
                    let Some(track) = track_from_json(&facts.song) else {
                        continue;
                    };
                    let known = Known {
                        track: Arc::new(track),
                        plays: facts.plays,
                        tags: Arc::new(facts.tags),
                        at: None,
                        checked: super::now(),
                    };
                    store.songs.insert(uri, known);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    drop(replies);
    let artists: HashSet<String> = store
        .songs
        .values()
        .flat_map(|known| artist_uris(&known.track))
        .collect();
    let circles = meet(catalog, store, artists).await;
    problem.map_or(circles, Err)
}

/// Load the size of these artists and who is related to them.
async fn meet(
    catalog: &Catalog,
    store: &mut Store,
    artists: impl IntoIterator<Item = String>,
) -> Result<()> {
    let missing: Vec<String> = artists
        .into_iter()
        .filter(|uri| !store.listeners.contains_key(uri))
        .collect();
    let chunks: Vec<Vec<String>> = missing
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move {
            let circles = catalog.discover(discover::circles(&chunk)).await;
            (chunk, circles)
        })
        .buffer_unordered(PARALLEL);
    let mut problem = None;
    while let Some((chunk, circles)) = replies.next().await {
        match circles {
            Ok(mut circles) => {
                for artist in chunk {
                    let (listeners, related) = circles.remove(&artist).unwrap_or_default();
                    store.related.insert(artist.clone(), related);
                    store.met.insert(artist.clone(), super::now());
                    store.listeners.insert(artist, listeners);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    problem.map_or(Ok(()), Err)
}

/// Songs to ask Spotify about together.
struct Question {
    /// The song that the user knows, for the reason of a pick.
    title: String,
    /// How far this goes from it.
    steps: u8,
    songs: Vec<String>,
}
/// Songs that go together, the best first.
#[derive(Clone)]
pub struct Answer {
    title: Option<String>,
    steps: u8,
    songs: Vec<String>,
}

fn streamed(star: &Star) -> Option<&String> {
    let uri = star.track.uri.as_ref()?;
    uri.starts_with("spotify:track:").then_some(uri)
}

/// Different places in the library, more often where the user likes the songs
/// and likes them now, each with the songs around it.
fn leads(galaxy: &Galaxy, filter: &Filter, now: i64) -> Vec<Question> {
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
            if chosen.len() == LEADS {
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
            let company = galaxy.company(lead, TOGETHER - 1, |star| {
                streamed(star).is_some() && filter.allows(star)
            });
            Question {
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

/// Start with exact matches, including discoveries. For narrow requests keep
/// the era while looking for leads of adjacent popularity. The picker always
/// applies the original limits to the songs that come back.
fn starting_points(galaxy: &Galaxy, wishes: &Wishes, filter: &Filter, now: i64) -> Vec<Question> {
    let mut questions = leads(galaxy, filter, now);
    questions.extend(outposts(galaxy, filter, LEADS - questions.len()));
    let mut wider = wishes.clone();
    let mut used: HashSet<_> = questions
        .iter()
        .filter_map(|q| q.songs.first().cloned())
        .collect();
    for remove in [0, 1, 2] {
        if questions.len() >= FEW_LEADS {
            break;
        }
        let changed = match remove {
            0 => wider.plays.take().is_some(),
            1 => wider.listeners.take().is_some(),
            _ => wider.released.take().is_some(),
        };
        if !changed {
            continue;
        }
        let nearby = Filter::new(galaxy, &wider);
        let mut more = leads(galaxy, &nearby, now);
        more.extend(outposts(galaxy, &nearby, LEADS - more.len()));
        questions.extend(
            more.into_iter()
                .filter(|q| q.songs.first().is_some_and(|uri| used.insert(uri.clone())))
                .take(LEADS - questions.len()),
        );
    }
    questions
}

/// New songs that fit, to go on from where the library ends.
fn outposts(galaxy: &Galaxy, filter: &Filter, count: usize) -> Vec<Question> {
    if count == 0 {
        return Vec::new();
    }
    let mut stars: Vec<&Star> = (galaxy.stars.iter())
        .filter(|star| star.heard.is_none() && streamed(star).is_some())
        .filter(|star| !star.spot.direction.is_empty() && filter.allows(star))
        .collect();
    stars.shuffle(&mut rand::rng());
    let around = |lead: &&Star| {
        let mut near: Vec<&Star> = stars.clone();
        near.sort_by_cached_key(|star| {
            // The lead itself comes first.
            (-1e6 * star.spot.similarity(&lead.spot)) as i64
        });
        let mut artists = HashSet::new();
        near.retain(|star| artists.insert(&star.artist));
        Question {
            title: lead.track.name.clone(),
            steps: 2,
            songs: (near.into_iter().take(TOGETHER))
                .filter_map(|star| streamed(star).cloned())
                .collect(),
        }
    };
    let questions = stars.iter().take(count).map(around);
    // One or two songs could lead anywhere.
    questions
        .filter(|question| question.songs.len() > 2)
        .collect()
}

/// Go on from the best songs of an answer that are of the right size.
fn onward(answer: &Answer, store: &Store, filter: &Filter) -> Option<Question> {
    let mut artists = HashSet::new();
    let songs: Vec<&String> = answer
        .songs
        .iter()
        .filter(|uri| {
            let Some(known) = store.songs.get(*uri) else {
                return false;
            };
            filter.leads_on(known, store.listeners(&known.track))
                && artists.insert(known.track.artists.first())
        })
        .take(TOGETHER)
        .collect();
    let first = songs.first()?;
    // One or two songs could lead anywhere.
    (songs.len() > 2).then(|| Question {
        title: answer
            .title
            .clone()
            .unwrap_or_else(|| store.songs[*first].track.name.clone()),
        steps: answer.steps + 1,
        songs: songs.into_iter().cloned().collect(),
    })
}

#[derive(Default)]
struct Finds {
    songs: HashMap<String, Origin>,
    /// Metadata already returned by playlist and search requests. Use it only
    /// when the richer track descriptors are unavailable.
    tracks: HashMap<String, crate::model::TrackInfo>,
    problem: Option<anyhow::Error>,
}
impl Finds {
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

async fn ask(
    catalog: &Catalog,
    questions: Vec<Question>,
    store: &mut Store,
    finds: &mut Finds,
) -> Vec<Answer> {
    let mut replies = stream::iter(questions)
        .map(|question| async move {
            let songs = catalog.discover(discover::more_like(&question.songs)).await;
            (question, songs)
        })
        .buffer_unordered(PARALLEL);
    let mut answers = Vec::new();
    while let Some((question, songs)) = replies.next().await {
        match songs {
            Ok(songs) => {
                let origin = Origin::Near {
                    title: question.title.clone(),
                    steps: question.steps,
                };
                finds.add(songs.iter().cloned(), &origin);
                store.add_list(question.songs.into_iter().chain(songs.clone()).collect());
                answers.push(Answer {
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

/// Remember what was found. An error only when nothing at all could be loaded.
async fn keep(catalog: &Catalog, store: &mut Store, mut finds: Finds) -> Result<()> {
    if finds.songs.is_empty() {
        return finds.problem.map_or(Ok(()), Err);
    }
    if let Some(error) = finds.problem {
        log::debug!("GX: some searches failed: {error:#}");
    }
    let learned = learn(catalog, store, finds.songs.keys().cloned()).await;
    let mut kept = false;
    for (uri, origin) in finds.songs {
        if !store.songs.contains_key(&uri)
            && let Some(track) = finds.tracks.remove(&uri)
            && track.is_playable
            && !track.artists.is_empty()
        {
            // Leave plays, listeners and tags unknown. A later lookup retries
            // these records, and numeric filters still require real counts.
            store.songs.insert(
                uri.clone(),
                Known {
                    track: Arc::new(track),
                    ..Default::default()
                },
            );
        }
        if store.songs.contains_key(&uri) {
            store.found.entry(uri).or_insert(origin);
            kept = true;
        }
    }
    match learned {
        Err(error) if kept => {
            log::debug!("GX: some songs are missing details: {error:#}");
            Ok(())
        }
        learned => learned,
    }
}

/// Looks for new songs near those that fit the wishes, and near playlists. The
/// songs of each step are ready before the next one starts.
pub struct Search<'a> {
    catalog: &'a Catalog,
    galaxy: &'a Galaxy,
    filter: Filter<'a>,
    questions: Vec<Question>,
    /// What was found around artists, until the next step learns about it.
    waiting: Finds,
    step: usize,
    steps: usize,
}
impl<'a> Search<'a> {
    pub fn new(
        catalog: &'a Catalog,
        galaxy: &'a Galaxy,
        wishes: &'a Wishes,
        playlists: &[Answer],
        store: &Store,
        now: i64,
    ) -> Self {
        let filter = Filter::new(galaxy, wishes);
        let mut questions = starting_points(galaxy, wishes, &filter, now);
        let next = |answer: &Answer| onward(answer, store, &filter);
        questions.extend(playlists.iter().filter_map(next));
        Self {
            catalog,
            galaxy,
            filter,
            questions,
            waiting: Finds::default(),
            step: 0,
            // What Spotify answers is about as popular as what it is asked
            // about, so the way to other sizes takes several steps.
            steps: if wishes.sized() { 3 } else { 2 },
        }
    }

    /// Returns whether there is more to do. An error only if this step found
    /// nothing at all.
    pub async fn step(&mut self, store: &mut Store, now: i64) -> Result<bool> {
        let questions = std::mem::take(&mut self.questions);
        let mut finds = std::mem::take(&mut self.waiting);
        self.step += 1;
        let last = self.step == self.steps;
        let answers = if self.step == 1 {
            // Artists do not depend on songs, so both searches run at the same
            // time.
            let mut artists = Store::default();
            artists.listeners.clone_from(&store.listeners);
            artists.related.clone_from(&store.related);
            artists.met.clone_from(&store.met);
            let (catalog, filter) = (self.catalog, &self.filter);
            let songs = async {
                let answers = ask(catalog, questions, store, &mut finds).await;
                let found = std::mem::take(&mut finds);
                (answers, keep(catalog, store, found).await)
            };
            let waiting = &mut self.waiting;
            let trail = around_artists(catalog, self.galaxy, filter, &mut artists, waiting, now);
            let ((answers, kept), trail) = tokio::join!(songs, trail);
            store.listeners.extend(artists.listeners);
            store.related.extend(artists.related);
            store.met.extend(artists.met);
            self.waiting.optional(trail);
            if let Err(error) = kept {
                self.waiting.problem = Some(error);
            }
            answers
        } else {
            let answers = ask(self.catalog, questions, store, &mut finds).await;
            keep(self.catalog, store, finds).await?;
            answers
        };
        if !last {
            self.go_on(answers, store);
        }
        Ok(!last)
    }

    fn go_on(&mut self, mut answers: Vec<Answer>, store: &Store) {
        let sized = self.filter.sized();
        if !sized {
            answers.shuffle(&mut rand::rng());
        }
        self.questions = answers
            .iter()
            .filter_map(|answer| onward(answer, store, &self.filter))
            .take(if sized { LEADS } else { ONWARD })
            .collect();
    }
}

/// Ask again about what was not checked for a week, the oldest first. The
/// numbers of plays and listeners change all the time. Returns whether there
/// was anything to ask.
pub async fn refresh(catalog: &Catalog, store: &mut Store, now: i64) -> Result<bool> {
    const AT_ONCE: usize = PARALLEL * discover::BATCH;
    fn oldest<'a>(items: impl Iterator<Item = (i64, &'a String)>, now: i64) -> Vec<String> {
        let mut old: Vec<_> = items.filter(|(at, _)| now - at >= WEEK).collect();
        old.sort_unstable();
        let old = old.into_iter().take(AT_ONCE);
        old.map(|(_, uri)| uri.clone()).collect()
    }
    let songs = store.songs.iter().map(|(uri, known)| (known.checked, uri));
    let songs = oldest(songs, now);
    let asked = |uri: &String| store.met.get(uri).copied().unwrap_or(0);
    let artists = oldest(store.listeners.keys().map(|uri| (asked(uri), uri)), now);
    if songs.is_empty() && artists.is_empty() {
        return Ok(false);
    }
    let facts = songs.chunks(discover::BATCH);
    let facts = facts.map(|chunk| catalog.discover(discover::facts(chunk)));
    let circles = artists.chunks(discover::BATCH);
    let circles = circles.map(|chunk| catalog.discover(discover::circles(chunk)));
    let (facts, circles) = tokio::try_join!(
        futures::future::try_join_all(facts),
        futures::future::try_join_all(circles),
    )?;
    for (uri, facts) in facts.into_iter().flatten() {
        let Some(known) = store.songs.get_mut(&uri) else {
            continue;
        };
        known.plays = facts.plays.or(known.plays);
        if !facts.tags.is_empty() {
            known.tags = Arc::new(facts.tags);
        }
        if let Some(track) = track_from_json(&facts.song) {
            known.track = Arc::new(track);
        }
    }
    for (uri, (listeners, related)) in circles.into_iter().flatten() {
        if listeners.is_some() {
            store.listeners.insert(uri.clone(), listeners);
        }
        if !related.is_empty() {
            store.related.insert(uri, related);
        }
    }
    // What does not exist anymore needs no other try soon.
    for uri in &songs {
        if let Some(known) = store.songs.get_mut(uri) {
            known.checked = now;
        }
    }
    store.met.extend(artists.into_iter().map(|uri| (uri, now)));
    Ok(true)
}

/// Top songs and a few from the albums, so that not only hits turn up.
async fn songs_by(
    catalog: &Catalog,
    artists: Vec<(discover::Neighbors, Origin)>,
    top: usize,
    albums: usize,
    finds: &mut Finds,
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

/// More by artists the user likes, then by the artists around them, and then
/// by those around the small ones among these.
async fn around_artists(
    catalog: &Catalog,
    galaxy: &Galaxy,
    filter: &Filter<'_>,
    store: &mut Store,
    finds: &mut Finds,
    now: i64,
) -> Result<()> {
    let mut favorites: HashMap<String, f32> = HashMap::new();
    let mut known: HashSet<String> = HashSet::new();
    for star in &galaxy.stars {
        if let (Some(heard), Some(uri)) = (&star.heard, artist_uri(&star.track)) {
            if filter.sounds_right(star) {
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
        .take(ARTISTS)
        .map(|(_, uri)| uri)
        .collect();
    if favorites.is_empty() {
        return Ok(());
    }
    let artists = catalog.discover(discover::neighbors(&favorites)).await?;
    // Who leads to an artist, by name.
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
    for (steps, count) in (1..).zip(RELATED) {
        let strangers = sample(trail.keys().cloned().collect(), STRANGERS);
        meet(catalog, store, strangers.iter().cloned()).await?;
        // The second step is for the kind that the first one hardly reaches.
        let chosen = choose(strangers, store, filter, count, steps > 1);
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
            let listeners = store.listeners.get(uri).copied().flatten();
            if !filter.artist_leads_on(listeners) {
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

/// Artists of the sizes that are typed, or of every size.
fn choose(
    artists: Vec<String>,
    store: &Store,
    filter: &Filter,
    count: usize,
    onward: bool,
) -> Vec<String> {
    let listeners = |uri: &String| store.listeners.get(uri).copied().flatten();
    if onward || filter.asks_for_size() {
        let mut artists = artists;
        artists.retain(|uri| filter.artist_leads_on(listeners(uri)));
        artists.truncate(count);
        return artists;
    }
    let sizes = artists
        .into_iter()
        .map(|uri| (listeners(&uri).map_or(0, artist_size), uri));
    by_size(sizes, count)
}

/// The first of each size in the usual shares. Room that one size leaves goes
/// to the others.
fn by_size<T>(items: impl IntoIterator<Item = (usize, T)>, count: usize) -> Vec<T> {
    let mut left = SHARES.map(|share| (share * count as f32).round() as usize);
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

/// The songs of what was typed lately, the last first, but only so many that
/// others have room as well.
fn searched_for(store: &Store) -> HashSet<&String> {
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

/// Forget finds when there are too many. What fits the wishes stays first,
/// then what was typed before and what suits the user, for artists of every
/// size.
pub fn trim(galaxy: &mut Galaxy, wishes: &Wishes, store: &mut Store) {
    if store.found.len() <= MAX_FOUND {
        return;
    }
    let filter = Filter::new(galaxy, wishes);
    let typed = *wishes != Wishes::default();
    let liked: Vec<&Spot> = {
        let mut stars: Vec<_> = galaxy
            .stars
            .iter()
            .filter(|star| star.heard.as_ref().is_some_and(|heard| heard.liked))
            .collect();
        stars.shuffle(&mut rand::rng());
        stars.iter().take(300).map(|star| &star.spot).collect()
    };
    let typed_before = searched_for(store);
    let mut fit: Vec<(f32, usize, &String)> = galaxy
        .stars
        .iter()
        .filter(|star| star.heard.is_none())
        .filter_map(|star| {
            let nearest = liked
                .iter()
                .map(|other| other.similarity(&star.spot))
                .fold(-1.0, f32::max);
            let wanted = f32::from(u8::from(typed && filter.allows(star)));
            let before = f32::from(u8::from(typed_before.contains(&star.key)));
            let chance = rand::rng().random_range(0.0..0.2);
            Some((
                6.0 * wanted + 3.0 * before + nearest + chance,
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
    ask_again(&left, wishes, store);
}

/// Whatever lost most of its songs can be searched for once more.
fn ask_again(left: &HashSet<&str>, wishes: &Wishes, store: &mut Store) {
    let Store {
        about, searched, ..
    } = store;
    let current = format!("{wishes:?}");
    searched.retain(|asked, _| match about.get(asked) {
        Some(about) => {
            let songs = about.songs.iter();
            let kept = songs.filter(|key| left.contains(key.as_str())).count();
            2 * kept >= about.songs.len()
        }
        None => *asked == current,
    });
}

/// Drop facts about songs that are neither in the library nor found.
pub fn forget(store: &mut Store, collection: &Collection) {
    let library: HashSet<&String> = collection
        .heard
        .values()
        .filter_map(|(track, _)| track.uri.as_ref())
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
    store.met.retain(|uri, _| artists.contains(uri));
    store.listeners.retain(|uri, _| artists.contains(uri));
    store.related.retain(|uri, _| artists.contains(uri));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::gx::galaxy::tests as fixtures;

    #[tokio::test]
    async fn finds_stay_when_only_some_details_could_be_loaded() {
        // Without a connection, nothing new can be learned.
        let catalog = Catalog::new(true);
        let mut store = Store::default();
        let known = fixtures::track("known", "Known", "One");
        fixtures::remember(&mut store, known, "folk", None);
        let finds = |songs: &[&str]| {
            let mut finds = Finds::default();
            let uris = songs.iter().map(|id| format!("spotify:track:{id}"));
            finds.add(uris, &Origin::Artist);
            finds
        };
        let some = finds(&["known", "unknown"]);
        keep(&catalog, &mut store, some).await.unwrap();
        let found: Vec<_> = store.found.keys().collect();
        assert_eq!(found, ["spotify:track:known"]);
        let none = finds(&["unknown"]);
        assert!(keep(&catalog, &mut store, none).await.is_err());
    }

    #[tokio::test]
    async fn playlist_metadata_can_supply_a_song_without_inventing_play_counts() {
        let catalog = Catalog::new(true);
        let mut store = Store::default();
        let mut finds = Finds::default();
        for id in ["playable", "unavailable"] {
            let mut track = fixtures::track(id, "Song", "Artist");
            track.is_playable = id == "playable";
            let uri = track.uri.clone().unwrap();
            finds.add([uri.clone()], &Origin::Artist);
            finds.tracks.insert(uri, track);
        }
        keep(&catalog, &mut store, finds).await.unwrap();
        assert_eq!(store.found.len(), 1);
        let known = &store.songs["spotify:track:playable"];
        assert_eq!(known.checked, 0);
        assert_eq!(known.plays, None);
        assert!(known.tags.is_empty());
    }

    #[test]
    fn narrow_search_starts_with_matching_discoveries_before_popular_favorites() {
        use crate::daemon::gx::{demo, wishes};
        let (mut galaxy, _) = demo::galaxy();
        let inputs = wishes::Inputs {
            sound: "hip hop".into(),
            released: "1990-2000".into(),
            plays: "20k-100k".into(),
            listeners: "200k".into(),
            ..Default::default()
        };
        let (wishes, errors) = wishes::read(&inputs, chrono::Utc::now());
        assert!(errors.is_empty());
        let mut exact = HashSet::new();
        let mut artists = HashSet::new();
        for star in &mut galaxy.stars {
            star.year = Some(2020);
            if star.heard.is_none()
                && star.tags.iter().any(|(tag, _)| tag == "hip hop")
                && exact.len() < FEW_LEADS
                && artists.insert(star.artist.clone())
            {
                star.year = Some(1996);
                star.plays = Some(50_000);
                star.listeners = Some(100_000);
                exact.insert(streamed(star).unwrap().clone());
            }
        }
        let filter = Filter::new(&galaxy, &wishes);
        let questions = starting_points(&galaxy, &wishes, &filter, super::super::now());
        assert_eq!(questions.len(), FEW_LEADS);
        assert!(
            questions
                .iter()
                .flat_map(|q| &q.songs)
                .all(|uri| exact.contains(uri))
        );
        let ask = crate::daemon::gx::picker::Ask {
            wishes: &wishes,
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
    fn what_was_typed_lately_keeps_its_songs() {
        let mut store = Store::default();
        for (term, at, count) in [("old", 1, 2000), ("new", 2, 1000), ("newer", 3, 2000)] {
            let about = crate::daemon::gx::vibe::About {
                songs: (0..count).map(|i| format!("{term} {i}")).collect(),
                ..Default::default()
            };
            store.about.insert(term.into(), about);
            store.searched.insert(term.into(), at);
        }
        let songs = searched_for(&store);
        assert_eq!(songs.len(), 3000);
        assert!(!songs.contains(&"old 1".to_owned()));
    }

    #[test]
    fn what_lost_its_songs_is_searched_for_again() {
        let mut store = Store::default();
        for (term, songs) in [("kept", ["a", "b", "c"]), ("lost", ["c", "d", "e"])] {
            let about = crate::daemon::gx::vibe::About {
                songs: songs.map(str::to_owned).into(),
                ..Default::default()
            };
            store.about.insert(term.into(), about);
        }
        let (now, before) = (Wishes::default(), "other wishes");
        let current = format!("{now:?}");
        for asked in ["kept", "lost", before, &current] {
            store.searched.insert(asked.into(), 1);
        }
        ask_again(&HashSet::from(["a", "b", "c"]), &now, &mut store);
        let mut left: Vec<_> = store.searched.keys().cloned().collect();
        left.sort_unstable();
        assert_eq!(left, [current, "kept".into()]);
    }

    #[test]
    fn sizes_share_the_room_and_leave_none_empty() {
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
