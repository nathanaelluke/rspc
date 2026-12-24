//! Chooses what plays next: a few similar songs, then a few from elsewhere.
use super::{
    galaxy::{Galaxy, Known, Origin, Star},
    history::{History, folded, month},
    space::Spot,
    wishes::{SHARES, Wishes, artist_size},
};
use crate::model::TrackInfo;
use rand::{Rng, RngExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

const DAY: i64 = 24 * 60 * 60;
/// A known song rests this long after it was played.
const REST_DAYS: i64 = 3;
/// Offered songs are not offered again soon, even if they were not played.
const OFFERED: usize = 400;
const REGIONS: usize = 8;
const ARTISTS: usize = 12;
/// Songs that the user knows to start a batch from. What suits all of them
/// says more than what suits one.
const ANCHORS: usize = 5;
/// How much worse a song may fit for the sake of an artist of another size.
const PRICE_OF_SIZE: f32 = 0.3;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pick {
    pub uri: String,
    pub reason: String,
    pub heard: bool,
    pub at: [f32; 2],
}
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    pub name: String,
    pub picks: Vec<Pick>,
}

/// What earlier batches mean for the next one.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    offered: VecDeque<String>,
    artists: VecDeque<String>,
    /// How far the promised shares are behind.
    heard_due: f32,
    known_due: f32,
    /// The same for new songs by artists of each size.
    sizes_due: [f32; SHARES.len()],
    /// Where the last batches were on the map.
    regions: VecDeque<[f32; 2]>,
    #[serde(skip)]
    centers: VecDeque<Spot>,
}
impl Memory {
    /// The size that is furthest behind its share.
    fn owed_size(&self) -> usize {
        let behind = |size: &usize| self.sizes_due[*size] + SHARES[*size];
        (0..SHARES.len())
            .max_by(|a, b| behind(a).total_cmp(&behind(b)))
            .unwrap_or(0)
    }
    fn pay_size(&mut self, size: usize) {
        for (due, share) in self.sizes_due.iter_mut().zip(SHARES) {
            *due += share;
        }
        self.sizes_due[size] -= 1.0;
        // What cannot be found is not owed forever.
        for due in &mut self.sizes_due {
            *due = due.clamp(-2.0, 2.0);
        }
    }
    fn remember(&mut self, star: &Star) {
        self.offered.push_back(star.key.clone());
        while self.offered.len() > OFFERED {
            self.offered.pop_front();
        }
        self.artists.push_back(star.artist.clone());
        while self.artists.len() > ARTISTS {
            self.artists.pop_front();
        }
    }
}

