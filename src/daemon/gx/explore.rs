//! Reads the library and looks for songs the user has not heard yet, one step
//! after another away from what they like. All results stay in a file on this
//! computer.
use super::{
    galaxy::{Collection, Galaxy, Known, Origin, Star, Store, artist_uri},
    history::folded,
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
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const PARALLEL: usize = 3;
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
const MAX_FOUND: usize = 7000;
pub const DAY: i64 = 24 * 60 * 60;

/// Load what is not known yet about these songs and their artists.
/// `progress` receives the number of finished and of all songs.
pub async fn learn(
    catalog: &Catalog,
    store: &mut Store,
    uris: impl IntoIterator<Item = String>,
    progress: impl Fn(usize, usize),
) -> Result<()> {
    let missing: Vec<String> = uris
        .into_iter()
        .collect::<HashSet<_>>()
        .into_iter()
        .filter(|uri| uri.starts_with("spotify:track:") && !store.songs.contains_key(uri))
        .collect();
    let total = missing.len();
    let chunks: Vec<Vec<String>> = missing
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move {
            let facts = catalog.discover(discover::facts(&chunk)).await;
            (chunk.len(), facts)
        })
        .buffer_unordered(PARALLEL);
    let (mut done, mut problem) = (0, None);
    while let Some((count, facts)) = replies.next().await {
        done += count;
        match facts {
            Ok(facts) => {
                for (uri, facts) in facts {
                    let Some(track) = track_from_json(&facts.song) else {
                        continue;
                    };
                    let known = Known {
                        track,
                        plays: facts.plays,
                        tags: facts.tags,
                        tempo: facts.tempo,
                        at: None,
                    };
                    store.songs.insert(uri, known);
                }
                progress(done, total);
            }
            Err(error) => problem = Some(error),
        }
    }
    drop(replies);
    let artists: HashSet<String> = store
        .songs
        .values()
        .filter_map(|known| artist_uri(&known.track))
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
struct Answer {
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
            let listeners = artist_uri(&known.track)
                .and_then(|artist| store.listeners.get(&artist).copied().flatten());
            filter.leads_on(known, listeners) && artists.insert(known.track.artists.first())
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
    problem: Option<anyhow::Error>,
}
impl Finds {
    fn add(&mut self, uris: impl IntoIterator<Item = String>, origin: &Origin) {
        for uri in uris {
            self.songs.entry(uri).or_insert_with(|| origin.clone());
        }
    }
    fn check(&mut self, result: Result<()>) {
        if let Err(error) = result {
            self.problem = Some(error);
        }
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

/// Look for new songs near those that fit the wishes. Returns how many were
/// found; an error only when nothing at all could be loaded.
pub async fn explore(
    catalog: &Arc<Catalog>,
    galaxy: &Galaxy,
    wishes: &Wishes,
    store: &mut Store,
    now: i64,
) -> Result<usize> {
    let mut finds = Finds::default();
    let filter = Filter::new(wishes);
    let mut questions = leads(galaxy, &filter, now);
    // Nothing in the library may be as small or as old as what was typed. The
    // way there still starts from it.
    let wider = Wishes {
        released: None,
        listened: None,
        plays: None,
        listeners: None,
        ..wishes.clone()
    };
    if questions.len() < FEW_LEADS && wider != *wishes {
        questions.extend(leads(galaxy, &Filter::new(&wider), now));
    }
    let playlists = search(catalog, wishes, store, &mut finds, now).await;
    if !playlists.is_empty() {
        let songs = playlists.iter().flat_map(|answer| answer.songs.clone());
        let learned = learn(catalog, store, songs, |_, _| ()).await;
        finds.check(learned);
        questions.extend(
            playlists
                .iter()
                .filter_map(|answer| onward(answer, store, &filter)),
        );
    }
    // What Spotify answers is about as popular as what it is asked about, so
    // the way to other sizes takes several steps.
    let steps = if wishes.sized() { 3 } else { 2 };
    for step in 1..=steps {
        let mut answers = ask(catalog, questions, store, &mut finds).await;
        if step == steps {
            break;
        }
        let songs = answers.iter().flat_map(|answer| answer.songs.clone());
        let learned = learn(catalog, store, songs, |_, _| ()).await;
        finds.check(learned);
        if !wishes.sized() {
            answers.shuffle(&mut rand::rng());
        }
        questions = answers
            .iter()
            .filter_map(|answer| onward(answer, store, &filter))
            .take(if wishes.sized() { LEADS } else { ONWARD })
            .collect();
    }
    let trail = around_artists(catalog, galaxy, &filter, store, &mut finds, now).await;
    finds.check(trail);
    if finds.songs.is_empty() {
        return finds.problem.map_or(Ok(0), Err);
    }
    if let Some(error) = finds.problem {
        log::debug!("GX: some searches failed: {error:#}");
    }
    learn(catalog, store, finds.songs.keys().cloned(), |_, _| ()).await?;
    let mut added = 0;
    for (uri, origin) in finds.songs {
        if store.songs.contains_key(&uri) && !store.found.contains_key(&uri) {
            store.found.insert(uri, origin);
            added += 1;
        }
    }
    Ok(added)
}

/// Look up what is typed unless that was done lately. Returns the playlists
/// that it led to.
async fn search(
    catalog: &Arc<Catalog>,
    wishes: &Wishes,
    store: &mut Store,
    finds: &mut Finds,
    now: i64,
) -> Vec<Answer> {
    let artists = wishes.artists.iter().map(|name| (true, name));
    let sounds = wishes.sounds.iter().map(|name| (false, name));
    let mut playlists = Vec::new();
    for (is_artist, term) in artists.chain(sounds) {
        let last = store.searched.get(term);
        if last.is_some_and(|at| now - at < 7 * DAY) {
            continue;
        }
        let result = if is_artist {
            search_artist(catalog, term, store, finds).await
        } else {
            search_sound(catalog, term, store, finds)
                .await
                .map(|found| playlists.extend(found))
        };
        if result.is_ok() {
            store.searched.insert(term.clone(), now);
        }
        finds.check(result);
    }
    playlists
}

/// Top songs and a few from the albums, so that not only hits turn up.
async fn songs_by(
    catalog: &Catalog,
    artists: Vec<(discover::Neighbors, Origin)>,
    top: usize,
    albums: usize,
    finds: &mut Finds,
) -> Result<()> {
    let mut wanted: Vec<(String, Origin)> = Vec::new();
    for (artist, origin) in artists {
        finds.add(artist.top_tracks.into_iter().take(top), &origin);
        let chosen = sample(artist.albums, albums);
        wanted.extend(chosen.into_iter().map(|album| (album, origin.clone())));
    }
    for chunk in wanted.chunks(discover::BATCH) {
        let albums: Vec<_> = chunk.iter().map(|(album, _)| album.clone()).collect();
        let mut songs = catalog.discover(discover::album_songs(&albums)).await?;
        for (album, origin) in chunk {
            finds.add(sample(songs.remove(album).unwrap_or_default(), 3), origin);
        }
    }
    Ok(())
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
    songs_by(catalog, by_favorites, 10, 4, finds).await?;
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
            songs_by(catalog, others, 4, 1, finds).await?;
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

async fn search_artist(
    catalog: &Arc<Catalog>,
    name: &str,
    store: &mut Store,
    finds: &mut Finds,
) -> Result<()> {
    let page = catalog
        .get(
            "search",
            &[
                ("q", name.to_owned()),
                ("type", "artist".into()),
                ("limit", "10".into()),
            ],
        )
        .await?;
    let uri = page["artists"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|artist| {
            artist["name"]
                .as_str()
                .is_some_and(|found| folded(found) == folded(name))
        })
        .and_then(|artist| artist["uri"].as_str());
    let Some(uri) = uri.map(str::to_owned) else {
        return Ok(());
    };
    let mut artists = catalog
        .discover(discover::neighbors(std::slice::from_ref(&uri)))
        .await?;
    let Some(artist) = artists.remove(&uri) else {
        return Ok(());
    };
    let origin = Origin::Related {
        artist: artist.name.clone(),
        steps: 1,
    };
    let related = artist.related.clone();
    let best: Vec<String> = artist.top_tracks.iter().take(TOGETHER).cloned().collect();
    songs_by(catalog, vec![(artist, origin.clone())], 10, 20, finds).await?;
    if !related.is_empty() {
        let found = catalog.discover(discover::neighbors(&related)).await?;
        let others = found
            .into_values()
            .map(|artist| (artist, origin.clone()))
            .collect();
        songs_by(catalog, others, 6, 2, finds).await?;
    }
    if !best.is_empty() {
        let songs = catalog.discover(discover::more_like(&best)).await?;
        finds.add(songs.iter().cloned(), &origin);
        store.add_list(best.into_iter().chain(songs).collect());
    }
    Ok(())
}

/// Playlists that people named after a genre or mood.
async fn search_sound(
    catalog: &Arc<Catalog>,
    term: &str,
    store: &mut Store,
    finds: &mut Finds,
) -> Result<Vec<Answer>> {
    let page = catalog
        .get(
            "search",
            &[
                ("q", term.to_owned()),
                ("type", "playlist".into()),
                ("limit", "10".into()),
            ],
        )
        .await?;
    let playlists = playlists_about(&page, term);
    let origin = Origin::Search {
        term: term.to_owned(),
    };
    let mut answers = Vec::new();
    for id in playlists {
        let page = catalog
            .get(
                &format!("playlists/{id}/tracks"),
                &[("limit", "100".into()), ("offset", "0".into())],
            )
            .await?;
        let songs: Vec<String> = page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let song = item.get("track").or_else(|| item.get("item"))?;
                song["uri"].as_str().map(str::to_owned)
            })
            .filter(|uri| uri.starts_with("spotify:track:"))
            .collect();
        finds.add(songs.iter().cloned(), &origin);
        store.add_list(songs.clone());
        answers.push(Answer {
            title: None,
            steps: 0,
            songs,
        });
    }
    Ok(answers)
}

/// The first playlists whose title or description has all that was typed. For
/// "jun" Spotify also answers "junko", which is about something else.
fn playlists_about(page: &Value, term: &str) -> Vec<String> {
    let words = |text: &str| -> HashSet<String> {
        text.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let wanted = words(term);
    let mut playlists: Vec<(bool, String)> = page["playlists"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|playlist| {
            let text = ["name", "description"].map(|key| playlist[key].as_str().unwrap_or(""));
            let exact = wanted.is_subset(&words(&text.join(" ")));
            Some((exact, playlist["id"].as_str()?.to_owned()))
        })
        .collect();
    if playlists.iter().any(|(exact, _)| *exact) {
        playlists.retain(|(exact, _)| *exact);
    }
    playlists.into_iter().map(|(_, id)| id).take(4).collect()
}

/// Forget finds when there are too many. What fits the wishes stays first,
/// then what suits the user, for artists of every size.
pub fn trim(galaxy: &Galaxy, wishes: &Wishes, store: &mut Store) {
    if store.found.len() <= MAX_FOUND {
        return;
    }
    let filter = Filter::new(wishes);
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
            let chance = rand::rng().random_range(0.0..0.2);
            Some((
                3.0 * wanted + nearest + chance,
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
        .filter_map(|known| artist_uri(&known.track))
        .collect();
    store.listeners.retain(|uri, _| artists.contains(uri));
    store.related.retain(|uri, _| artists.contains(uri));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn playlists_must_have_every_typed_word_unless_none_does() {
        let playlist = |id: &str, name: &str, description: &str| json!({"id":id,"name":name,"description":description});
        let page = json!({"playlists":{"items":[
            playlist("radio", "Junko Tanaka Radio", ""),
            playlist("own", "JUN TANAKA", ""),
            null,
            playlist("fan", "Albums", "from Jun&#x27;s lists (Tanaka)"),
            playlist("other", "Tanaka Zen", ""),
        ]}});
        assert_eq!(playlists_about(&page, "jun tanaka"), ["own", "fan"]);
        assert_eq!(playlists_about(&page, "tanaka jun"), ["own", "fan"]);
        assert_eq!(
            playlists_about(&page, "quiet"),
            ["radio", "own", "fan", "other"]
        );
        assert!(playlists_about(&json!({}), "quiet").is_empty());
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
