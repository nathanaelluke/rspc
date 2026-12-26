//! Chooses what plays next: a few similar songs, then a few from elsewhere.
use super::{
    DAY,
    galaxy::{Galaxy, Known, Origin, Star},
    history::History,
    links::Direction,
    space::Spot,
    vibe::{Unwanted, Vibe},
    wishes::{SHARES, Wishes, artist_size, played, wants},
};
use rand::{Rng, RngExt, seq::IteratorRandom};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

/// A known song rests this long after it was played.
const REST_DAYS: i64 = 3;
/// Offered songs are not offered again soon, even if they were not played.
const OFFERED: usize = 400;
/// Fewer songs than this would be a poor choice.
const STOCK: usize = 40;
/// A song is of a genre for sure from this strength on.
pub const SURE: f32 = 0.6;
/// Each song is the best of at least this many.
const CHOICE: usize = 3;
const REGIONS: usize = 8;
const ARTISTS: usize = 50;
/// Songs that the user knows to start a batch from. What suits all of them
/// says more than what suits one.
const ANCHORS: usize = 5;
/// This many songs make a group. With fewer left, songs come back.
const FEW: usize = 5;
/// In long lists, songs by the same artist are at least this far apart.
const APART: usize = 5;
/// How much it counts whether the user likes a familiar song more than usual.
const FAVOR: f32 = 0.16;
/// How similar the next batch is to the last one when they flow.
const STEP: f32 = 0.45;
/// A new song with this many plays is hardly news to anyone.
const HIT: f32 = 1e8;
/// More room than this around a song does not make it a better start.
const ROOM: f32 = 0.7;
/// How much worse a song may fit for the sake of an artist of another size.
const PRICE_OF_SIZE: f32 = 0.3;
/// The same for the usual mix of old and new songs and artists.
const PRICE_OF_SHARE: f32 = 0.25;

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
    /// The song that the others are similar to.
    pub center: String,
}

/// What the next batch should be.
pub struct Ask<'a> {
    pub wishes: &'a Wishes,
    /// How many songs at most.
    pub count: usize,
    /// Songs from earlier may come back if there are few others.
    pub repeat: bool,
    /// Songs that are in the queue already.
    pub without: &'a HashSet<String>,
    /// The artists of the songs that this batch goes on from.
    pub artists: &'a [String],
    /// Go on with the batch that has this center.
    pub center: Option<&'a str>,
    /// Begin near where the last batch ended, but not in the same place.
    pub flow: bool,
}

/// "None" and "all" are no shares to come close to, but must be right.
pub fn wanted(wishes: &Wishes, star: &Star) -> bool {
    wants(wishes.heard, star.heard.is_some()) && wants(wishes.known, star.known_artist)
}

/// The share of familiar songs, and the share of the new ones that are by
/// artists the user has heard before.
fn shares(wishes: &Wishes) -> (f32, f32) {
    let Some(known) = wishes.known else {
        return (wishes.heard.unwrap_or(0.5), 0.5);
    };
    // Familiar songs are by familiar artists. Of these, two in three are what
    // comes when nothing is typed.
    let heard = (wishes.heard).unwrap_or_else(|| (known * 2.0 / 3.0).min(0.5));
    let new = (known - heard) / (1.0 - heard).max(f32::EPSILON);
    (heard, new.clamp(0.0, 1.0))
}

/// How many new songs fit the wishes this well and were not picked yet.
pub fn fresh(
    galaxy: &Galaxy,
    wishes: &Wishes,
    history: &History,
    memory: &Memory,
    least: f32,
) -> usize {
    let filter = Filter::new(galaxy, wishes);
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    (galaxy.stars.iter())
        .filter(|star| star.heard.is_none() && filter.allows(star))
        .filter(|star| least == 0.0 || filter.strength(star) >= least)
        .filter(|star| wanted(wishes, star))
        .filter(|star| !offered.contains(star.key.as_str()) && !history.heard(&star.key))
        .count()
}

/// How many new songs fit the wishes, picked or not.
pub fn fitting(galaxy: &Galaxy, wishes: &Wishes) -> usize {
    let filter = Filter::new(galaxy, wishes);
    let new = galaxy.stars.iter().filter(|star| star.heard.is_none());
    new.filter(|star| filter.allows(star) && wanted(wishes, star))
        .count()
}

/// How many songs can be chosen from this many while others are on their way.
pub fn choice(fresh: usize) -> usize {
    fresh / CHOICE
}