/// Which songs fit the wishes, before any judgement of taste.
pub struct Filter<'a> {
    wishes: &'a Wishes,
    artists: Vec<String>,
}
impl<'a> Filter<'a> {
    pub fn new(wishes: &'a Wishes) -> Self {
        Self {
            wishes,
            artists: wishes.artists.iter().map(|name| folded(name)).collect(),
        }
    }
    pub fn asks_for_artist(&self, star: &Star) -> bool {
        star.track
            .artists
            .iter()
            .any(|name| self.artists.contains(&folded(name)))
    }
    fn has(tags: &[(String, f32)], origin: Option<&Origin>, term: &str) -> bool {
        tags.iter().any(|(tag, _)| contains_words(tag, term))
            || matches!(origin, Some(Origin::Search { term: found }) if found == term)
    }
    fn sound(&self, tags: &[(String, f32)], origin: Option<&Origin>, track: &TrackInfo) -> bool {
        let wishes = self.wishes;
        let has = |term: &String| Self::has(tags, origin, term);
        (wishes.sounds.is_empty() || wishes.sounds.iter().any(has))
            && !wishes.avoid.iter().any(|term| {
                has(term) || (track.artists.iter()).any(|name| folded(name) == folded(term))
            })
    }
    /// Genres, moods and artists, but none of the numbers.
    pub fn sounds_right(&self, star: &Star) -> bool {
        self.sound(&star.tags, star.origin.as_ref(), &star.track)
    }
    /// Whether to look for more songs around this one: when it is as popular as
    /// what is typed, or else when it is by an artist few people know.
    pub fn leads_on(&self, song: &Known, listeners: Option<u64>) -> bool {
        self.sound(&song.tags, None, &song.track)
            && within(self.wishes.plays, song.plays)
            && self.artist_leads_on(listeners)
    }
    pub fn artist_leads_on(&self, listeners: Option<u64>) -> bool {
        if self.wishes.sized() {
            within(self.wishes.listeners, listeners)
        } else {
            listeners.is_none_or(|count| artist_size(count) == 0)
        }
    }
    pub fn asks_for_size(&self) -> bool {
        self.wishes.listeners.is_some()
    }
    /// How much a song is what was typed: "jazz" more than "jazz blues".
    fn strength(&self, star: &Star) -> f32 {
        star.tags
            .iter()
            .flat_map(|(tag, weight)| {
                self.wishes.sounds.iter().map(move |term| {
                    if tag == term {
                        *weight
                    } else if contains_words(tag, term) {
                        weight * 0.6
                    } else {
                        0.0
                    }
                })
            })
            .fold(0.0, f32::max)
    }
    /// The limits that hold for every pick.
    pub fn allows(&self, star: &Star) -> bool {
        let wishes = self.wishes;
        self.sounds_right(star)
            && wishes.released.is_none_or(|(first, last)| {
                star.year.is_some_and(|year| (first..=last).contains(&year))
            })
            && within(wishes.plays, star.plays)
            && within(wishes.listeners, star.listeners)
            && star.heard.as_ref().is_none_or(|_| self.in_period(star))
    }
    fn in_period(&self, star: &Star) -> bool {
        let (Some((start, end)), Some(heard)) = (self.wishes.listened, &star.heard) else {
            return true;
        };
        let covers = |at: i64| (start..end).contains(&at);
        heard.added.is_some_and(covers)
            || [heard.listening.first, heard.listening.last]
                .into_iter()
                .flatten()
                .any(covers)
            || {
                let first = if start == i64::MIN {
                    i32::MIN
                } else {
                    month(start)
                };
                let last = if end == i64::MAX {
                    i32::MAX
                } else {
                    month(end - 1)
                };
                heard.listening.months.range(first..=last).next().is_some()
            }
    }
    /// Whether a batch may start from this song.
    fn may_lead(&self, star: &Star) -> bool {
        !star.spot.direction.is_empty() && (self.artists.is_empty() || self.asks_for_artist(star))
    }
}
fn within(range: Option<(u64, u64)>, value: Option<u64>) -> bool {
    range.is_none_or(|(least, most)| value.is_some_and(|value| (least..=most).contains(&value)))
}
/// "folk" is part of "indie folk", but "rap" is not part of "trap".
fn contains_words(tag: &str, term: &str) -> bool {
    tag.match_indices(term).any(|(at, _)| {
        !tag[..at].ends_with(char::is_alphanumeric)
            && !tag[at + term.len()..].starts_with(char::is_alphanumeric)
    })
}

/// The same for the usual mix of old and new songs and artists.
const PRICE_OF_SHARE: f32 = 0.25;
/// How many songs around a typed artist may start a batch in their place.
const NEIGHBORS: usize = 30;
/// How much further away than the closest one they may be.
const NEIGHBORHOOD: f32 = 0.15;

struct Candidate<'a> {
    star: &'a Star,
    known_artist: bool,
    /// Everything but the fit with the batch.
    value: f32,
}

