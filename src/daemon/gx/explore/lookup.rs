//! Resolves a Vibe text to a genre, mood, artist, song, album or playlist
//! title.
use super::{
    Found, Recommendations, SEEDS_PER_REQUEST, load_artists, load_metadata, songs_by, store_found,
};
use crate::{
    daemon::{
        catalog::{Catalog, track_from_json},
        gx::{
            DAY,
            criteria::Criteria,
            galaxy::{Origin, Store, artist_uri},
            history::key,
            vibe::{VibeResult, contains_words, is_misspelling, plain, words},
            vibe_text::{overlap, without_fillers},
        },
    },
    spotify::discover,
};
use anyhow::Result;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Artists below this audience need other evidence to match a name.
const MIN_LISTENERS: u64 = 10_000;
/// Minimum play count for an ambiguous song title.
const MIN_PLAYS: u64 = 10_000_000;
/// Minimum artist audience for matching an album by title alone.
const FAMOUS_LISTENERS: u64 = 1_000_000;
/// If a song has more plays per listener of a same-named artist than this, the
/// text means the song.
const PLAYS_PER_LISTENER: u64 = 100;

/// Playlists with a matching title must share this many songs.
const MIN_SHARED_SONGS: usize = 3;

/// Share of the typed words that a playlist title must contain.
const MIN_TITLE_MATCH: f32 = 0.5;

pub const WEEK: i64 = 7 * DAY;

pub fn is_known(
    about: &HashMap<String, VibeResult>,
    searched: &HashMap<String, i64>,
    term: &str,
    now: i64,
) -> bool {
    about.contains_key(term) && searched.get(term).is_some_and(|at| now - at < WEEK)
}

/// Resolve every term, then expand the matching playlists. The error explains
/// why some terms are still unresolved.
pub async fn look_up(
    catalog: &Arc<Catalog>,
    criteria: &Criteria,
    store: &mut Store,
    now: i64,
) -> (Vec<Recommendations>, Option<anyhow::Error>) {
    let mut unanswered = None;
    let mut finds = Found::default();
    let mut playlists = Vec::new();
    let mut meanings: HashMap<&String, Meaning> = HashMap::new();
    for term in &criteria.vibes {
        if is_known(&store.about, &store.searched, term, now) || meanings.contains_key(term) {
            continue;
        }
        match search(catalog, term, store).await {
            Ok(mut meaning) => {
                finds
                    .tracks
                    .extend(std::mem::take(&mut meaning.finds.tracks));
                finds.merge(meaning.finds.songs.clone());
                playlists.extend(meaning.playlists.iter().cloned());
                meanings.insert(term, meaning);
            }
            Err(error) => unanswered = Some(error),
        }
    }
    if let Err(error) = store_found(catalog, store, finds).await {
        return (Vec::new(), Some(error));
    }
    for (term, meaning) in meanings {
        let expected = !meaning.finds.songs.is_empty();
        let songs = meaning.finds.songs.keys();
        let songs = songs
            .filter_map(|uri| {
                let track = &store.songs.get(uri)?.track;
                Some(key(&track.name, track.artists.first()?))
            })
            .collect::<HashSet<_>>();
        if expected && songs.is_empty() {
            // Another term succeeded, but this one is still unanswered.
            unanswered = Some(anyhow::anyhow!("GX could not load the matching songs"));
            continue;
        }
        let about = VibeResult {
            artist: meaning.artist,
            means: meaning.means,
            songs,
        };
        store.about.insert(term.clone(), about);
        // A partial result is useful now, but should not hide a recovered
        // source for a week.
        let at = if meaning.finds.problem.is_some() {
            now - WEEK + 300
        } else {
            now
        };
        store.searched.insert(term.clone(), at);
    }
    (playlists, unanswered)
}

#[derive(Default)]
struct Meaning {
    artist: Option<String>,
    /// Shortened query used when the original sentence had no matches.
    means: Option<String>,
    finds: Found,
    playlists: Vec<Recommendations>,
    /// Track URIs used to disambiguate playlist titles.
    core: HashSet<String>,
}

async fn search(catalog: &Arc<Catalog>, term: &str, store: &mut Store) -> Result<Meaning> {
    let gist = without_fillers(term);
    let vibe_text = !gist.is_empty() && gist != term;
    let meaning = search_for(catalog, term, !vibe_text, store).await?;
    if !vibe_text || !meaning.finds.songs.is_empty() {
        return Ok(meaning);
    }
    let meaning = search_for(catalog, &gist, true, store).await?;
    Ok(Meaning {
        means: Some(gist),
        ..meaning
    })
}