/// Whether there are more than enough songs without another search.
pub fn stocked(fresh: usize, count: usize) -> bool {
    fresh >= STOCK.max(2 * count)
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
    /// The last song.
    #[serde(skip)]
    last: Option<Spot>,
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
    vibes: Vec<Vibe<'a>>,
    without: Vec<Unwanted<'a>>,
}
impl<'a> Filter<'a> {
    pub fn new(galaxy: &'a Galaxy, wishes: &'a Wishes) -> Self {
        let vibes = wishes.vibes.iter();
        Self {
            wishes,
            vibes: vibes.map(|term| Vibe::new(galaxy, term)).collect(),
            without: (wishes.without.iter())
                .map(|term| Unwanted::new(term))
                .collect(),
        }
    }
    /// Whether it has the vibe, whatever the numbers say.
    pub fn sounds_right(&self, star: &Star) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.fits(star)))
            && !self.without.iter().any(|unwanted| unwanted.is(star))
    }
    /// What was typed but fits no song at all.
    pub fn unknown(&self, galaxy: &Galaxy) -> Option<&'a str> {
        let mut vibes = self.wishes.vibes.iter().zip(&self.vibes);
        vibes
            .find(|(_, vibe)| !galaxy.stars.iter().any(|star| vibe.fits(star)))
            .map(|(term, _)| term.as_str())
    }
    fn asks_for_artist(&self, star: &Star) -> bool {
        self.vibes.iter().any(|vibe| vibe.by_artist(star))
    }
    /// Whether to look for more songs around this one: when it is as popular as
    /// what is typed, or else when it is by an artist few people know.
    pub fn leads_on(&self, song: &Known, listeners: Option<u64>) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.leads_on(&song.tags)))
            && !self
                .without
                .iter()
                .any(|unwanted| unwanted.tagged(&song.tags))
            && often_enough(self.wishes, song.plays)
            && self.artist_leads_on(listeners)
    }
    pub fn artist_leads_on(&self, listeners: Option<u64>) -> bool {
        if self.wishes.sized() {
            within(self.wishes.listeners, listeners)
        } else {
            listeners.is_none_or(|count| artist_size(count) == 0)
        }
    }
    pub fn sized(&self) -> bool {
        self.wishes.sized()
    }
    pub fn asks_for_size(&self) -> bool {
        self.wishes.listeners.is_some()
    }
    fn strength(&self, star: &Star) -> f32 {
        let strengths = self.vibes.iter().map(|vibe| vibe.strength(star));
        strengths.fold(0.0, f32::max)
    }
    /// The limits that hold for every pick.
    pub fn allows(&self, star: &Star) -> bool {
        let wishes = self.wishes;
        self.sounds_right(star)
            && wishes.released.is_none_or(|(first, last)| {
                star.year.is_some_and(|year| (first..=last).contains(&year))
            })
            && often_enough(wishes, star.plays)
            && within(wishes.listeners, star.listeners)
    }
}
fn often_enough(wishes: &Wishes, plays: Option<u64>) -> bool {
    (wishes.plays).is_none_or(|range| plays.is_some_and(|count| played(range, count)))
}
fn within(range: Option<(u64, u64)>, value: Option<u64>) -> bool {
    range.is_none_or(|(least, most)| value.is_some_and(|value| (least..=most).contains(&value)))
}

struct Candidate<'a> {
    star: &'a Star,
    /// The index of its artist.
    artist: usize,
    /// Unknown sizes may be any.
    size: Option<usize>,
    /// How well its direction fits with what the batch starts from, the last
    /// songs in turns, and the one before.
    start: f32,
    recent: [f32; APART - 1],
    previous: f32,
    /// By an artist that was typed.
    typed: bool,
    /// Everything but the fit with the batch.
    value: f32,
    taken: bool,
}