/// Choose the next batch. Returns nothing when no song fits the wishes.
pub fn next_batch(
    galaxy: &Galaxy,
    wishes: &Wishes,
    history: &History,
    memory: &mut Memory,
    now: i64,
    rng: &mut impl Rng,
) -> Option<Batch> {
    let filter = Filter::new(wishes);
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    let allowed: Vec<&Star> = galaxy
        .stars
        .iter()
        .filter(|star| filter.allows(star))
        .collect();
    let rested = |star: &Star| {
        let last = history.songs().get(&star.key).and_then(|heard| heard.last);
        last.is_none_or(|last| now - last > REST_DAYS * DAY)
    };
    let mut free: Vec<&Star> = allowed
        .iter()
        .copied()
        .filter(|star| {
            !offered.contains(star.key.as_str())
                && (star.heard.is_some() || !history.heard(&star.key))
                && rested(star)
        })
        .collect();
    // A small selection repeats rather than ends, but new songs stay new.
    if free.len() < wishes.batch {
        free = allowed
            .iter()
            .copied()
            .filter(|star| star.heard.is_some() || !history.heard(&star.key))
            .collect();
        // What came longest ago comes back first.
        let turns: HashMap<&str, usize> = (memory.offered.iter())
            .enumerate()
            .map(|(turn, key)| (key.as_str(), turn + 1))
            .collect();
        free.sort_by_key(|star| turns.get(star.key.as_str()).copied().unwrap_or(0));
        free.truncate((free.len() / 2).max(wishes.batch));
    }
    if free.is_empty() {
        return None;
    }
    // Artists that nobody knows are a mistake, not a wish for anything.
    if !wishes.artists.is_empty() && !(galaxy.stars.iter()).any(|star| filter.asks_for_artist(star))
    {
        return None;
    }
    let homes = homes(galaxy, &filter);
    let leader = lead(galaxy, &filter, &allowed, &free, &homes, memory, now, rng);
    let mut anchors = Spot::mean(
        std::iter::once(leader)
            .chain(galaxy.company(leader, ANCHORS - 1, |star| filter.allows(star)))
            .collect::<Vec<_>>()
            .iter()
            .map(|star| &star.spot),
    );
    // The company of a song may lead away from the artist that was typed.
    if let Some((_, home)) = nearest(&homes, &leader.spot) {
        anchors = Spot::mean([&anchors, home]);
    }
    let candidates: Vec<Candidate> = free
        .iter()
        .map(|star| {
            let fondness = galaxy
                .fondness
                .get(&star.artist)
                .copied()
                .unwrap_or_default();
            Candidate {
                star,
                known_artist: fondness > 0.0,
                value: value(star, fondness, &filter, memory, now),
            }
        })
        .collect();

    let size = wishes.batch;
    let heard = quota(&mut memory.heard_due, wishes.heard.unwrap_or(0.5), size);
    let known = quota(
        &mut memory.known_due,
        wishes.known.unwrap_or(0.5),
        size - heard,
    );
    let mut chosen: Vec<&Star> = Vec::new();
    let (mut heard_left, mut new_left) = (heard, size - heard);
    let mut known_left = known;
    let mut noise: Vec<f32> = Vec::with_capacity(candidates.len());
    noise.extend((0..candidates.len()).map(|_| rng.random_range(0.0..0.12)));
    for _ in 0..size {
        // Spread both kinds over the batch and begin with a familiar song.
        let want_heard = heard_left * (size - heard).max(1) >= new_left * heard.max(1)
            && heard_left > 0
            || new_left == 0;
        let want_known = known_left > 0;
        let want_size = (!want_heard && !wishes.sized()).then(|| memory.owed_size());
        // Two parts what the batch starts from, one part all that follow.
        let around = Spot::mean(
            [&anchors, &anchors]
                .into_iter()
                .chain(chosen.iter().map(|star| &star.spot)),
        );
        let previous = chosen.last().map_or(&leader.spot, |star| &star.spot);
        let best = |strict: u8| {
            candidates
                .iter()
                .zip(&noise)
                .filter(|(c, _)| {
                    let fits = c.star.heard.is_some() == want_heard;
                    let artist = c.star.heard.is_some() || c.known_artist == want_known;
                    let sized = want_size.is_none_or(|wanted| {
                        // An unknown size may be any.
                        c.star
                            .listeners
                            .is_none_or(|count| artist_size(count) == wanted)
                    });
                    let same = chosen.iter().filter(|s| s.artist == c.star.artist).count();
                    let limit = if filter.asks_for_artist(c.star) { 2 } else { 1 };
                    !chosen.iter().any(|star| star.key == c.star.key)
                        && match strict {
                            0 => fits && artist && same < limit && sized,
                            1 => fits && artist && same < limit,
                            2 => fits && same < limit,
                            3 => fits,
                            4 => same < limit,
                            _ => true,
                        }
                })
                .map(|(c, noise)| {
                    let fit =
                        c.star.spot.similarity(&around) + 0.2 * c.star.spot.similarity(previous);
                    (fit + c.value + noise, c)
                })
                .max_by(|a, b| a.0.total_cmp(&b.0))
        };
        let fitting = (1..6).find_map(best);
        let Some(mut choice) = best(0)
            .filter(|(value, _)| fitting.is_none_or(|(most, _)| most - value < PRICE_OF_SIZE))
            .or(fitting)
        else {
            break;
        };
        // Shares that nobody typed must not bring in songs of another kind,
        // which the rest of the batch would follow.
        for (typed, strict) in [(wishes.known, 2), (wishes.heard, 4)] {
            if typed.is_none()
                && let Some(other) = best(strict)
                && other.0 - choice.0 > PRICE_OF_SHARE
            {
                choice = other;
            }
        }
        let pick = choice.1;
        if let Some(wanted) = want_size {
            memory.pay_size(pick.star.listeners.map_or(wanted, artist_size));
        }
        if pick.star.heard.is_some() {
            heard_left = heard_left.saturating_sub(1);
        } else {
            new_left = new_left.saturating_sub(1);
            known_left = known_left.saturating_sub(usize::from(pick.known_artist));
        }
        chosen.push(pick.star);
    }
    // Shares that could not be met are not owed forever.
    if heard_left + new_left > 0 {
        memory.heard_due = 0.0;
    }
    let center = Spot::mean(chosen.iter().map(|star| &star.spot));
    let name = galaxy
        .words
        .name(&center.sound)
        .unwrap_or("mixed")
        .to_owned();
    memory.centers.push_back(center);
    memory.regions.push_back(leader.at);
    while memory.regions.len() > REGIONS {
        memory.regions.pop_front();
    }
    while memory.centers.len() > REGIONS {
        memory.centers.pop_front();
    }
    for star in &chosen {
        memory.remember(star);
    }
    let picks = chosen
        .into_iter()
        .filter_map(|star| {
            Some(Pick {
                uri: star.track.uri.clone()?,
                reason: reason(star, galaxy, wishes, now),
                heard: star.heard.is_some(),
                at: star.at,
            })
        })
        .collect();
    Some(Batch { name, picks })
}