/// `loosely` also accepts titles with only some of the words.
async fn search_for(
    catalog: &Arc<Catalog>,
    term: &str,
    loosely: bool,
    store: &mut Store,
) -> Result<Meaning> {
    // A known genre wins over an artist with the same name.
    let tags = || store.songs.values().flat_map(|song| song.tags.iter());
    let genre = tags().any(|(tag, _)| contains_words(tag, term));
    let exactly = tags().any(|(tag, _)| tag == term);
    let kinds = if exactly {
        "playlist"
    } else {
        "playlist,artist,track,album"
    };
    let query = [
        ("q", term.to_owned()),
        ("type", kinds.into()),
        ("limit", "10".into()),
    ];
    let page = catalog.get("search", &query).await?;
    let (share, playlists) = playlists_about(&page, term);
    let exact = share >= 1.0;
    // Spotify returns results for any text, even nonsense.
    let playlists = if exact || loosely && share >= MIN_TITLE_MATCH {
        playlists
    } else {
        Vec::new()
    };
    let mut meaning = Meaning::default();
    let pages = playlists.into_iter().map(|id| async move {
        let path = format!("playlists/{id}/tracks");
        let part = [("limit", "100".into()), ("offset", "0".into())];
        catalog.get(&path, &part).await
    });
    let mut lists = Vec::new();
    let mut tracks = HashMap::new();
    for reply in futures::future::join_all(pages).await {
        match reply {
            Ok(page) => lists.push(songs_in(&page, &mut tracks)),
            Err(error) => meaning.finds.problem = Some(error),
        }
    }
    for track in items(&page, "tracks").filter_map(track_from_json) {
        if let Some(uri) = track.uri.clone() {
            tracks.entry(uri).or_insert(track);
        }
    }
    if !exactly {
        // Playlist titles show whether the text has another meaning.
        let sure = !exact && !genre;
        let title = meaning
            .finds
            .optional(title_called(catalog, &page, term, &lists, sure, store).await);
        let plays = title.as_ref().and_then(|title| title.plays).unwrap_or(0);
        let found = match artist_called(&page, term) {
            Some((same, uri)) => {
                let least = match (sure, same) {
                    (true, _) => 0,
                    (false, true) => MIN_LISTENERS,
                    // Accept misspelled titles that also contain matching songs.
                    (false, false) => 10 * MIN_LISTENERS,
                };
                let result = Box::pin(add_artist(
                    catalog,
                    uri,
                    plays,
                    &lists,
                    least,
                    store,
                    &mut meaning,
                ))
                .await;
                meaning.finds.optional(result)
            }
            None => false,
        };
        if !found && let Some(title) = title {
            let result = Box::pin(add_title(catalog, title, store, &mut meaning)).await;
            meaning.finds.optional(result);
        }
    }
    // Fall back to playlists with only partly matching titles.
    if exact || meaning.finds.songs.is_empty() {
        let origin = Origin::Search {
            term: term.to_owned(),
        };
        let core = &meaning.core;
        // A name such as "Queen" can also be an ordinary word.
        let about =
            |songs: &Vec<String>| core.is_empty() || songs.iter().any(|uri| core.contains(uri));
        for songs in lists.into_iter().filter(about) {
            meaning.finds.add(songs.iter().cloned(), &origin);
            store.add_list(songs.clone());
            meaning.playlists.push(Recommendations {
                title: None,
                steps: 0,
                songs,
            });
        }
    }
    if meaning.finds.songs.is_empty()
        && let Some(error) = meaning.finds.problem.take()
    {
        return Err(error);
    }
    tracks.retain(|uri, _| meaning.finds.songs.contains_key(uri));
    meaning.finds.tracks = tracks;
    Ok(meaning)
}

fn items<'a>(page: &'a Value, kind: &str) -> impl Iterator<Item = &'a Value> {
    page[kind]["items"].as_array().into_iter().flatten()
}
fn songs_in(page: &Value, tracks: &mut HashMap<String, crate::model::TrackInfo>) -> Vec<String> {
    let songs = page["items"].as_array().into_iter().flatten();
    songs
        .filter_map(|item| {
            let song = item
                .get("track")
                .filter(|v| v.is_object())
                .or_else(|| item.get("item"))?;
            let uri = song["uri"].as_str()?.to_owned();
            if let Some(track) = track_from_json(song) {
                tracks.entry(uri.clone()).or_insert(track);
            }
            Some(uri)
        })
        .filter(|uri| uri.starts_with("spotify:track:"))
        .collect()
}