/// Choose the next batch. Returns nothing when no song fits the wishes.
pub fn next_batch(
    galaxy: &Galaxy,
    ask: &Ask,
    history: &History,
    memory: &mut Memory,
    now: i64,
    rng: &mut impl Rng,
) -> Option<Batch> {
    let (wishes, count) = (ask.wishes, ask.count);
    let filter = Filter::new(galaxy, wishes);
    // What a batch starts from may still be a song that the user knows.
    let wanted = |star: &Star| wanted(wishes, star);
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    let allowed: Vec<&Star> = galaxy
        .stars
        .iter()
        .filter(|star| filter.allows(star))
        .filter(|star| {
            let uri = star.track.uri.as_ref();
            uri.is_some_and(|uri| !ask.without.contains(uri))
        })
        .collect();
    let rested = |star: &Star| {
        let last = history.songs().get(&star.key).and_then(|heard| heard.last);
        last.is_none_or(|last| now - last > REST_DAYS * DAY)
    };
    let mut free: Vec<&Star> = allowed
        .iter()
        .copied()
        .filter(|star| {
            wanted(star)
                && !offered.contains(star.key.as_str())
                && (star.heard.is_some() || !history.heard(&star.key))
                && rested(star)
        })
        .collect();
    // A small selection may repeat, but new songs stay new.
    if ask.repeat && free.len() < count.min(FEW) {
        free = allowed
            .iter()
            .copied()
            .filter(|star| wanted(star) && (star.heard.is_some() || !history.heard(&star.key)))
            .collect();
        // What came longest ago comes back first.
        let turns: HashMap<&str, usize> = (memory.offered.iter())
            .enumerate()
            .map(|(turn, key)| (key.as_str(), turn + 1))
            .collect();
        free.sort_by_key(|star| turns.get(star.key.as_str()).copied().unwrap_or(0));
        free.truncate((free.len() / 2).max(count.min(FEW)));
    }
    if free.is_empty() {
        return None;
    }
    let leader = (ask.center)
        .and_then(|center| galaxy.stars.iter().find(|star| star.key == center))
        .unwrap_or_else(|| lead(galaxy, &filter, &allowed, &free, ask, memory, now, rng));
    let mut anchors = Spot::mean(
        std::iter::once(leader)
            .chain(galaxy.company(leader, ANCHORS - 1, |star| filter.allows(star)))
            .collect::<Vec<_>>()
            .iter()
            .map(|star| &star.spot),
    );
    // The company of a song may lead away from the artist that was typed.
    let vibe = filter.vibes.iter().find(|vibe| vibe.fits(leader));
    if let Some(middle) = vibe.and_then(Vibe::place) {
        anchors = Spot::mean([&anchors, middle]);
    }
    // Favorites compete with other familiar songs, not with new ones.
    let tastes = free.iter().filter_map(|star| star.heard.as_ref());
    let (count_heard, sum) = tastes.fold((0, 0.0), |(count, sum), heard| {
        (count + 1, sum + heard.taste(now))
    });
    let usual = sum / count_heard.max(1) as f32;
    let lately: HashSet<&str> = memory.artists.iter().map(String::as_str).collect();
    // Comparing numbers is much faster than comparing names.
    let mut names: HashMap<&str, usize> = HashMap::new();
    let mut by_artist: Vec<usize> = Vec::new();
    for artist in ask.artists {
        let next = names.len();
        let index = *names.entry(artist).or_insert(next);
        by_artist.resize(names.len(), 0);
        by_artist[index] += 1;
    }
    let begin = memory.last.as_ref().filter(|_| ask.flow);
    let mut previous = begin.unwrap_or(&leader.spot);
    let mut candidates: Vec<Candidate> = free
        .iter()
        .map(|star| {
            let fondness = galaxy
                .fondness
                .get(&star.artist)
                .copied()
                .unwrap_or_default();
            let value = value(star, fondness, usual, &filter, &lately, now);
            let next = names.len();
            let direction = &star.spot.direction;
            Candidate {
                star,
                artist: *names.entry(&star.artist).or_insert(next),
                size: star.listeners.map(artist_size),
                typed: filter.asks_for_artist(star),
                value: value + rng.random_range(0.0..0.12),
                start: direction.similarity(&anchors.direction),
                recent: [0.0; APART - 1],
                previous: direction.similarity(&previous.direction),
                taken: false,
            }
        })
        .collect();
    by_artist.resize(names.len(), 0);

    let size = count.min(candidates.len());
    // A long list may have several songs by one artist.
    let limit = 1 + (ask.artists.len() + size) / 20;
    let (heard, known) = shares(wishes);
    let heard = quota(&mut memory.heard_due, heard, size);
    let known = quota(&mut memory.known_due, known, size - heard);
    let mut chosen: Vec<&Star> = Vec::with_capacity(size);
    let mut last_artists = [usize::MAX; APART - 1];
    let (mut heard_left, mut new_left) = (heard, size - heard);
    let mut known_left = known;
    for turn in 0..size {
        // Spread both kinds over the batch and begin with a familiar song.
        let want_heard = heard_left * (size - heard).max(1) >= new_left * heard.max(1)
            && heard_left > 0
            || new_left == 0;
        let want_known = known_left > 0;
        let want_size = (!want_heard && !wishes.sized()).then(|| memory.owed_size());
        // Two parts what the batch starts from, one part all that follow. In
        // long lists only the last ones, so that all stay near the start.
        let around = [&anchors, &anchors]
            .into_iter()
            .chain((chosen.iter().rev().take(APART - 1)).map(|star| &star.spot));
        let length = Direction::length(around.clone().map(|spot| &spot.direction));
        let around = Spot::mean_axes(around);
        // The best ones, the most important conditions first.
        let mut best: [Option<(f32, usize)>; 6] = [None; 6];
        for (index, c) in candidates.iter_mut().enumerate() {
            if c.taken {
                continue;
            }
            let spot = &c.star.spot;
            if turn > 0 {
                c.previous = spot.direction.similarity(&previous.direction);
                c.recent[(turn - 1) % (APART - 1)] = c.previous;
            }
            let near = if length > f32::EPSILON {
                (2.0 * c.start + c.recent.iter().sum::<f32>()) / length
            } else {
                0.0
            };
            // The strictest winner qualifies for every fallback. Both distance
            // penalties are nonnegative, so even a perfect fit cannot beat it
            // below this bound. Keep ties for the usual last-wins rule.
            let upper = near + 0.2 * c.previous + c.value;
            if best[0].is_some_and(|(score, _)| upper < score) {
                continue;
            }
            let score = near - spot.apart_from(&around)
                + 0.2 * (c.previous - spot.apart(previous))
                + c.value;
            let count = by_artist[c.artist];
            let other = if c.typed {
                count < 2 * limit && last_artists[turn.wrapping_sub(1) % (APART - 1)] != c.artist
            } else {
                count < limit && !last_artists.contains(&c.artist)
            };
            let fits = c.star.heard.is_some() == want_heard;
            let artist = c.star.heard.is_some() || c.star.known_artist == want_known;
            let sized = want_size.is_none() || c.size.is_none() || c.size == want_size;
            let conditions = [
                fits && artist && other && sized,
                fits && artist && other,
                fits && other,
                fits,
                other,
                true,
            ];
            for (best, met) in best.iter_mut().zip(conditions) {
                if met && best.is_none_or(|(most, _)| score >= most) {
                    *best = Some((score, index));
                }
            }
        }
        let fitting = best[1..].iter().find_map(|best| *best);
        let Some(mut choice) = best[0]
            .filter(|(value, _)| fitting.is_none_or(|(most, _)| most - value < PRICE_OF_SIZE))
            .or(fitting)
        else {
            break;
        };
        // Shares that nobody typed must not bring in songs of another kind,
        // which the rest of the batch would follow.
        for (typed, strict) in [(wishes.known, 2), (wishes.heard.or(wishes.known), 4)] {
            if typed.is_none()
                && let Some(other) = best[strict]
                && other.0 - choice.0 > PRICE_OF_SHARE
            {
                choice = other;
            }
        }
        let pick = &mut candidates[choice.1];
        pick.taken = true;
        if let Some(wanted) = want_size {
            memory.pay_size(pick.size.unwrap_or(wanted));
        }
        if pick.star.heard.is_some() {
            heard_left = heard_left.saturating_sub(1);
        } else {
            new_left = new_left.saturating_sub(1);
            known_left = known_left.saturating_sub(usize::from(pick.star.known_artist));
        }
        by_artist[pick.artist] += 1;
        last_artists[turn % (APART - 1)] = pick.artist;
        previous = &pick.star.spot;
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
    memory.last = chosen.last().map(|star| star.spot.clone());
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
                reason: reason(star, galaxy, now),
                heard: star.heard.is_some(),
                at: star.at,
            })
        })
        .collect();
    Some(Batch {
        name,
        picks,
        center: leader.key.clone(),
    })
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

