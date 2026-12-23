//! Reads the library and looks for songs the user has not heard yet. All
//! results stay in a file on this computer.
use super::{
    galaxy::{Galaxy, Heard, Known, Origin, Star, Store, artist_uri},
    history::folded,
    picker::Filter,
    space::Spot,
    wishes::Wishes,
};
use crate::{
    daemon::catalog::{Catalog, track_from_json},
    model::TrackInfo,
    spotify::discover,
};
use anyhow::Result;
use futures::{StreamExt, stream};
use rand::{RngExt, seq::SliceRandom};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const PARALLEL: usize = 3;
const SEEDS: usize = 24;
const ARTISTS: usize = 40;
const RELATED: usize = 160;
/// Keeps the map readable and its file small.
const MAX_FOUND: usize = 6000;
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
    let artists: Vec<String> = store
        .songs
        .values()
        .filter_map(|known| artist_uri(&known.track))
        .filter(|uri| !store.listeners.contains_key(uri))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let chunks: Vec<Vec<String>> = artists
        .chunks(discover::BATCH)
        .map(<[String]>::to_vec)
        .collect();
    let mut replies = stream::iter(chunks)
        .map(|chunk| async move {
            let listeners = catalog.discover(discover::listeners(&chunk)).await;
            (chunk, listeners)
        })
        .buffer_unordered(PARALLEL);
    while let Some((chunk, listeners)) = replies.next().await {
        match listeners {
            Ok(mut listeners) => {
                for artist in chunk {
                    let count = listeners.remove(&artist);
                    store.listeners.insert(artist, count);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    drop(replies);
    match problem {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Songs that differ from each other, the liked ones more often.
fn seeds<'a>(galaxy: &'a Galaxy, filter: &Filter) -> Vec<&'a Star> {
    let mut rng = rand::rng();
    let mut stars: Vec<(f32, &Star)> = galaxy
        .stars
        .iter()
        .filter(|star| {
            star.track.id.is_some() && !star.spot.sound.is_empty() && filter.allows(star)
        })
        .filter_map(|star| {
            let taste = star.heard.as_ref()?.taste().max(0.1);
            // Weighted sampling: the smallest keys win.
            Some((
                -rng.random_range(f32::MIN_POSITIVE..1.0_f32).ln() / taste,
                star,
            ))
        })
        .collect();
    stars.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut chosen: Vec<&Star> = Vec::new();
    for limit in [0.45, 0.7, 1.1] {
        for (_, star) in &stars {
            if chosen.len() == SEEDS {
                return chosen;
            }
            let similar = |other: &&Star| other.spot.similarity(&star.spot) > limit;
            if !chosen.iter().any(|other| other.key == star.key) && !chosen.iter().any(similar) {
                chosen.push(star);
            }
        }
    }
    chosen
}

#[derive(Default)]
struct Finds(HashMap<String, Origin>);
impl Finds {
    fn add(&mut self, uris: impl IntoIterator<Item = String>, origin: &Origin) {
        for uri in uris {
            self.0.entry(uri).or_insert_with(|| origin.clone());
        }
    }
}

fn sample(mut items: Vec<String>, count: usize) -> Vec<String> {
    items.shuffle(&mut rand::rng());
    items.truncate(count);
    items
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

/// Look for new songs near those that fit the wishes. Returns how many were
/// found; an error only when nothing at all could be loaded.
pub async fn explore(
    catalog: &Arc<Catalog>,
    galaxy: &Galaxy,
    wishes: &Wishes,
    store: &mut Store,
    now: i64,
) -> Result<usize> {
    let filter = Filter::new(wishes);
    let mut finds = Finds::default();
    let mut problem = None;
    let seeds = seeds(galaxy, &filter);
    let uris: Vec<String> = seeds
        .iter()
        .filter_map(|star| star.track.uri.clone())
        .collect();
    let radios: Vec<_> = stream::iter(uris)
        .map(|uri| async move { (uri.clone(), catalog.discover(discover::radio(&uri)).await) })
        .buffer_unordered(PARALLEL)
        .collect()
        .await;
    for (uri, radio) in radios {
        let title = seeds
            .iter()
            .find(|star| star.track.uri.as_ref() == Some(&uri))
            .map(|star| star.track.name.clone())
            .unwrap_or_default();
        match radio {
            Ok(songs) => finds.add(songs, &Origin::Radio { title }),
            Err(error) => problem = Some(error),
        }
    }
    if let Err(error) = around_artists(catalog, galaxy, &filter, &mut finds).await {
        problem = Some(error);
    }
    let mut terms: Vec<(bool, &String)> = Vec::new();
    terms.extend(wishes.artists.iter().map(|name| (true, name)));
    terms.extend(wishes.sounds.iter().map(|name| (false, name)));
    for (is_artist, term) in terms {
        let fresh = store
            .searched
            .get(term)
            .is_some_and(|at| now - at < 7 * DAY);
        if fresh {
            continue;
        }
        let result = if is_artist {
            search_artist(catalog, term, &mut finds).await
        } else {
            search_sound(catalog, term, &mut finds).await
        };
        match result {
            Ok(()) => {
                store.searched.insert(term.clone(), now);
            }
            Err(error) => problem = Some(error),
        }
    }
    if finds.0.is_empty() {
        return problem.map_or(Ok(0), Err);
    }
    if let Some(error) = problem {
        log::debug!("GX: some searches failed: {error:#}");
    }
    learn(catalog, store, finds.0.keys().cloned(), |_, _| ()).await?;
    let mut added = 0;
    for (uri, origin) in finds.0 {
        if store.songs.contains_key(&uri) && !store.found.contains_key(&uri) {
            store.found.insert(uri, origin);
            added += 1;
        }
    }
    trim(galaxy, store);
    Ok(added)
}

async fn around_artists(
    catalog: &Catalog,
    galaxy: &Galaxy,
    filter: &Filter<'_>,
    finds: &mut Finds,
) -> Result<()> {
    let mut favorites: HashMap<String, f32> = HashMap::new();
    for star in galaxy.stars.iter().filter(|star| filter.allows(star)) {
        if let (Some(heard), Some(uri)) = (&star.heard, artist_uri(&star.track)) {
            *favorites.entry(uri).or_default() += heard.taste().max(0.0);
        }
    }
    let known: HashSet<String> = galaxy
        .stars
        .iter()
        .filter(|star| star.heard.is_some())
        .filter_map(|star| artist_uri(&star.track))
        .collect();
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
    let mut related: Vec<(String, String)> = artists
        .values()
        .flat_map(|artist| {
            artist
                .related
                .iter()
                .map(|uri| (uri.clone(), artist.name.clone()))
        })
        .filter(|(uri, _)| !known.contains(uri))
        .collect();
    related.shuffle(&mut rand::rng());
    let mut fans: HashMap<String, String> = related.into_iter().collect();
    let chosen = sample(fans.keys().cloned().collect(), RELATED);
    let by_favorites = artists
        .into_values()
        .map(|artist| (artist, Origin::Artist))
        .collect();
    songs_by(catalog, by_favorites, 10, 4, finds).await?;
    for chunk in chosen.chunks(discover::BATCH) {
        let found = catalog.discover(discover::neighbors(chunk)).await?;
        let others = found
            .into_iter()
            .filter_map(|(uri, artist)| {
                let artist_name = fans.remove(&uri)?;
                Some((
                    artist,
                    Origin::Related {
                        artist: artist_name,
                    },
                ))
            })
            .collect();
        songs_by(catalog, others, 4, 1, finds).await?;
    }
    Ok(())
}

async fn search_artist(catalog: &Arc<Catalog>, name: &str, finds: &mut Finds) -> Result<()> {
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
    let artists = catalog
        .discover(discover::neighbors(std::slice::from_ref(&uri)))
        .await?;
    let origin = |artist: &str| Origin::Related {
        artist: artist.to_owned(),
    };
    let related: Vec<String> = artists
        .values()
        .flat_map(|artist| artist.related.clone())
        .collect();
    let seeds: Vec<String> = artists
        .values()
        .flat_map(|artist| artist.top_tracks.iter().take(3).cloned())
        .collect();
    let display = artists
        .values()
        .next()
        .map_or_else(|| name.to_owned(), |artist| artist.name.clone());
    let own = artists
        .into_values()
        .map(|artist| (artist, origin(&display)))
        .collect();
    songs_by(catalog, own, 10, 20, finds).await?;
    if !related.is_empty() {
        let found = catalog.discover(discover::neighbors(&related)).await?;
        let others = found
            .into_values()
            .map(|artist| (artist, origin(&display)))
            .collect();
        songs_by(catalog, others, 6, 2, finds).await?;
    }
    for seed in seeds {
        let songs = catalog.discover(discover::radio(&seed)).await?;
        finds.add(songs, &origin(&display));
    }
    Ok(())
}

/// Playlists that people named after a genre or mood.
async fn search_sound(catalog: &Arc<Catalog>, term: &str, finds: &mut Finds) -> Result<()> {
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
    let playlists: Vec<String> = page["playlists"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|playlist| playlist["id"].as_str().map(str::to_owned))
        .take(4)
        .collect();
    let origin = Origin::Search {
        term: term.to_owned(),
    };
    for id in playlists {
        let page = catalog
            .get(
                &format!("playlists/{id}/tracks"),
                &[("limit", "100".into()), ("offset", "0".into())],
            )
            .await?;
        let songs = page["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let song = item.get("track").or_else(|| item.get("item"))?;
                song["uri"].as_str().map(str::to_owned)
            })
            .filter(|uri| uri.starts_with("spotify:track:"));
        finds.add(songs, &origin);
    }
    Ok(())
}

/// Forget finds that suit the user least when there are too many.
fn trim(galaxy: &Galaxy, store: &mut Store) {
    if store.found.len() <= MAX_FOUND {
        return;
    }
    let liked: Vec<&Spot> = {
        let mut stars: Vec<_> = galaxy
            .stars
            .iter()
            .filter(|star| star.heard.as_ref().is_some_and(|heard| heard.liked))
            .collect();
        stars.shuffle(&mut rand::rng());
        stars.iter().take(200).map(|star| &star.spot).collect()
    };
    let mut fit: Vec<(f32, String)> = store
        .found
        .keys()
        .map(|uri| {
            let best = store.songs.get(uri).map_or(0.0, |known| {
                let sound = galaxy.words.sound(&known.tags);
                liked
                    .iter()
                    .map(|other| other.sound.similarity(&sound))
                    .fold(0.0, f32::max)
            });
            (best + rand::rng().random_range(0.0..0.3), uri.clone())
        })
        .collect();
    fit.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    for (_, uri) in fit.drain(MAX_FOUND..) {
        store.found.remove(&uri);
    }
}

/// Drop facts about songs that are neither in the library nor found.
pub fn forget(store: &mut Store, heard: &HashMap<String, (TrackInfo, Heard)>) {
    let library: HashSet<&String> = heard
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
}