/// Prefer an exact artist name. The flag distinguishes exact and fuzzy matches.
fn artist_called(page: &Value, term: &str) -> Option<(bool, String)> {
    let named = |wanted: &dyn Fn(&str) -> bool| {
        items(page, "artists")
            .find(|artist| artist["name"].as_str().is_some_and(wanted))
            .and_then(|artist| artist["uri"].as_str())
            .map(str::to_owned)
    };
    if let Some(uri) = named(&|name| plain(name) == plain(term)) {
        return Some((true, uri));
    }
    let titled = |item: &Value| {
        let name = item["name"].as_str().unwrap_or("");
        names_title(term, name, &artists_of(item)).is_some()
    };
    if items(page, "tracks")
        .chain(items(page, "albums"))
        .any(titled)
    {
        return None;
    }
    named(&|name| is_misspelling(name, term)).map(|uri| (false, uri))
}
fn artists_of(item: &Value) -> Vec<String> {
    let artists = item["artists"].as_array().into_iter().flatten();
    artists
        .filter_map(|artist| Some(artist["name"].as_str()?.to_owned()))
        .collect()
}

async fn similar_songs(catalog: &Catalog, artists: &[String], origin: &Origin) -> Result<Found> {
    let mut finds = Found::default();
    if !artists.is_empty() {
        let found = catalog.discover(discover::neighbors(artists)).await?;
        let others = found.into_values().map(|artist| (artist, origin.clone()));
        songs_by(catalog, others.collect(), 6, 2, &mut finds).await;
    }
    Ok(finds)
}

/// Add songs by an artist and similar ones. Returns false if the text probably
/// means something else.
async fn add_artist(
    catalog: &Arc<Catalog>,
    uri: String,
    plays: u64,
    lists: &[Vec<String>],
    least: u64,
    store: &mut Store,
    meaning: &mut Meaning,
) -> Result<bool> {
    let (artists, met) = tokio::join!(
        catalog.discover(discover::neighbors(std::slice::from_ref(&uri))),
        load_artists(catalog, store, [uri.clone()]),
    );
    met?;
    let Some(artist) = artists?.remove(&uri) else {
        return Ok(false);
    };
    let listeners = store.listeners.get(&uri).copied().flatten().unwrap_or(0);
    let listed = lists.iter().flatten();
    let listed = listed.filter(|song| artist.top_tracks.contains(song));
    if !(listeners >= least || listed.count() > 0) || plays / PLAYS_PER_LISTENER > listeners.max(1)
    {
        return Ok(false);
    }
    let origin = Origin::Related {
        artist: artist.name.clone(),
        steps: 1,
    };
    meaning.artist = Some(artist.name.clone());
    let related = artist.related.clone();
    let best: Vec<String> = artist
        .top_tracks
        .iter()
        .take(SEEDS_PER_REQUEST)
        .cloned()
        .collect();
    let finds = &mut meaning.finds;
    let own = songs_by(catalog, vec![(artist, origin.clone())], 10, 20, finds);
    let others = similar_songs(catalog, &related, &origin);
    let alike = async {
        if best.is_empty() {
            return Ok(Vec::new());
        }
        catalog.discover(discover::more_like(&best)).await
    };
    let ((), others, alike) = tokio::join!(own, others, alike);
    meaning.core = finds.songs.keys().cloned().collect();
    let others = finds.optional(others);
    finds.merge(others.songs);
    let alike = finds.optional(alike);
    finds.add(alike.iter().cloned(), &origin);
    if !alike.is_empty() {
        store.add_list(best.into_iter().chain(alike).collect());
    }
    Ok(true)
}

/// A matching song or album.
struct Title {
    name: String,
    /// The song itself, or songs from the album.
    songs: Vec<String>,
    plays: Option<u64>,
}