/// How many of the next songs belong to a share, exact over many batches.
fn quota(due: &mut f32, share: f32, size: usize) -> usize {
    let wanted = share * size as f32 + *due;
    let count = (wanted.round().max(0.0) as usize).min(size);
    *due = (wanted - count as f32).clamp(-1.0, 1.0);
    count
}

/// How well the songs around this one would go with it, so that no batch starts
/// where hardly anything fits.
fn room(star: &Star, free: &[&Star], size: usize) -> f32 {
    let mut near: Vec<f32> = free
        .iter()
        .filter(|other| other.artist != star.artist)
        .map(|other| other.spot.similarity(&star.spot))
        .collect();
    let count = size.min(near.len()).max(1);
    if count < near.len() {
        near.select_nth_unstable_by(count, |a, b| b.total_cmp(a));
    }
    near.iter().take(count).sum::<f32>() / count as f32
}

/// Where the typed artists are, also when their own songs do not fit the rest of
/// the wishes: "like them, but niche" is about what is around them.
fn homes(galaxy: &Galaxy, filter: &Filter) -> Vec<Spot> {
    filter
        .artists
        .iter()
        .filter_map(|name| {
            let spots: Vec<_> = galaxy
                .stars
                .iter()
                .filter(|star| {
                    star.track
                        .artists
                        .iter()
                        .any(|artist| folded(artist) == *name)
                })
                .map(|star| &star.spot)
                .filter(|spot| !spot.direction.is_empty())
                .collect();
            (!spots.is_empty()).then(|| Spot::mean(spots))
        })
        .collect()
}
fn nearest<'a>(homes: &'a [Spot], spot: &Spot) -> Option<(f32, &'a Spot)> {
    homes
        .iter()
        .map(|home| (home.similarity(spot), home))
        .max_by(|a, b| a.0.total_cmp(&b.0))
}

/// The song that the next batch gathers around: something the user likes, away
/// from the last batches.
#[expect(clippy::too_many_arguments)]
fn lead<'a>(
    galaxy: &Galaxy,
    filter: &Filter,
    allowed: &[&'a Star],
    free: &[&Star],
    homes: &[Spot],
    memory: &Memory,
    now: i64,
    rng: &mut impl Rng,
) -> &'a Star {
    let choose = |heard: bool| -> Vec<&'a Star> {
        allowed
            .iter()
            .copied()
            .filter(|star| star.heard.is_some() == heard && filter.may_lead(star))
            .collect()
    };
    let mut leaders = choose(true);
    // Few familiar songs would lead to the same place again and again.
    if leaders.len() < 10 {
        leaders.extend(choose(false));
    }
    if leaders.is_empty() {
        leaders = allowed.to_vec();
        let nearness = |star: &Star| nearest(homes, &star.spot).map(|(near, _)| near);
        let mut near: Vec<_> = leaders
            .iter()
            .filter_map(|star| Some((nearness(star)?, *star)))
            .collect();
        near.sort_by(|a, b| b.0.total_cmp(&a.0));
        if let Some((closest, _)) = near.first().copied() {
            near.retain(|(near, _)| closest - near < NEIGHBORHOOD);
            leaders = near
                .into_iter()
                .map(|(_, star)| star)
                .take(NEIGHBORS)
                .collect();
        }
    }
    // Look in different places first, so that large regions do not win always.
    let cell = |star: &Star| {
        let index = |v: f32| ((v + 1.0) * 5.0).clamp(0.0, 9.0) as usize;
        index(star.at[1]) * 10 + index(star.at[0])
    };
    let mut cells: Vec<Vec<&Star>> = vec![Vec::new(); 100];
    for star in &leaders {
        cells[cell(star)].push(star);
    }
    cells.retain(|stars| !stars.is_empty());
    let mut best = (f32::MIN, leaders[0]);
    for _ in 0..24 {
        let weights: f32 = cells.iter().map(|stars| (stars.len() as f32).sqrt()).sum();
        let mut left = rng.random_range(0.0..weights.max(f32::MIN_POSITIVE));
        let stars = cells
            .iter()
            .find(|stars| {
                left -= (stars.len() as f32).sqrt();
                left <= 0.0
            })
            .unwrap_or(&cells[0]);
        let star = stars[rng.random_range(0..stars.len())];
        let similar = |spots: &VecDeque<Spot>| {
            spots
                .iter()
                .map(|spot| spot.similarity(&star.spot))
                .fold(0.0, f32::max)
        };
        let near = memory
            .regions
            .iter()
            .map(|at| (star.at[0] - at[0]).hypot(star.at[1] - at[1]))
            .fold(1.0, f32::min);
        let taste = star.heard.as_ref().map_or(0.5, |heard| heard.taste(now));
        let fondness = galaxy
            .fondness
            .get(&star.artist)
            .copied()
            .unwrap_or_default();
        let score = near - similar(&memory.centers)
            + 1.5 * filter.strength(star)
            + 0.12 * taste
            + 0.05 * fondness.ln_1p()
            + 1.5 * room(star, free, filter.wishes.batch).min(0.7)
            + rng.random_range(0.0..0.5);
        if score > best.0 {
            best = (score, star);
        }
    }
    best.1
}

