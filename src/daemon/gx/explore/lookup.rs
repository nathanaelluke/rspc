//! Resolves a Vibe text to a genre, mood, artist, song, album or playlist
//! title.
use super::{
    Found, Recommendations, SEEDS_PER_REQUEST, load_artists, load_metadata, songs_by, store_found,
};
use crate::{
    daemon::{
        catalog::Catalog,
        gx::{
            DAY,
            criteria::Criteria,
            galaxy::{Origin, Store, artist_uri},
            history::key,
            vibe::{VibeResult, contains_words, is_misspelling, plain, words},
            vibe_text::{overlap, without_fillers},
        },
    },
    model::TrackInfo,
    spotify::{
        discovery as discover,
        reads::{Resource, Search, SearchFor, SongList},
        records::{Album, Page, Playlist, SearchResults},
    },
};
use anyhow::Result;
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
    let (mut genre, mut exactly) = (false, false);
    for (tag, _) in store.songs.values().flat_map(|song| song.tags.iter()) {
        if tag == term {
            genre = true;
            exactly = true;
            break;
        }
        if !genre && contains_words(tag, term) {
            genre = true;
        }
    }
    let search = Resource::Search(Search {
        text: term.to_owned(),
        kind: if exactly {
            SearchFor::Playlists
        } else {
            SearchFor::Everything
        },
        limit: 10,
    });
    let found: SearchResults = catalog.read(&search, 0).await?;
    let (share, playlists) = playlists_about(&found.playlists, term);
    let exact = share >= 1.0;
    // Spotify returns results for any text, even nonsense.
    let playlists = if exact || loosely && share >= MIN_TITLE_MATCH {
        playlists
    } else {
        Vec::new()
    };
    let mut meaning = Meaning::default();
    let pages = playlists.into_iter().map(|id| async move {
        let songs = Resource::Songs(SongList::Playlist(id));
        catalog.read::<Page<Option<TrackInfo>>>(&songs, 0).await
    });
    let mut lists = Vec::new();
    let mut tracks = HashMap::new();
    let mut note = |songs: Vec<TrackInfo>| {
        let mut uris = Vec::new();
        for track in songs {
            if let Some(uri) = track.uri.clone() {
                uris.push(uri.clone());
                tracks.entry(uri).or_insert(track);
            }
        }
        uris
    };
    for reply in futures::future::join_all(pages).await {
        match reply {
            Ok(page) => lists.push(note(page.items.into_iter().flatten().collect())),
            Err(error) => meaning.finds.problem = Some(error),
        }
    }
    note(found.tracks.clone());
    if !exactly {
        // Playlist titles show whether the text has another meaning.
        let sure = !exact && !genre;
        let title = meaning
            .finds
            .optional(title_called(catalog, &found, term, &lists, sure, store).await);
        let plays = title.as_ref().and_then(|title| title.plays).unwrap_or(0);
        let certain = match artist_called(&found, term) {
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
        if !certain && let Some(title) = title {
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

/// Prefer an exact artist name. The flag distinguishes exact and fuzzy matches.
fn artist_called(found: &SearchResults, term: &str) -> Option<(bool, String)> {
    let named = |wanted: &dyn Fn(&str) -> bool| {
        let artist = found.artists.iter().find(|artist| wanted(&artist.name))?;
        Some(format!("spotify:artist:{}", artist.id))
    };
    if let Some(uri) = named(&|name| plain(name) == plain(term)) {
        return Some((true, uri));
    }
    let songs = found.tracks.iter();
    let mut songs = songs.map(|track| names_title(term, &track.name, &track.artists));
    let albums = found.albums.iter();
    let mut albums = albums.map(|album| names_title(term, &album.name, &artists_of(album)));
    if songs.any(|named| named.is_some()) || albums.any(|named| named.is_some()) {
        return None;
    }
    named(&|name| is_misspelling(name, term)).map(|uri| (false, uri))
}
fn artists_of(album: &Album) -> Vec<String> {
    album
        .artists
        .iter()
        .map(|artist| artist.name.clone())
        .collect()
}

async fn similar_songs(catalog: &Catalog, artists: &[String], origin: &Origin) -> Result<Found> {
    let mut finds = Found::default();
    if !artists.is_empty() {
        let found = catalog
            .discover(|client| discover::neighbors(client, artists))
            .await?;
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
        catalog.discover(|client| discover::neighbors(client, std::slice::from_ref(&uri))),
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
        catalog
            .discover(|client| discover::more_like(client, &best))
            .await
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
    found: &SearchResults,
    term: &str,
    lists: &[Vec<String>],
    sure: bool,
    store: &mut Store,
) -> Result<Option<Title>> {
    struct SongCandidate {
        certain: bool,
        uri: String,
        name: String,
        plays: Option<u64>,
    }
    struct AlbumCandidate {
        certain: bool,
        uri: String,
        name: String,
        artist: String,
        listeners: u64,
    }

    let listed = |uri: &String| lists.iter().any(|songs| songs.contains(uri));
    // Skip albums named after a genre, such as "City Pop".
    let kind = !sure && share_songs(lists);
    // Titles are not unique, so take the best-known song.
    let songs: Vec<SongCandidate> = found
        .tracks
        .iter()
        .filter_map(|track| {
            let certain = names_title(term, &track.name, &track.artists)?;
            Some(SongCandidate {
                certain,
                uri: track.uri.clone()?,
                name: track.name.clone(),
                plays: None,
            })
        })
        .collect();
    let uris = songs.iter().map(|song| song.uri.clone());
    load_metadata(catalog, store, uris).await?;
    let known = &*store;
    let plays = |uri: &str| known.songs.get(uri).and_then(|song| song.plays);
    let song = songs
        .into_iter()
        .rev()
        .max_by_key(|song| plays(&song.uri))
        .map(|song| SongCandidate {
            plays: plays(&song.uri),
            ..song
        });
    // For albums, compare the listeners of their artists.
    let albums: Vec<AlbumCandidate> = found
        .albums
        .iter()
        .filter_map(|album| {
            let certain = names_title(term, &album.name, &artists_of(album))?;
            let artist = album.artists.first().and_then(|artist| artist.id.as_ref());
            let artist = artist.map_or_else(String::new, |id| format!("spotify:artist:{id}"));
            Some(AlbumCandidate {
                certain,
                uri: album.uri(),
                name: album.name.clone(),
                artist,
                listeners: 0,
            })
        })
        .collect();
    let artists = albums.iter().map(|album| album.artist.clone());
    load_artists(catalog, store, artists.filter(|uri| !uri.is_empty())).await?;
    let listeners = |uri: &str| store.listeners.get(uri).copied().flatten().unwrap_or(0);
    let album = albums
        .into_iter()
        .rev()
        .max_by_key(|album| listeners(&album.artist))
        .map(|album| AlbumCandidate {
            listeners: listeners(&album.artist),
            ..album
        });

    let fame = album.as_ref().map_or(0, |album| {
        album.listeners.saturating_mul(PLAYS_PER_LISTENER)
    });
    if let Some(song) = song
        && song.plays.unwrap_or(0) >= fame
        && (song.certain
            || sure
            || !kind && song.plays.is_some_and(|plays| plays >= MIN_PLAYS)
            || listed(&song.uri))
    {
        return Ok(Some(Title {
            name: song.name,
            songs: vec![song.uri],
            plays: song.plays,
        }));
    }
    let Some(album) =
        album.filter(|album| album.certain || sure || album.listeners >= FAMOUS_LISTENERS)
    else {
        return Ok(None);
    };
    let songs = catalog
        .discover(|client| discover::album_songs(client, std::slice::from_ref(&album.uri)))
        .await?
        .remove(&album.uri);
    let songs = songs.unwrap_or_default();
    if kind && !album.certain && !songs.iter().any(listed) {
        return Ok(None);
    }
    Ok((!songs.is_empty()).then_some(Title {
        name: album.name,
        songs,
        plays: None,
    }))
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
        catalog.discover(|client| discover::more_like(client, &best)),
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
fn playlists_about(playlists: &[Playlist], term: &str) -> (f32, Vec<String>) {
    let mut playlists: Vec<(f32, String)> = playlists
        .iter()
        .map(|playlist| {
            let text = format!("{} {}", playlist.name, playlist.description);
            // Playlist descriptions contain HTML entities.
            let text = text.replace("&#x27;", "'").replace("&amp;", "&");
            // Accept a possessive or plural form of the word.
            let apart = words(&text.replace(['\'', '’'], " "));
            let all: Vec<String> = words(&text).into_iter().chain(apart).collect();
            (overlap(term, &all), playlist.id.clone())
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
    use crate::{model::ArtistRef, spotify::records::Profile};

    #[test]
    fn playlists_need_common_songs_to_be_used() {
        let list = |songs: &str| songs.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(share_songs(&[list("a b c d"), list("a b x"), list("c y")]));
        assert!(!share_songs(&[list("a b c d"), list("a b x"), list("y z")]));
        // The same song twice in one playlist says nothing.
        assert!(!share_songs(&[list("a a b b c c"), list("x")]));
        assert!(!share_songs(&[]));
    }

    #[test]
    fn playlist_lookup_prefers_all_terms() {
        let playlist = |id: &str, name: &str, description: &str| Playlist {
            id: id.into(),
            name: name.into(),
            description: description.into(),
            ..Playlist::default()
        };
        let page = [
            playlist("radio", "Junko Tanaka Radio", ""),
            playlist("own", "JUN TANAKA", ""),
            playlist("fan", "Albums", "from Jun&#x27;s lists (Tanaka)"),
            playlist("other", "Tanaka Zen", ""),
        ];
        let ids = |term| playlists_about(&page, term).1;
        assert_eq!(playlists_about(&page, "jun tanaka").0, 1.0);
        assert_eq!(playlists_about(&page, "jun quiet").0, 0.5);
        assert_eq!(ids("jun tanaka"), ["own", "fan"]);
        assert_eq!(ids("tanaka jun"), ["own", "fan"]);
        assert_eq!(ids("quiet"), ["radio", "own", "fan", "other"]);
        assert_eq!(playlists_about(&page, "quiet").0, 0.0);
        assert!(playlists_about(&[], "quiet").1.is_empty());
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
        let artist = |name: &str| Profile {
            id: name.into(),
            name: name.into(),
        };
        let artists = ["Slowdive Tribute", "Slowdive", "Björk", "Blondie"];
        let mut page = SearchResults {
            artists: artists.map(artist).into(),
            ..SearchResults::default()
        };
        let some = |same, name: &str| Some((same, format!("spotify:artist:{name}")));
        assert_eq!(artist_called(&page, "slowdive"), some(true, "Slowdive"));
        assert_eq!(artist_called(&page, "bjork"), some(true, "Björk"));
        assert_eq!(artist_called(&page, "slodive"), some(false, "Slowdive"));
        assert_eq!(artist_called(&page, "slow"), None);
        assert_eq!(artist_called(&page, "blonde"), some(false, "Blondie"));
        page.albums = vec![Album {
            name: "Blonde".into(),
            artists: vec![ArtistRef {
                id: None,
                name: "Frank Ocean".into(),
            }],
            ..Album::default()
        }];
        assert_eq!(artist_called(&page, "blonde"), None);
    }
}