/// Find a song or album by title, optionally followed by its artist.
async fn title_called(
    catalog: &Arc<Catalog>,
    page: &Value,
    term: &str,
    lists: &[Vec<String>],
    sure: bool,
    store: &mut Store,
) -> Result<Option<Title>> {
    let listed = |uri: &String| lists.iter().any(|songs| songs.contains(uri));
    // Skip albums named after a genre, such as "City Pop".
    let kind = !sure && share_songs(lists);
    // Titles are not unique, so take the best-known song.
    let songs: Vec<(bool, String, String)> = items(page, "tracks")
        .filter_map(track_from_json)
        .filter_map(|track| {
            let certain = names_title(term, &track.name, &track.artists)?;
            Some((certain, track.uri?, track.name))
        })
        .collect();
    let uris = songs.iter().map(|(_, uri, _)| uri.clone());
    load_metadata(catalog, store, uris).await?;
    let known = &*store;
    let plays = |uri: &str| known.songs.get(uri).and_then(|song| song.plays);
    let song = (songs.into_iter().rev()).max_by_key(|(_, uri, _)| plays(uri));
    let song = song.map(|(certain, uri, name)| (certain, plays(&uri), uri, name));
    // For albums, compare the listeners of their artists.
    let albums: Vec<(bool, String, String, String)> = items(page, "albums")
        .filter_map(|album| {
            let name = album["name"].as_str()?;
            let certain = names_title(term, name, &artists_of(album))?;
            let artist = album["artists"][0]["uri"].as_str().unwrap_or("");
            let uri = album["uri"].as_str()?;
            Some((certain, uri.to_owned(), name.to_owned(), artist.to_owned()))
        })
        .collect();
    let artists = albums.iter().map(|(.., artist)| artist.clone());
    load_artists(catalog, store, artists.filter(|uri| !uri.is_empty())).await?;
    let listeners = |uri: &str| store.listeners.get(uri).copied().flatten().unwrap_or(0);
    let album = (albums.into_iter().rev()).max_by_key(|(.., artist)| listeners(artist));
    let album = album.map(|(certain, uri, name, artist)| (certain, listeners(&artist), uri, name));

    let fame = album.as_ref().map_or(0, |(_, listeners, ..)| *listeners);
    if let Some((certain, plays, uri, name)) = song
        && plays.unwrap_or(0) >= fame
        && (certain
            || sure
            || !kind && plays.is_some_and(|plays| plays >= MIN_PLAYS)
            || listed(&uri))
    {
        let songs = vec![uri];
        return Ok(Some(Title { name, songs, plays }));
    }
    let Some((certain, _, uri, name)) =
        album.filter(|(certain, listeners, ..)| *certain || sure || *listeners >= FAMOUS_LISTENERS)
    else {
        return Ok(None);
    };
    let albums = discover::album_songs(std::slice::from_ref(&uri));
    let songs = catalog.discover(albums).await?.remove(&uri);
    let songs = songs.unwrap_or_default();
    if kind && !certain && !songs.iter().any(listed) {
        return Ok(None);
    }
    let plays = None;
    Ok((!songs.is_empty()).then_some(Title { name, songs, plays }))
}

async fn add_title(
    catalog: &Arc<Catalog>,
    title: Title,
    store: &mut Store,
    meaning: &mut Meaning,
) -> Result<()> {
    let origin = Origin::Near {
        title: title.name,
        steps: 1,
    };
    let best: Vec<String> = title
        .songs
        .iter()
        .take(SEEDS_PER_REQUEST)
        .cloned()
        .collect();
    // Recommendations for an album are mostly by the same artist, so mix in
    // others.
    meaning
        .finds
        .optional(load_metadata(catalog, store, best.iter().cloned()).await);
    let artist = best.first().and_then(|uri| store.songs.get(uri));
    let artist = artist.and_then(|song| artist_uri(&song.track));
    let related = artist.and_then(|uri| store.related.get(&uri).cloned());
    let related = related.unwrap_or_default();
    let (alike, others) = tokio::join!(
        catalog.discover(discover::more_like(&best)),
        similar_songs(catalog, &related, &origin),
    );
    let others = meaning.finds.optional(others);
    meaning.finds.merge(others.songs);
    let alike = meaning.finds.optional(alike);
    meaning.core = title.songs.iter().cloned().collect();
    let all: Vec<String> = title.songs.into_iter().chain(alike).collect();
    store.add_list(all.clone());
    meaning.finds.add(all.iter().cloned(), &origin);
    meaning.playlists.push(Recommendations {
        title: None,
        steps: 1,
        songs: all,
    });
    Ok(())
}

/// Whether these playlists have enough songs in common.
fn share_songs(lists: &[Vec<String>]) -> bool {
    let mut seen = HashMap::new();
    for songs in lists {
        for uri in songs.iter().collect::<HashSet<_>>() {
            *seen.entry(uri).or_insert(0) += 1;
        }
    }
    seen.values().filter(|times| **times > 1).count() >= MIN_SHARED_SONGS
}