fn value(star: &Star, fondness: f32, filter: &Filter, memory: &Memory, now: i64) -> f32 {
    let mut value = 0.2 * filter.strength(star);
    if let Some(heard) = &star.heard {
        value += 0.04 * heard.taste(now);
        // Old favorites are welcome back.
        if let Some(last) = heard.listening.last {
            let days = ((now - last) / DAY).max(0) as f32;
            value += 0.08 * (days / 365.0).min(1.0) - 0.15 * (-days / 14.0).exp();
        }
    } else {
        value += 0.03 * fondness.ln_1p().min(3.0);
    }
    if filter.asks_for_artist(star) {
        value += 0.25;
    } else if memory.artists.contains(&star.artist) {
        value -= 0.2;
    }
    value
}

fn date(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .unwrap_or_default()
        .format("%B %Y")
        .to_string()
}

/// One short line on why this song was chosen.
fn reason(star: &Star, galaxy: &Galaxy, wishes: &Wishes, now: i64) -> String {
    if let Some(heard) = &star.heard {
        let plays = heard.listening.plays;
        if let Some((start, end)) = wishes.listened
            && let Some(at) = [heard.listening.last, heard.listening.first, heard.added]
                .into_iter()
                .flatten()
                .find(|at| (start..end).contains(at))
        {
            return if heard.added == Some(at) {
                format!("added in {}", date(at))
            } else {
                format!("played in {}", date(at))
            };
        }
        return match (heard.listening.last, heard.added) {
            (Some(last), _) if plays >= 3 && now - last > 180 * DAY => {
                format!("{plays} plays, none since {}", date(last))
            }
            _ if plays >= 5 => format!("played {plays} times"),
            (_, Some(added)) if heard.liked => format!("liked in {}", date(added)),
            (_, Some(added)) => format!("saved in {}", date(added)),
            _ if heard.liked => "from your liked songs".into(),
            _ => "from your library".into(),
        };
    }
    if galaxy.fondness.get(&star.artist).is_some_and(|f| *f > 0.0) {
        return "new, by an artist you know".into();
    }
    match &star.origin {
        Some(Origin::Near { title, steps: 1 }) => format!("new, like {title}"),
        Some(Origin::Near { title, steps }) => format!("new, {steps} steps from {title}"),
        Some(Origin::Related { artist, steps: 1 }) => format!("new, for fans of {artist}"),
        Some(Origin::Related { artist, steps }) => format!("new, {steps} steps from {artist}"),
        Some(Origin::Search { term }) => format!("new, found for {term}"),
        _ => "new to you".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        galaxy::{Collection, Heard, Store, tests as fixtures},
        history::Play,
        wishes::{Inputs, read},
    };
    use super::*;
    use crate::model::TrackInfo;
    use rand::{SeedableRng, rngs::SmallRng};

    const NOW: i64 = 1_790_000_000;
    const GENRES: [&str; 6] = ["folk", "house", "jazz", "metal", "opera", "trap"];

    /// 60 songs per genre: every second one is known.
    fn galaxy() -> Galaxy {
        let mut store = Store::default();
        let mut heard: HashMap<String, (TrackInfo, Heard)> = HashMap::new();
        for i in 0..360 {
            let genre = GENRES[i % 6];
            let known = i / 6 % 2 == 0;
            // New songs: half by artists with known songs, half by others.
            let artist = if known {
                format!("{genre} {}", i / 12 % 15)
            } else if i / 12 % 2 == 0 {
                format!("{genre} {}", i / 24 % 15)
            } else {
                format!("other {genre} {}", i / 24 % 15)
            };
            let title = format!("Song {i}");
            let mut track = fixtures::track(&i.to_string(), &title, &artist);
            track.release_date = Some((1980 + i % 40).to_string());
            fixtures::remember(
                &mut store,
                track.clone(),
                genre,
                (!known).then_some(Origin::Artist),
            );
            let entry = store.songs.get_mut(track.uri.as_ref().unwrap()).unwrap();
            entry.plays = Some((i as u64 + 1) * 10_000);
            if known {
                let added = Some(1_600_000_000 + i as i64 * 10 * DAY);
                heard.insert(
                    super::super::history::key(&title, &artist),
                    (
                        track,
                        Heard {
                            liked: true,
                            added,
                            ..Default::default()
                        },
                    ),
                );
            }
        }
        let collection = Collection {
            heard,
            ..Default::default()
        };
        Galaxy::assemble(&collection, &mut store, NOW)
    }
    fn star<'a>(galaxy: &'a Galaxy, pick: &Pick) -> &'a Star {
        galaxy
            .stars
            .iter()
            .find(|star| star.track.uri.as_ref() == Some(&pick.uri))
            .unwrap()
    }
    fn wishes(set: &[(&str, &str)]) -> Wishes {
        let mut inputs = Inputs::default();
        for (name, value) in set {
            assert!(inputs.set(name, value));
        }
        let (wishes, problems) = read(&inputs, chrono::DateTime::from_timestamp(NOW, 0).unwrap());
        assert!(problems.is_empty(), "{problems:?}");
        wishes
    }
    fn batches(galaxy: &Galaxy, wishes: &Wishes, count: usize) -> Vec<Batch> {
        seeded(galaxy, wishes, count, 3)
    }
    fn seeded(galaxy: &Galaxy, wishes: &Wishes, count: usize, seed: u64) -> Vec<Batch> {
        let mut memory = Memory::default();
        let mut rng = SmallRng::seed_from_u64(seed);
        (0..count)
            .filter_map(|_| {
                next_batch(
                    galaxy,
                    wishes,
                    &History::default(),
                    &mut memory,
                    NOW,
                    &mut rng,
                )
            })
            .collect()
    }
    fn share(batches: &[Batch], what: impl Fn(&Pick) -> bool) -> f32 {
        let picks: Vec<_> = batches.iter().flat_map(|batch| &batch.picks).collect();
        picks.iter().filter(|pick| what(pick)).count() as f32 / picks.len() as f32
    }

    #[test]
    fn empty_boxes_mix_new_and_old_in_batches_of_five_similar_songs() {
        let galaxy = galaxy();
        let batches = batches(&galaxy, &Wishes::default(), 20);
        assert_eq!(batches.len(), 20);
        let mut genres = HashSet::new();
        let mut seen = HashSet::new();
        for batch in &batches {
            assert_eq!(batch.picks.len(), 5);
            let stars: Vec<_> = batch.picks.iter().map(|pick| star(&galaxy, pick)).collect();
            assert!(
                stars.iter().all(|star| star.tags[0].0 == batch.name),
                "{batch:?}"
            );
            genres.insert(batch.name.clone());
            assert!(batch.picks[0].heard);
            let artists: HashSet<_> = stars.iter().map(|star| &star.artist).collect();
            assert_eq!(artists.len(), 5);
            for star in stars {
                assert!(seen.insert(star.key.clone()), "{} repeats", star.key);
            }
        }
        assert_eq!(genres.len(), 6);
        assert!((share(&batches, |pick| pick.heard) - 0.5).abs() < 0.02);
    }

    #[test]
    fn genres_rarely_come_twice_in_a_row() {
        let galaxy = galaxy();
        // One run says little: rounding differs between processors, and with it
        // every choice that follows. Blind choice would repeat 16 times.
        let repeats: usize = (0..5)
            .map(|seed| {
                seeded(&galaxy, &Wishes::default(), 20, seed)
                    .windows(2)
                    .filter(|pair| pair[0].name == pair[1].name)
                    .count()
            })
            .sum();
        assert!(repeats <= 12, "{repeats}");
    }

    #[test]
    fn shares_are_kept_exactly() {
        let galaxy = galaxy();
        for (text, expected) in [("none", 0.0), ("20", 0.2), ("70%", 0.7), ("all", 1.0)] {
            let batches = batches(&galaxy, &wishes(&[("heard", text)]), 12);
            let heard = share(&batches, |pick| pick.heard);
            assert!((heard - expected).abs() < 0.02, "{text}: {heard}");
        }
        for (text, expected) in [("none", 0.0), ("all", 1.0)] {
            let wishes = wishes(&[("heard", "none"), ("known", text)]);
            let batches = batches(&galaxy, &wishes, 8);
            let known = share(&batches, |pick| {
                galaxy.fondness.contains_key(&star(&galaxy, pick).artist)
            });
            assert!((known - expected).abs() < 0.02, "{text}: {known}");
        }
    }

    #[test]
    fn typed_limits_hold_for_every_pick() {
        let galaxy = galaxy();
        type Check = fn(&Star) -> bool;
        let checks: [(&str, &str, Check); 6] = [
            ("sound", "folk, jazz", |s| {
                ["folk", "jazz"].contains(&s.tags[0].0.as_str())
            }),
            ("avoid", "folk, metal 3", |s| {
                s.tags[0].0 != "folk" && s.artist != "metal3"
            }),
            ("released", "90s", |s| {
                s.year.is_some_and(|y| (1990..2000).contains(&y))
            }),
            ("plays", "under 1m", |s| s.plays.unwrap() <= 1_000_000),
            ("plays", "over 2m", |s| s.plays.unwrap() >= 2_000_000),
            ("listened", "2021", |s| {
                s.heard
                    .as_ref()
                    .is_none_or(|h| (1_609_459_200..1_640_995_200).contains(&h.added.unwrap()))
            }),
        ];
        for (name, text, check) in checks {
            let batches = batches(&galaxy, &wishes(&[(name, text)]), 6);
            assert_eq!(batches.len(), 6, "{name}");
            for pick in batches.iter().flat_map(|batch| &batch.picks) {
                assert!(check(star(&galaxy, pick)), "{name} {text}: {pick:?}");
            }
        }
        let batches = batches(&galaxy, &wishes(&[("artists", "Opera 4")]), 3);
        assert!(batches.iter().all(|batch| batch.name == "opera"));
        assert!(share(&batches, |pick| star(&galaxy, pick).artist == "opera4") > 0.1);
        for set in [
            &[("artists", "Nobody Real")][..],
            &[("artists", "Opera 4"), ("released", "1900")],
        ] {
            assert_eq!(super::tests::batches(&galaxy, &wishes(set), 1), []);
        }
        // None of their songs are that old, but others like them have some.
        let around = wishes(&[("artists", "Opera 4"), ("released", "1980-1991")]);
        for seed in 0..5 {
            let batches = seeded(&galaxy, &around, 2, seed);
            assert_eq!(batches.len(), 2);
            for batch in batches {
                assert_eq!(batch.name, "opera", "{batch:?}");
                let stars: Vec<_> = batch.picks.iter().map(|pick| star(&galaxy, pick)).collect();
                assert!(stars.iter().all(|star| star.artist != "opera4"));
            }
        }
        let some = wishes(&[("artists", "Nobody Real, Opera 4")]);
        assert_eq!(super::tests::batches(&galaxy, &some, 1).len(), 1);
    }

    #[test]
    fn small_selections_repeat_and_impossible_ones_end() {
        let galaxy = galaxy();
        let small = wishes(&[
            ("sound", "folk"),
            ("released", "1980-1986"),
            ("heard", "all"),
        ]);
        let repeated = batches(&galaxy, &small, 30);
        assert_eq!(repeated.len(), 30);
        // In turns, and not some of them again and again.
        let filter = Filter::new(&small);
        let songs = galaxy.stars.iter().filter(|s| filter.allows(s)).count();
        assert!(songs > 10, "{songs}");
        let picks: Vec<_> = repeated.iter().flat_map(|b| &b.picks).collect();
        for (at, pick) in picks.iter().enumerate() {
            let recent = &picks[at.saturating_sub(songs / 3)..at];
            assert!(!recent.iter().any(|p| p.uri == pick.uri), "{at}");
        }
        assert!(batches(&galaxy, &wishes(&[("sound", "polka")]), 1).is_empty());
        assert!(batches(&Galaxy::default(), &Wishes::default(), 1).is_empty());
        // Unknown numbers do not pass a limit.
        assert!(batches(&galaxy, &wishes(&[("listeners", "niche")]), 1).is_empty());
    }

    #[test]
    fn recent_plays_rest_and_heard_new_songs_are_not_new_again() {
        let galaxy = galaxy();
        let mut history = History::default();
        for star in galaxy.stars.iter().filter(|star| star.tags[0].0 == "folk") {
            history
                .add(Play {
                    at: NOW - DAY,
                    uri: star.track.uri.clone(),
                    title: star.track.name.clone(),
                    artist: star.track.artists[0].clone(),
                    ms: 200_000,
                    skipped: false,
                })
                .unwrap();
        }
        let mut memory = Memory::default();
        let mut rng = SmallRng::seed_from_u64(1);
        for _ in 0..20 {
            let batch = next_batch(
                &galaxy,
                &Wishes::default(),
                &history,
                &mut memory,
                NOW,
                &mut rng,
            )
            .unwrap();
            assert_ne!(batch.name, "folk");
        }
        let folk = wishes(&[("sound", "folk"), ("heard", "none")]);
        let batch = next_batch(&galaxy, &folk, &history, &mut memory, NOW, &mut rng).unwrap();
        assert!(batch.picks.iter().all(|pick| pick.heard));
    }

    #[test]
    fn skipped_songs_may_come_back_later() {
        let galaxy = galaxy();
        let mut history = History::default();
        let new = |star: &&Star| star.heard.is_none() && star.tags[0].0 == "folk";
        for star in galaxy.stars.iter().filter(new) {
            let play = Play {
                at: NOW - DAY,
                uri: star.track.uri.clone(),
                title: star.track.name.clone(),
                artist: star.track.artists[0].clone(),
                ms: 5_000,
                skipped: true,
            };
            history.add(play).unwrap();
        }
        let wishes = wishes(&[("sound", "folk"), ("heard", "none")]);
        let mut rng = SmallRng::seed_from_u64(1);
        let mut memory = Memory::default();
        let batch = next_batch(&galaxy, &wishes, &history, &mut memory, NOW, &mut rng);
        assert!(batch.unwrap().picks.iter().all(|pick| !pick.heard));
    }

    #[test]
    fn artists_of_every_size_get_their_share() {
        let mut galaxy = galaxy();
        // Most of what is there is popular, as in what Spotify offers.
        for (i, star) in galaxy.stars.iter_mut().enumerate() {
            star.listeners = Some([20_000, 700_000, 9_000_000, 30_000_000][i % 4]);
        }
        let sizes = |batches: &[Batch]| {
            let mut count = [0.0; 3];
            for pick in batches.iter().flat_map(|batch| &batch.picks) {
                if !pick.heard {
                    count[artist_size(star(&galaxy, pick).listeners.unwrap())] += 1.0;
                }
            }
            let all: f32 = count.iter().sum();
            count.map(|n| n / all)
        };
        let mixed = sizes(&batches(&galaxy, &Wishes::default(), 16));
        for (found, share) in mixed.iter().zip(SHARES) {
            assert!((found - share).abs() < 0.12, "{mixed:?}");
        }
        let niche = wishes(&[("listeners", "niche")]);
        assert_eq!(sizes(&batches(&galaxy, &niche, 8)), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn known_artists_of_another_kind_do_not_take_over_small_selections() {
        let mut galaxy = galaxy();
        // Only trap has known songs and artists small enough.
        for star in &mut galaxy.stars {
            let known = galaxy.fondness.contains_key(&star.artist);
            let small = star.tags[0].0 == "trap" || star.tags[0].0 == "jazz" && !known;
            star.listeners = Some(if small { 5_000 } else { 5_000_000 });
        }
        let small = [
            ("listeners", "<10k"),
            ("sound", "jazz, trap"),
            ("artists", "jazz 2"),
        ];
        for seed in 0..5 {
            for batch in seeded(&galaxy, &wishes(&small), 2, seed) {
                assert_eq!(batch.name, "jazz", "{batch:?}");
                let picks = batch.picks.iter().map(|pick| star(&galaxy, pick));
                assert!(picks.clone().all(|star| star.tags[0].0 == "jazz"));
            }
            // A share that was typed holds all the same.
            let typed = wishes(&[small[0], small[1], small[2], ("heard", "all")]);
            let batches = seeded(&galaxy, &typed, 2, seed);
            assert!(
                batches
                    .iter()
                    .flat_map(|batch| &batch.picks)
                    .all(|pick| pick.heard)
            );
        }
    }

    #[test]
    fn genres_match_whole_words() {
        assert!(contains_words("indie folk", "folk"));
        assert!(contains_words("folk", "folk"));
        assert!(!contains_words("trap", "rap"));
        assert!(!contains_words("folktronica", "folk"));
        assert!(contains_words("pop rap", "rap"));
    }
}
