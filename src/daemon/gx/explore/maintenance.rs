//! Refreshes stale metadata and trims stored GX songs and unused entries.
use super::{
    KEEP_CHANCE, KEEP_EARLIER_MATCH, KEEP_MATCH, MAX_FOUND, MAX_REQUESTS, WEEK, seeds::by_size,
};
use crate::{
    daemon::{
        catalog::Catalog,
        gx::{
            criteria::{Criteria, artist_size},
            galaxy::{Collection, Galaxy, Store, artist_uris},
            picker::Filter,
            space::Position,
        },
    },
    spotify::discovery as discover,
};
use anyhow::Result;
use rand::{Rng, seq::SliceRandom};
use std::{collections::HashSet, sync::Arc};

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
        let result = catalog
            .discover(|client| discover::facts(client, chunk))
            .await;
        (chunk, result)
    });
    let audiences = artists.chunks(discover::BATCH).map(|chunk| async move {
        let result = catalog
            .discover(|client| discover::audiences(client, chunk))
            .await;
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

/// Songs for recent Vibe texts, newest first, limited to leave space for
/// others.
pub(super) fn recent_vibe_songs(store: &Store) -> HashSet<&String> {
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
pub(super) fn allow_new_search(left: &HashSet<&str>, criteria: &Criteria, store: &mut Store) {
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
