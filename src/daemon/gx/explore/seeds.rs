//! Chooses library, discovered, follow-up, and artist seeds for GX searches.
use super::{ArtistCache, MIN_SEEDS, SEEDS, SEEDS_PER_REQUEST};
use crate::daemon::gx::{
    criteria::{Criteria, SIZE_SHARES, artist_size},
    galaxy::{Galaxy, Star, Store},
    picker::Filter,
};
use rand::{Rng, seq::SliceRandom};
use std::collections::HashSet;

/// Songs to send to Spotify in one recommendation request.
pub(super) struct SeedRequest {
    /// The known song that this started from, shown as the reason for a pick.
    pub(super) title: String,
    /// Number of steps from the known song.
    pub(super) steps: u8,
    pub(super) songs: Vec<String>,
}

/// Recommended songs, best first.
#[derive(Clone)]
pub struct Recommendations {
    pub(in crate::daemon::gx::explore) title: Option<String>,
    pub(in crate::daemon::gx::explore) steps: u8,
    pub(in crate::daemon::gx::explore) songs: Vec<String>,
}

pub(super) fn streamed(star: &Star) -> Option<&String> {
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
pub(super) fn matching_seeds(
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
pub(super) fn follow_up(
    answer: &Recommendations,
    store: &Store,
    filter: &Filter,
) -> Option<SeedRequest> {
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

/// Artists whose size matches the criteria, or all sizes if none is set.
pub(super) fn choose_artists(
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
pub(super) fn by_size<T>(items: impl IntoIterator<Item = (usize, T)>, count: usize) -> Vec<T> {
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