/// The song that the next batch gathers around: something the user likes, away
/// from the last batches.
#[expect(clippy::too_many_arguments)]
fn lead<'a>(
    galaxy: &Galaxy,
    filter: &Filter,
    allowed: &[&'a Star],
    free: &[&Star],
    ask: &Ask,
    memory: &Memory,
    now: i64,
    rng: &mut impl Rng,
) -> &'a Star {
    // Of several vibes, each has its turn, also those without familiar songs.
    // An artist is best known by their own songs.
    let vibe = filter.vibes.iter().choose(rng);
    let only = |wanted: &dyn Fn(&Vibe, &Star) -> bool| -> Vec<&'a Star> {
        let stars = allowed.iter().copied();
        stars
            .filter(|star| vibe.is_none_or(|vibe| wanted(vibe, star)))
            .collect()
    };
    let mut turn = only(&|vibe, star| vibe.by_artist(star));
    if turn.is_empty() {
        turn = only(&|vibe, star| vibe.fits(star));
    }
    if turn.is_empty() {
        turn = allowed.to_vec();
    }
    let choose = |heard: bool| -> Vec<&'a Star> {
        turn.iter()
            .copied()
            .filter(|star| star.heard.is_some() == heard && !star.spot.direction.is_empty())
            .collect()
    };
    let mut leaders = choose(true);
    // Few familiar songs would lead to the same place again and again.
    if leaders.len() < 10 {
        leaders.extend(choose(false));
    }
    if leaders.is_empty() {
        leaders = turn;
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
    // The place to go on from is close, so that it takes more tries to find
    // a way there.
    let from = memory.centers.back().filter(|_| ask.flow);
    let (tries, skip) = if from.is_some() { (72, 1) } else { (24, 0) };
    let weights: f32 = cells.iter().map(|stars| (stars.len() as f32).sqrt()).sum();
    for _ in 0..tries {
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
                .rev()
                .skip(skip)
                .map(|spot| spot.similarity(&star.spot))
                .fold(0.0, f32::max)
        };
        let near = memory
            .regions
            .iter()
            .rev()
            .skip(skip)
            .map(|at| (star.at[0] - at[0]).hypot(star.at[1] - at[1]))
            .fold(1.0, f32::min);
        let taste = star.heard.as_ref().map_or(0.5, |heard| heard.taste(now));
        let fondness = galaxy
            .fondness
            .get(&star.artist)
            .copied()
            .unwrap_or_default();
        let step = from.map_or(0.0, |from| {
            let off = (from.similarity(&star.spot) - STEP) / 0.3;
            1.5 * (1.0 - off * off).max(-1.0)
        });
        let score = near - similar(&memory.centers)
            + step
            + 1.5 * filter.strength(star)
            + 0.2 * taste
            + 0.05 * fondness.ln_1p()
            + rng.random_range(0.0..0.5);
        // It takes long to say how much room there is, and it cannot help
        // everyone.
        if score + 1.5 * ROOM <= best.0 {
            continue;
        }
        let score = score + 1.5 * room(star, free, ask.count).min(ROOM);
        if score > best.0 {
            best = (score, star);
        }
    }
    best.1
}