/// Whether the text is this title, optionally with its artists. True if the
/// artists were included.
fn names_title(term: &str, title: &str, artists: &[String]) -> Option<bool> {
    let typed = words(term);
    // "Hallelujah - Remastered 2009" and "Money (feat. ...)"
    let full = words(title);
    let short = title.split(" - ").next().unwrap_or(title);
    let short = words(short.split(['(', '[']).next().unwrap_or(short));
    if typed == full || typed == short {
        return Some(false);
    }
    let artists: HashSet<String> = artists.iter().flat_map(|name| words(name)).collect();
    [full, short].into_iter().find_map(|title| {
        let rest = |typed: &[String]| {
            !typed.is_empty()
                && typed.iter().any(|word| artists.contains(word))
                && (typed.iter()).all(|word| word == "by" || artists.contains(word))
        };
        let found = !title.is_empty()
            && (typed.strip_prefix(title.as_slice()).is_some_and(rest)
                || typed.strip_suffix(title.as_slice()).is_some_and(rest));
        found.then_some(true)
    })
}

/// Return the highest fraction of matching query words and up to four
/// playlists with that score. Match whole words so "jun" excludes "junko".
fn playlists_about(page: &Value, term: &str) -> (f32, Vec<String>) {
    let mut playlists: Vec<(f32, String)> = items(page, "playlists")
        .filter_map(|playlist| {
            let text = ["name", "description"].map(|key| playlist[key].as_str().unwrap_or(""));
            // Playlist descriptions contain HTML entities.
            let text = text.join(" ").replace("&#x27;", "'").replace("&amp;", "&");
            // Accept a possessive or plural form of the word.
            let apart = words(&text.replace(['\'', '’'], " "));
            let all: Vec<String> = words(&text).into_iter().chain(apart).collect();
            Some((overlap(term, &all), playlist["id"].as_str()?.to_owned()))
        })
        .collect();
    let most = playlists
        .iter()
        .map(|(share, _)| *share)
        .fold(0.0, f32::max);
    playlists.retain(|(share, _)| *share >= most);
    (
        most,
        playlists.into_iter().map(|(_, id)| id).take(4).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn playlists_agree_when_several_songs_are_in_more_than_one() {
        let list = |songs: &str| songs.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(share_songs(&[list("a b c d"), list("a b x"), list("c y")]));
        assert!(!share_songs(&[list("a b c d"), list("a b x"), list("y z")]));
        // The same song twice in one playlist says nothing.
        assert!(!share_songs(&[list("a a b b c c"), list("x")]));
        assert!(!share_songs(&[]));
    }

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
        let ids = |term| playlists_about(&page, term).1;
        assert_eq!(playlists_about(&page, "jun tanaka").0, 1.0);
        assert_eq!(playlists_about(&page, "jun quiet").0, 0.5);
        assert_eq!(ids("jun tanaka"), ["own", "fan"]);
        assert_eq!(ids("tanaka jun"), ["own", "fan"]);
        assert_eq!(ids("quiet"), ["radio", "own", "fan", "other"]);
        assert_eq!(playlists_about(&page, "quiet").0, 0.0);
        assert!(playlists_about(&json!({}), "quiet").1.is_empty());
    }

    #[test]
    fn songs_are_found_with_and_without_their_artist() {
        let names =
            |term, title| names_title(term, title, &["The Weeknd".into(), "Ariana Grande".into()]);
        assert_eq!(names("blinding lights", "Blinding Lights"), Some(false));
        assert_eq!(
            names("blinding lights", "Blinding Lights - Remix"),
            Some(false)
        );
        assert_eq!(
            names("save your tears", "Save Your Tears (Remix)"),
            Some(false)
        );
        for term in [
            "blinding lights the weeknd",
            "blinding lights by weeknd",
            "weeknd blinding lights",
        ] {
            assert_eq!(names(term, "Blinding Lights"), Some(true), "{term}");
        }
        for term in [
            "lights",
            "blinding lights abba",
            "blinding lights by",
            "the weeknd",
        ] {
            assert_eq!(names(term, "Blinding Lights"), None, "{term}");
        }
    }

    #[test]
    fn misspelled_artists_are_found() {
        let artist = |name: &str| json!({"name": name, "uri": name});
        let mut page = json!({"artists":{"items":[artist("Slowdive Tribute"), artist("Slowdive"), artist("Björk"), artist("Blondie")]}});
        let some = |same, name: &str| Some((same, name.to_owned()));
        assert_eq!(artist_called(&page, "slowdive"), some(true, "Slowdive"));
        assert_eq!(artist_called(&page, "bjork"), some(true, "Björk"));
        assert_eq!(artist_called(&page, "slodive"), some(false, "Slowdive"));
        assert_eq!(artist_called(&page, "slow"), None);
        assert_eq!(artist_called(&page, "blonde"), some(false, "Blondie"));
        page["albums"] =
            json!({"items":[{"name": "Blonde", "artists": [{"name": "Frank Ocean"}]}]});
        assert_eq!(artist_called(&page, "blonde"), None);
    }
}