/// `usual` is how much the user likes a familiar song on average.
fn value(
    star: &Star,
    fondness: f32,
    usual: f32,
    filter: &Filter,
    lately: &HashSet<&str>,
    now: i64,
) -> f32 {
    let mut value = 0.2 * filter.strength(star);
    if let Some(heard) = &star.heard {
        value += FAVOR * (heard.taste(now) - usual);
        // Old favorites are welcome back.
        if let Some(last) = heard.listening.last {
            let days = ((now - last) / DAY).max(0) as f32;
            value += 0.08 * (days / 365.0).min(1.0) - 0.15 * (-days / 14.0).exp();
        }
    } else {
        value += 0.03 * fondness.ln_1p().min(3.0);
        // The user may know a hit without having saved it, more so by an
        // artist they listen to. Whoever asks for hits gets them.
        if let Some(plays) = star.plays.filter(|_| !filter.wishes.sized()) {
            let hit = (plays as f32 / HIT).log10().clamp(0.0, 1.0);
            value -= hit * if fondness > 0.0 { 0.35 } else { 0.2 };
        }
    }
    if filter.asks_for_artist(star) {
        value += 0.25;
    } else if lately.contains(star.artist.as_str()) {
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
fn reason(star: &Star, galaxy: &Galaxy, now: i64) -> String {
    if let Some(heard) = &star.heard {
        let plays = heard.listening.plays;
        return match (heard.listening.last, heard.added) {
            (Some(last), _) if plays >= 3 && now - last > 180 * DAY => {
                format!("{plays} plays, none since {}", date(last))
            }
            _ if plays >= 5 => format!("played {plays} times"),
            _ if !heard.best.is_empty() => {
                let years: Vec<String> = heard.best.iter().map(i32::to_string).collect();
                format!("one of your top songs of {}", years.join(" and "))
            }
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
        vibe::About,
        wishes::{Inputs, read},
    };
    use super::*;
    use crate::model::TrackInfo;
    use rand::{SeedableRng, rngs::SmallRng};
    use std::sync::Arc;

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
                let history = History::default();
                five(galaxy, wishes, &history, &mut memory, &mut rng)
            })
            .collect()
    }
    fn five(
        galaxy: &Galaxy,
        wishes: &Wishes,
        history: &History,
        memory: &mut Memory,
        rng: &mut SmallRng,
    ) -> Option<Batch> {
        let ask = Ask {
            wishes,
            count: 5,
            repeat: true,
            without: &HashSet::new(),
            artists: &[],
            center: None,
            flow: false,
        };
        next_batch(galaxy, &ask, history, memory, NOW, rng)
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
        let mut familiar = 0;
        let mut seen = HashSet::new();
        for batch in &batches {
            assert_eq!(batch.picks.len(), 5);
            let stars: Vec<_> = batch.picks.iter().map(|pick| star(&galaxy, pick)).collect();
            assert!(
                stars.iter().all(|star| star.tags[0].0 == batch.name),
                "{batch:?}"
            );
            genres.insert(batch.name.clone());
            familiar += usize::from(batch.picks[0].heard);
            let artists: HashSet<_> = stars.iter().map(|star| &star.artist).collect();
            assert_eq!(artists.len(), 5);
            for star in stars {
                assert!(seen.insert(star.key.clone()), "{} repeats", star.key);
            }
        }
        assert_eq!(genres.len(), 6);
        // Once the familiar songs of a genre are used up, a new one may begin.
        // Rounding differs between systems, and so does whether that happens.
        assert!(familiar >= 19, "{familiar}");
        assert!((share(&batches, |pick| pick.heard) - 0.5).abs() < 0.03);
    }

    #[test]
    fn long_lists_stay_similar_and_go_on_where_they_stopped() {
        let galaxy = galaxy();
        let everything = Wishes::default();
        for seed in 0..5 {
            let mut memory = Memory::default();
            let mut rng = SmallRng::seed_from_u64(seed);
            let mut without = HashSet::new();
            let mut center: Option<String> = None;
            let mut artists = Vec::new();
            for count in [15, 5] {
                let ask = Ask {
                    wishes: &everything,
                    count,
                    repeat: false,
                    without: &without,
                    artists: &[],
                    center: center.as_deref(),
                    flow: false,
                };
                let history = History::default();
                let batch = next_batch(&galaxy, &ask, &history, &mut memory, NOW, &mut rng);
                let batch = batch.unwrap();
                assert_eq!(batch.picks.len(), count);
                let genre = batch.center.clone();
                assert_eq!(center.get_or_insert(genre), &batch.center);
                for pick in &batch.picks {
                    let star = star(&galaxy, pick);
                    assert_eq!(star.tags[0].0, batch.name);
                    assert!(without.insert(pick.uri.clone()));
                    artists.push(star.artist.clone());
                }
            }
            for near in artists[..15].windows(APART) {
                assert_eq!(near.iter().collect::<HashSet<_>>().len(), APART);
            }
        }
    }

    #[test]
    fn what_is_not_wanted_never_comes() {
        let mut galaxy = galaxy();
        for (i, star) in galaxy.stars.iter_mut().enumerate() {
            if i % 9 == 0 {
                Arc::make_mut(&mut star.track).name.push_str(" (Remix)");
            }
            Arc::make_mut(&mut star.tags).push((["sad", "happy"][i % 2].into(), 0.4));
        }
        galaxy.words = super::super::space::Vocabulary::new(
            galaxy.stars.iter().map(|star| star.tags.as_slice()),
        );
        for (text, wrong) in [
            ("no folk, no remixes", ["folk", "folk"]),
            ("sad but not jazz or metal", ["jazz", "metal"]),
            ("but not Opera 4", ["opera4", "opera4"]),
        ] {
            let batches = batches(&galaxy, &wishes(&[("sound", text)]), 12);
            assert_eq!(batches.len(), 12, "{text}");
            for pick in batches.iter().flat_map(|batch| &batch.picks) {
                let star = star(&galaxy, pick);
                assert!(
                    !wrong.contains(&star.tags[0].0.as_str()),
                    "{text}: {star:?}"
                );
                assert!(!wrong.contains(&star.artist.as_str()), "{text}: {star:?}");
                assert!(!text.contains("remixes") || !star.track.name.contains("Remix"));
                assert!(!text.contains("sad") || star.tags[1].0 == "sad");
            }
        }
        // Both words count, and in any order.
        for batch in batches(&galaxy, &wishes(&[("sound", "something jazzy and sad")]), 4) {
            for pick in &batch.picks {
                let star = star(&galaxy, pick);
                assert_eq!(
                    (star.tags[0].0.as_str(), star.tags[1].0.as_str()),
                    ("jazz", "sad")
                );
            }
        }
        let typed = wishes(&[("sound", "sad, xqzwv")]);
        assert_eq!(Filter::new(&galaxy, &typed).unknown(&galaxy), Some("xqzwv"));
    }

    #[test]
    fn hits_are_no_news_unless_they_are_wanted() {
        let mut galaxy = galaxy();
        for (i, star) in galaxy.stars.iter_mut().enumerate() {
            star.plays = Some([2_000_000, 1_500_000_000][i / 6 % 4 / 2]);
        }
        let hits = |wishes: &Wishes| {
            share(&batches(&galaxy, wishes, 10), |pick| {
                star(&galaxy, pick).plays.unwrap() > 1_000_000_000
            })
        };
        let new = hits(&wishes(&[("heard", "none")]));
        assert!(new < 0.25, "{new}");
        assert_eq!(hits(&wishes(&[("heard", "none"), ("plays", "hits")])), 1.0);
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
    fn none_and_all_hold_when_few_songs_fit() {
        let galaxy = galaxy();
        for (share, heard) in [("none", false), ("all", true)] {
            let wishes = wishes(&[("sound", "jazz"), ("plays", "to 400k"), ("heard", share)]);
            let filter = Filter::new(&galaxy, &wishes);
            let fitting = |star: &&Star| filter.allows(star) && star.heard.is_some() == heard;
            let most = galaxy.stars.iter().filter(fitting).count();
            assert!((1..5).contains(&most), "{most}");
            for batch in batches(&galaxy, &wishes, 4) {
                assert_eq!(batch.picks.len(), most);
                assert!(batch.picks.iter().all(|pick| pick.heard == heard));
            }
        }
        let wishes = wishes(&[("sound", "jazz"), ("heard", "none"), ("known", "none")]);
        for batch in batches(&galaxy, &wishes, 8) {
            for pick in &batch.picks {
                assert!(star(&galaxy, pick).artist.starts_with("other"));
            }
        }
    }

    #[test]
    fn shares_are_kept_exactly() {
        let galaxy = galaxy();
        for (text, expected) in [("none", 0.0), ("20", 0.2), ("70%", 0.7), ("all", 1.0)] {
            let batches = batches(&galaxy, &wishes(&[("heard", text)]), 12);
            let heard = share(&batches, |pick| pick.heard);
            assert!((heard - expected).abs() < 0.02, "{text}: {heard}");
        }
        // The same for artists, with songs that the user knows and without.
        let known = |pick: &Pick| star(&galaxy, pick).known_artist;
        for (artists, songs, by_known, heard) in [
            ("none", "none", 0.0, 0.0),
            ("all", "none", 1.0, 0.0),
            ("none", "", 0.0, 0.0),
            ("30", "", 0.3, 0.2),
            ("60%", "", 0.6, 0.4),
            ("all", "", 1.0, 0.5),
            ("60%", "20%", 0.6, 0.2),
            ("all", "all", 1.0, 1.0),
            ("", "", 0.75, 0.5),
        ] {
            let batches = batches(
                &galaxy,
                &wishes(&[("known", artists), ("heard", songs)]),
                12,
            );
            let shares = [share(&batches, known), share(&batches, |pick| pick.heard)];
            for (share, expected) in shares.into_iter().zip([by_known, heard]) {
                assert!(
                    (share - expected).abs() < 0.04,
                    "{artists}, {songs}: {shares:?}"
                );
            }
        }
        let never = wishes(&[("known", "none"), ("heard", "all")]);
        assert!(batches(&galaxy, &never, 1).is_empty());
    }

    #[test]
    fn typed_limits_hold_for_every_pick() {
        let galaxy = galaxy();
        type Check = fn(&Star) -> bool;
        let checks: [(&str, &str, Check); 4] = [
            ("sound", "folk, jazz", |s| {
                ["folk", "jazz"].contains(&s.tags[0].0.as_str())
            }),
            ("released", "90s", |s| {
                s.year.is_some_and(|y| (1990..2000).contains(&y))
            }),
            ("plays", "under 1m", |s| s.plays.unwrap() <= 1_000_000),
            ("plays", "over 2m", |s| s.plays.unwrap() >= 2_000_000),
        ];
        for (name, text, check) in checks {
            let batches = batches(&galaxy, &wishes(&[(name, text)]), 6);
            assert_eq!(batches.len(), 6, "{name}");
            for pick in batches.iter().flat_map(|batch| &batch.picks) {
                assert!(check(star(&galaxy, pick)), "{name} {text}: {pick:?}");
            }
        }
    }

    #[test]
    fn a_vibe_can_be_an_artist() {
        let galaxy = galaxy();
        let by = |pick: &Pick| star(&galaxy, pick).artist == "opera4";
        for text in ["Opera 4", "the OPERA-4"] {
            let opera = batches(&galaxy, &wishes(&[("sound", text)]), 3);
            assert_eq!(opera.len(), 3);
            assert!(opera.iter().all(|batch| batch.name == "opera"));
            assert!(share(&opera, by) > 0.1, "{text}");
        }
        assert_eq!(
            batches(&galaxy, &wishes(&[("sound", "Nobody Real")]), 1),
            []
        );
        // Next to a genre, both have their turn.
        let both = batches(&galaxy, &wishes(&[("sound", "Opera 4, folk")]), 12);
        let names: HashSet<_> = both.iter().map(|batch| batch.name.as_str()).collect();
        assert_eq!(names, HashSet::from(["opera", "folk"]));
    }

    #[test]
    fn a_vibe_can_be_what_was_found_for_it() {
        let mut galaxy = galaxy();
        let metal = galaxy.stars.iter().filter(|star| star.tags[0].0 == "metal");
        let about = About {
            artist: None,
            means: None,
            songs: metal.step_by(4).map(|star| star.key.clone()).collect(),
        };
        let some = about.songs.clone();
        galaxy.about.insert("night drive".into(), about);
        let found = batches(&galaxy, &wishes(&[("sound", "Night  Drive")]), 4);
        let picks: Vec<_> = found.iter().flat_map(|batch| &batch.picks).collect();
        assert_eq!(picks.len(), 20);
        assert!(
            picks
                .iter()
                .all(|pick| star(&galaxy, pick).tags[0].0 == "metal")
        );
        // Others that are just like them fit as well.
        assert!(
            picks
                .iter()
                .any(|pick| !some.contains(&star(&galaxy, pick).key))
        );
    }

    #[test]
    fn small_selections_repeat_and_impossible_ones_end() {
        let galaxy = galaxy();
        let small = wishes(&[
            ("sound", "folk"),
            ("released", "1980-1999"),
            ("heard", "all"),
        ]);
        let repeated = batches(&galaxy, &small, 30);
        assert_eq!(repeated.len(), 30);
        // In turns, and not some of them again and again.
        let filter = Filter::new(&galaxy, &small);
        let fits = |star: &&Star| star.heard.is_some() && filter.allows(star);
        let songs = galaxy.stars.iter().filter(fits).count();
        assert!((11..25).contains(&songs), "{songs}");
        let picks: Vec<_> = repeated.iter().flat_map(|b| &b.picks).collect();
        for (at, pick) in picks.iter().enumerate() {
            let recent = &picks[at.saturating_sub(songs / 3)..at];
            assert!(!recent.iter().any(|p| p.uri == pick.uri), "{at}");
        }
        assert!(batches(&galaxy, &wishes(&[("sound", "polka")]), 1).is_empty());
        assert!(batches(&Galaxy::default(), &Wishes::default(), 1).is_empty());
        // Unknown numbers do not pass a limit.
        assert!(batches(&galaxy, &wishes(&[("listeners", "niche")]), 1).is_empty());
        let mut unknown = galaxy.clone();
        unknown.stars.iter_mut().for_each(|star| star.plays = None);
        assert!(batches(&unknown, &wishes(&[("plays", "to 10k")]), 1).is_empty());
        // Spotify hides small ones, which is not the same.
        let mut hidden = galaxy.clone();
        hidden
            .stars
            .iter_mut()
            .for_each(|star| star.plays = Some(0));
        for (text, fits) in [
            ("-1000", true),
            ("0-5k", true),
            ("under 10k", true),
            // From 1,000 on.
            ("1-5k", false),
            ("2k-", false),
            ("", true),
        ] {
            let found = batches(&hidden, &wishes(&[("plays", text)]), 1);
            assert_eq!(!found.is_empty(), fits, "{text}");
        }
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
            let anything = Wishes::default();
            let batch = five(&galaxy, &anything, &history, &mut memory, &mut rng).unwrap();
            assert_ne!(batch.name, "folk");
        }
        let folk = wishes(&[("sound", "folk"), ("heard", "none")]);
        let batch = five(&galaxy, &folk, &history, &mut memory, &mut rng);
        assert!(batch.is_none());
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
        let batch = five(&galaxy, &wishes, &history, &mut memory, &mut rng);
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
        let small = [("listeners", "<10k"), ("sound", "jazz, trap")];
        let mut jazz = false;
        for seed in 0..5 {
            for batch in seeded(&galaxy, &wishes(&small), 2, seed) {
                let mut picks = batch.picks.iter().map(|pick| star(&galaxy, pick));
                jazz |= batch.name == "jazz";
                assert!(picks.all(|star| star.tags[0].0 == batch.name), "{batch:?}");
            }
            // A share that was typed holds all the same.
            let typed = wishes(&[small[0], small[1], ("heard", "all")]);
            let batches = seeded(&galaxy, &typed, 2, seed);
            assert!(
                batches
                    .iter()
                    .flat_map(|batch| &batch.picks)
                    .all(|pick| pick.heard)
            );
        }
        assert!(jazz);
    }
}
