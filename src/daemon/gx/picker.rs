//! Chooses the songs of a batch.
use super::{
    DAY,
    criteria::{Criteria, SIZE_SHARES, artist_size, played, wants},
    galaxy::{Galaxy, Metadata, Origin, Star},
    history::History,
    links::Direction,
    space::Position,
    vibe::{Exclusion, VibeMatcher},
};
use rand::{Rng, seq::IteratorRandom};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

/// Days before a known song is picked again.
const REST_DAYS: i64 = 3;
/// Recently picked songs, which are not picked again.
const RECENT_PICKS: usize = 400;
/// Search for more songs below this many candidates.
const MIN_CANDIDATES: usize = 40;
/// Tag weight from which a song clearly belongs to a genre.
pub const CLEAR_GENRE: f32 = 0.6;
/// Candidates needed per pick while a search is still running.
const CANDIDATES_PER_PICK: usize = 3;
const RECENT_PLACES: usize = 8;
const RECENT_ARTISTS: usize = 50;
/// Known songs whose average a batch starts from.
const CENTER_SONGS: usize = 5;
/// Smallest useful batch. With fewer candidates, earlier songs may repeat.
const MIN_BATCH: usize = 5;
/// Minimum distance between songs by the same artist.
const ARTIST_GAP: usize = 5;
/// A batch may have one more song per artist for every this many songs.
const SONGS_PER_REPEATED_ARTIST: usize = 20;

// Scores are measured in similarity: a song that fits the batch perfectly gets 1
// for that, and one without any relation 0. All other parts of a score are small
// compared to that, so they mostly decide between songs that fit about equally.

/// How much score to give up for the wanted artist size.
const SIZE_PENALTY: f32 = 0.3;
/// How much score to give up for the default share of known songs and artists.
const SHARE_PENALTY: f32 = 0.25;
/// Similarity to the song before, on top of the similarity to the batch.
const PREVIOUS_WEIGHT: f32 = 0.2;
/// How well the song matches the Vibe text.
const VIBE_WEIGHT: f32 = 0.2;
/// For known songs: taste compared to the average known song.
const TASTE_WEIGHT: f32 = 0.16;
/// For new songs: logarithm of the taste for their artist, at most 3.
const ARTIST_TASTE_WEIGHT: f32 = 0.03;
/// For known songs that were not played for a year. Less for a shorter time.
const LONG_UNHEARD_BONUS: f32 = 0.08;
/// For known songs that were just played. Fades over the days given below.
const JUST_HEARD_PENALTY: f32 = 0.15;
const JUST_HEARD_DAYS: f32 = 14.0;
/// Plays from which a new song counts as a hit. The penalty is complete at ten
/// times as many. Hits by known artists are the most likely to be known.
const HIT_PLAYS: f32 = 1e8;
const HIT_PENALTY: f32 = 0.2;
const HIT_PENALTY_KNOWN_ARTIST: f32 = 0.35;
/// For songs by an artist that the Vibe text names.
const NAMED_ARTIST_BONUS: f32 = 0.25;
/// For songs by an artist of the last batches.
const RECENT_ARTIST_PENALTY: f32 = 0.2;
/// Largest random bonus, so that the same request gives different songs.
const PICK_CHANCE: f32 = 0.12;

// The score of a seed. The distance to earlier batches on the map and the
// similarity to them count once each, so between -1 and 1 in total.

/// The match with the Vibe text. Outweighs the distance to earlier batches.
const VIBE_SEED_WEIGHT: f32 = 1.5;
const SEED_TASTE_WEIGHT: f32 = 0.2;
/// The taste of a new song, which has none of its own. Known songs have at least 1.
const NEW_SEED_TASTE: f32 = 0.5;
/// Logarithm of the taste for the artist.
const SEED_ARTIST_WEIGHT: f32 = 0.05;
/// Similarity to the songs that could follow, so that a batch has enough of them.
/// Beyond the limit, the songs of a batch would all sound the same.
const DENSITY_WEIGHT: f32 = 1.5;
const MAX_DENSITY_BONUS: f32 = 0.7;
/// In endless mode, the next batch should be similar to the last one, but not
/// too similar. The bonus is 0 at this distance from the target.
const STEP_WEIGHT: f32 = 1.5;
const BATCH_SIMILARITY: f32 = 0.45;
const BATCH_SIMILARITY_RANGE: f32 = 0.3;
/// Largest random bonus for a seed. Varies the start of similar requests.
const SEED_CHANCE: f32 = 0.5;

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
    /// Key of the song that the batch was built around.
    pub center: String,
}

/// Input for the next batch.
pub struct BatchRequest<'a> {
    pub criteria: &'a Criteria,
    /// Maximum number of songs.
    pub count: usize,
    /// Allow earlier songs if there are too few others.
    pub repeat: bool,
    /// URIs that are already queued.
    pub without: &'a HashSet<String>,
    /// Artists of the songs that this batch continues.
    pub artists: &'a [String],
    /// Continue the batch that was built around this song.
    pub center: Option<&'a str>,
    /// Start close to the end of the last batch.
    pub flow: bool,
}

/// Shares of 0 and 100 percent are strict limits.
pub fn wanted(criteria: &Criteria, star: &Star) -> bool {
    wants(criteria.heard, star.heard.is_some()) && wants(criteria.known, star.known_artist)
}

/// The target share of known songs, and of known artists among the new songs.
fn shares(criteria: &Criteria) -> (f32, f32) {
    let Some(known) = criteria.known else {
        return (criteria.heard.unwrap_or(0.5), 0.5);
    };
    // Known songs are by known artists. By default they make up two thirds of
    // the known-artist share.
    let heard = (criteria.heard).unwrap_or_else(|| (known * 2.0 / 3.0).min(0.5));
    let new = (known - heard) / (1.0 - heard).max(f32::EPSILON);
    (heard, new.clamp(0.0, 1.0))
}

/// Number of new, unpicked songs that match with at least this strength.
pub fn count_new(
    galaxy: &Galaxy,
    criteria: &Criteria,
    history: &History,
    memory: &PickHistory,
    min_strength: f32,
) -> usize {
    let filter = Filter::new(galaxy, criteria);
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    (galaxy.stars.iter())
        .filter(|star| star.heard.is_none() && filter.allows(star))
        .filter(|star| min_strength == 0.0 || filter.strength(star) >= min_strength)
        .filter(|star| wanted(criteria, star))
        .filter(|star| !offered.contains(star.key.as_str()) && !history.heard(&star.key))
        .count()
}

/// Number of new songs that match, picked or not.
pub fn count_matching(galaxy: &Galaxy, criteria: &Criteria) -> usize {
    let filter = Filter::new(galaxy, criteria);
    let new = galaxy.stars.iter().filter(|star| star.heard.is_none());
    new.filter(|star| filter.allows(star) && wanted(criteria, star))
        .count()
}

/// Songs that can be picked while a search is still running.
pub fn usable_during_search(new: usize) -> usize {
    new / CANDIDATES_PER_PICK
}

/// Whether there are enough songs without another search.
pub fn has_enough(new: usize, count: usize) -> bool {
    new >= MIN_CANDIDATES.max(2 * count)
}

/// State carried over between batches.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PickHistory {
    offered: VecDeque<String>,
    artists: VecDeque<String>,
    /// Difference between the target and actual shares so far.
    heard_due: f32,
    known_due: f32,
    /// The same difference for each artist size, among new songs.
    sizes_due: [f32; SIZE_SHARES.len()],
    /// Map positions of recent batches.
    regions: VecDeque<[f32; 2]>,
    #[serde(skip)]
    centers: VecDeque<Position>,
    /// The last song of the previous batch.
    #[serde(skip)]
    last: Option<Position>,
}
impl PickHistory {
    /// The artist size furthest below its target share.
    fn most_lacking_size(&self) -> usize {
        let behind = |size: &usize| self.sizes_due[*size] + SIZE_SHARES[*size];
        (0..SIZE_SHARES.len())
            .max_by(|a, b| behind(a).total_cmp(&behind(b)))
            .unwrap_or(0)
    }
    /// Note that a new song of this size was chosen.
    fn count_size(&mut self, size: usize) {
        for (due, share) in self.sizes_due.iter_mut().zip(SIZE_SHARES) {
            *due += share;
        }
        self.sizes_due[size] -= 1.0;
        // Limit the backlog, since some sizes may not be available.
        for due in &mut self.sizes_due {
            *due = due.clamp(-2.0, 2.0);
        }
    }
    fn finish_batch(&mut self, seed: &Star, center: Position, chosen: &[&Star]) {
        self.centers.push_back(center);
        self.last = chosen.last().map(|star| star.spot.clone());
        self.regions.push_back(seed.at);
        while self.regions.len() > RECENT_PLACES {
            self.regions.pop_front();
        }
        while self.centers.len() > RECENT_PLACES {
            self.centers.pop_front();
        }
        for star in chosen {
            self.remember(star);
        }
    }
    fn remember(&mut self, star: &Star) {
        self.offered.push_back(star.key.clone());
        while self.offered.len() > RECENT_PICKS {
            self.offered.pop_front();
        }
        self.artists.push_back(star.artist.clone());
        while self.artists.len() > RECENT_ARTISTS {
            self.artists.pop_front();
        }
    }
}

/// Checks songs against the criteria.
pub struct Filter<'a> {
    criteria: &'a Criteria,
    vibes: Vec<VibeMatcher<'a>>,
    without: Vec<Exclusion<'a>>,
}
impl<'a> Filter<'a> {
    pub fn new(galaxy: &'a Galaxy, criteria: &'a Criteria) -> Self {
        let vibes = criteria.vibes.iter();
        Self {
            criteria,
            vibes: vibes.map(|term| VibeMatcher::new(galaxy, term)).collect(),
            without: (criteria.without.iter())
                .map(|term| Exclusion::new(term))
                .collect(),
        }
    }
    /// Whether the song matches the Vibe text, ignoring all other limits.
    pub fn matches_vibe(&self, star: &Star) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.fits(star)))
            && !self.without.iter().any(|unwanted| unwanted.is(star))
    }
    /// A Vibe text that matches no song.
    pub fn unknown(&self, galaxy: &Galaxy) -> Option<&'a str> {
        let mut vibes = self.criteria.vibes.iter().zip(&self.vibes);
        vibes
            .find(|(_, vibe)| !galaxy.stars.iter().any(|star| vibe.fits(star)))
            .map(|(term, _)| term.as_str())
    }
    fn names_artist(&self, star: &Star) -> bool {
        self.vibes.iter().any(|vibe| vibe.by_artist(star))
    }
    /// Whether to use this song as a seed: if its popularity matches, or, without
    /// popularity limits, if its artist is not well known.
    pub fn can_seed(&self, song: &Metadata, listeners: Option<u64>) -> bool {
        (self.vibes.is_empty() || self.vibes.iter().any(|vibe| vibe.can_seed(&song.tags)))
            && !self
                .without
                .iter()
                .any(|unwanted| unwanted.tagged(&song.tags))
            && often_enough(self.criteria, song.plays)
            && self.artist_can_seed(listeners)
    }
    pub fn artist_can_seed(&self, listeners: Option<u64>) -> bool {
        if self.criteria.sized() {
            within(self.criteria.listeners, listeners)
        } else {
            listeners.is_none_or(|count| artist_size(count) == 0)
        }
    }
    pub fn sized(&self) -> bool {
        self.criteria.sized()
    }
    pub fn limits_artist_size(&self) -> bool {
        self.criteria.listeners.is_some()
    }
    fn strength(&self, star: &Star) -> f32 {
        let strengths = self.vibes.iter().map(|vibe| vibe.strength(star));
        strengths.fold(0.0, f32::max)
    }
    /// Whether the song meets every limit.
    pub fn allows(&self, star: &Star) -> bool {
        let criteria = self.criteria;
        self.matches_vibe(star)
            && criteria.released.is_none_or(|(first, last)| {
                star.year.is_some_and(|year| (first..=last).contains(&year))
            })
            && often_enough(criteria, star.plays)
            && within(criteria.listeners, star.listeners)
    }
}
fn often_enough(criteria: &Criteria, plays: Option<u64>) -> bool {
    (criteria.plays).is_none_or(|range| plays.is_some_and(|count| played(range, count)))
}
fn within(range: Option<(u64, u64)>, value: Option<u64>) -> bool {
    range.is_none_or(|(least, most)| value.is_some_and(|value| (least..=most).contains(&value)))
}

struct Candidate<'a> {
    star: &'a Star,
    /// Index of the artist.
    artist: usize,
    /// Unset if the listener count is unknown.
    size: Option<usize>,
    /// Similarity to the start of the batch, to the last songs (a ring buffer), and to
    /// the previous song.
    start: f32,
    recent: [f32; ARTIST_GAP - 1],
    previous: f32,
    /// By an artist named in the Vibe text.
    by_named_artist: bool,
    /// Score without the similarity to the batch.
    value: f32,
    taken: bool,
}

/// How many songs of each kind a batch still needs.
struct Quotas {
    size: usize,
    heard: usize,
    heard_left: usize,
    new_left: usize,
    /// New songs by known artists.
    known_left: usize,
}
impl Quotas {
    fn new(criteria: &Criteria, memory: &mut PickHistory, size: usize) -> Self {
        let (heard, known) = shares(criteria);
        let heard = quota(&mut memory.heard_due, heard, size);
        Self {
            size,
            heard,
            heard_left: heard,
            new_left: size - heard,
            known_left: quota(&mut memory.known_due, known, size - heard),
        }
    }
    /// Alternate known and new songs in proportion, starting with a known one.
    fn wants_heard(&self) -> bool {
        let new = self.size - self.heard;
        self.new_left == 0
            || self.heard_left > 0
                && self.heard_left * new.max(1) >= self.new_left * self.heard.max(1)
    }
    fn count(&mut self, star: &Star) {
        if star.heard.is_some() {
            self.heard_left = self.heard_left.saturating_sub(1);
        } else {
            self.new_left = self.new_left.saturating_sub(1);
            self.known_left = (self.known_left).saturating_sub(usize::from(star.known_artist));
        }
    }
}

/// The songs of a batch, chosen one after the other.
struct Selection<'a> {
    criteria: &'a Criteria,
    candidates: Vec<Candidate<'a>>,
    /// Where the batch starts.
    anchors: Position,
    previous: Position,
    quotas: Quotas,
    /// The number of songs of each artist, and how many are allowed.
    by_artist: Vec<usize>,
    artist_limit: usize,
    prior_artists: usize,
    last_artists: [usize; ARTIST_GAP - 1],
    chosen: Vec<&'a Star>,
}
/// A candidate and its score.
#[derive(Clone, Copy)]
struct Ranked {
    score: f32,
    index: usize,
}
/// The best candidate under each set of rules, strictest first.
#[derive(Default)]
struct Ranking {
    /// Follows all rules.
    strict: Option<Ranked>,
    any_size: Option<Ranked>,
    /// Ignores the share of known artists, too.
    any_artist_share: Option<Ranked>,
    /// Allows songs by the same artist close to each other.
    repeated_artist: Option<Ranked>,
    /// Ignores all shares, but not how close the songs of an artist are.
    any_share: Option<Ranked>,
    anything: Option<Ranked>,
}
impl Ranking {
    fn note(best: &mut Option<Ranked>, fits: bool, new: Ranked) {
        if fits && best.is_none_or(|best| new.score >= best.score) {
            *best = Some(new);
        }
    }
    /// The strictest rules that any candidate follows, without the artist size.
    fn relaxed(&self) -> Option<Ranked> {
        self.any_size
            .or(self.any_artist_share)
            .or(self.repeated_artist)
            .or(self.any_share)
            .or(self.anything)
    }
}

impl<'a> Selection<'a> {
    /// Add the best remaining song. Returns false if there is none.
    fn add_next(&mut self, memory: &mut PickHistory) -> bool {
        let want_heard = self.quotas.wants_heard();
        let want_size = (!want_heard && !self.criteria.sized()).then(|| memory.most_lacking_size());
        let best = self.rank(want_heard, want_size);
        let Some(index) = self.decide(&best) else {
            return false;
        };
        let pick = &mut self.candidates[index];
        pick.taken = true;
        if let Some(wanted) = want_size {
            memory.count_size(pick.size.unwrap_or(wanted));
        }
        self.quotas.count(pick.star);
        self.by_artist[pick.artist] += 1;
        self.last_artists[(self.prior_artists + self.chosen.len()) % (ARTIST_GAP - 1)] =
            pick.artist;
        self.previous = pick.star.spot.clone();
        self.chosen.push(pick.star);
        true
    }

    fn rank(&mut self, want_heard: bool, want_size: Option<usize>) -> Ranking {
        let turn = self.chosen.len();
        let want_known = self.quotas.known_left > 0;
        // Weight the start of the batch twice and the last few songs once, so
        // that long lists do not drift.
        let recent = self.chosen.iter().rev().take(ARTIST_GAP - 1);
        let around = [&self.anchors, &self.anchors]
            .into_iter()
            .chain(recent.map(|star| &star.spot));
        let length = Direction::length(around.clone().map(|spot| &spot.direction));
        let around = Position::mean_axes(around);
        let mut best = Ranking::default();
        for (index, c) in self.candidates.iter_mut().enumerate() {
            if c.taken {
                continue;
            }
            let spot = &c.star.spot;
            if turn > 0 {
                c.previous = spot.direction.similarity(&self.previous.direction);
                c.recent[(turn - 1) % (ARTIST_GAP - 1)] = c.previous;
            }
            let near = if length > f32::EPSILON {
                (2.0 * c.start + c.recent.iter().sum::<f32>()) / length
            } else {
                0.0
            };
            // The strictest winner qualifies for every fallback. Both distance
            // penalties are nonnegative, so even a perfect fit cannot beat it
            // below this bound. Keep ties for the usual last-wins rule.
            let upper = near + PREVIOUS_WEIGHT * c.previous + c.value;
            if best.strict.is_some_and(|best| upper < best.score) {
                continue;
            }
            let score = near - spot.penalty_from(&around)
                + PREVIOUS_WEIGHT * (c.previous - spot.penalty(&self.previous))
                + c.value;
            let count = self.by_artist[c.artist];
            let seen_turns = self.prior_artists + turn;
            let other = if c.by_named_artist {
                let repeated = seen_turns > 0
                    && self.last_artists[(seen_turns - 1) % (ARTIST_GAP - 1)] == c.artist;
                count < 2 * self.artist_limit && !repeated
            } else {
                count < self.artist_limit && !self.last_artists.contains(&c.artist)
            };
            let fits = c.star.heard.is_some() == want_heard;
            let artist = c.star.heard.is_some() || c.star.known_artist == want_known;
            let sized = want_size.is_none() || c.size.is_none() || c.size == want_size;
            let new = Ranked { score, index };
            Ranking::note(&mut best.strict, fits && artist && other && sized, new);
            Ranking::note(&mut best.any_size, fits && artist && other, new);
            Ranking::note(&mut best.any_artist_share, fits && other, new);
            Ranking::note(&mut best.repeated_artist, fits, new);
            Ranking::note(&mut best.any_share, other, new);
            Ranking::note(&mut best.anything, true, new);
        }
        best
    }

    /// Follow the strictest rules that do not need a much worse match.
    fn decide(&self, best: &Ranking) -> Option<usize> {
        let relaxed = best.relaxed();
        let good_enough =
            |strict: &Ranked| relaxed.is_none_or(|best| best.score - strict.score < SIZE_PENALTY);
        let mut choice = best.strict.filter(good_enough).or(relaxed)?;
        let Criteria { heard, known, .. } = self.criteria;
        // Only shares that the user typed are kept at any price.
        let relaxations = [
            (known.is_none(), best.any_artist_share),
            (heard.is_none() && known.is_none(), best.any_share),
        ];
        for (allowed, other) in relaxations {
            if allowed
                && let Some(other) = other
                && other.score - choice.score > SHARE_PENALTY
            {
                choice = other;
            }
        }
        Some(choice.index)
    }
}

/// The songs to choose from: not picked lately, not played lately and, if they
/// are new, still unplayed.
fn free_songs<'a>(
    allowed: &[&'a Star],
    request: &BatchRequest,
    history: &History,
    memory: &PickHistory,
    now: i64,
) -> Vec<&'a Star> {
    let offered: HashSet<&str> = memory.offered.iter().map(String::as_str).collect();
    let usable = |star: &Star| {
        wanted(request.criteria, star) && (star.heard.is_some() || !history.heard(&star.key))
    };
    let rested = |star: &Star| {
        let last = history.songs().get(&star.key).and_then(|heard| heard.last);
        last.is_none_or(|last| now - last > REST_DAYS * DAY)
    };
    let free: Vec<&Star> = (allowed.iter().copied())
        .filter(|star| usable(star) && !offered.contains(star.key.as_str()) && rested(star))
        .collect();
    let least = request.count.min(MIN_BATCH);
    if !request.repeat || free.len() >= least {
        return free;
    }
    // Repeat the songs of a small selection that were picked longest ago.
    let mut free: Vec<&Star> = allowed
        .iter()
        .copied()
        .filter(|star| usable(star))
        .collect();
    let turns: HashMap<&str, usize> = (memory.offered.iter())
        .enumerate()
        .map(|(turn, key)| (key.as_str(), turn + 1))
        .collect();
    free.sort_by_key(|star| turns.get(star.key.as_str()).copied().unwrap_or(0));
    free.truncate((free.len() / 2).max(least));
    free
}

/// Choose the next batch. Returns nothing if no song matches.
pub fn next_batch(
    galaxy: &Galaxy,
    request: &BatchRequest,
    history: &History,
    memory: &mut PickHistory,
    now: i64,
    rng: &mut impl Rng,
) -> Option<Batch> {
    let picker = Picker {
        galaxy,
        request,
        filter: Filter::new(galaxy, request.criteria),
        now,
    };
    // Known songs can seed a batch even if only new ones are wanted.
    let allowed = picker.allowed_songs();
    let free = free_songs(&allowed, request, history, memory, now);
    if free.is_empty() {
        return None;
    }
    let seed = (request.center)
        .and_then(|center| galaxy.stars.iter().find(|star| star.key == center))
        .unwrap_or_else(|| picker.choose_seed(&allowed, &free, memory, rng));
    let mut selection = picker.selection(seed, &free, memory, rng);
    while selection.chosen.len() < selection.quotas.size && selection.add_next(memory) {}
    let Selection { quotas, chosen, .. } = selection;
    // Drop the backlog if there were not enough songs.
    if quotas.heard_left + quotas.new_left > 0 {
        memory.heard_due = 0.0;
    }
    let center = Position::mean(chosen.iter().map(|star| &star.spot));
    let name = galaxy.words.name(&center.sound).unwrap_or("mixed");
    memory.finish_batch(seed, center.clone(), &chosen);
    let picks = (chosen.into_iter())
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
        name: name.to_owned(),
        picks,
        center: seed.key.clone(),
    })
}

/// What all steps of choosing a batch need.
struct Picker<'a> {
    galaxy: &'a Galaxy,
    request: &'a BatchRequest<'a>,
    filter: Filter<'a>,
    now: i64,
}

impl<'a> Picker<'a> {
    /// All songs that meet the limits and are not queued yet.
    fn allowed_songs(&self) -> Vec<&'a Star> {
        (self.galaxy.stars.iter())
            .filter(|star| self.filter.allows(star))
            .filter(|star| {
                let uri = star.track.uri.as_ref();
                uri.is_some_and(|uri| !self.request.without.contains(uri))
            })
            .collect()
    }

    /// Choose the song to build the batch around: liked by the user and away
    /// from recent batches.
    fn choose_seed(
        &self,
        allowed: &[&'a Star],
        free: &[&Star],
        memory: &PickHistory,
        rng: &mut impl Rng,
    ) -> &'a Star {
        let stars = self.possible_seeds(allowed, rng);
        // Sample by map cell, so that dense regions do not dominate.
        let cell = |star: &Star| {
            let index = |v: f32| ((v + 1.0) * 5.0).clamp(0.0, 9.0) as usize;
            index(star.at[1]) * 10 + index(star.at[0])
        };
        let mut cells: Vec<Vec<&Star>> = vec![Vec::new(); 100];
        for star in &stars {
            cells[cell(star)].push(star);
        }
        cells.retain(|stars| !stars.is_empty());
        let weight = |stars: &Vec<&Star>| (stars.len() as f32).sqrt();
        let weights: f32 = cells.iter().map(weight).sum();
        // Continuing from the last batch narrows the choice, so try more songs.
        let follows = self.request.flow && !memory.centers.is_empty();
        let tries = if follows { 72 } else { 24 };
        let mut best = (f32::MIN, stars[0]);
        for _ in 0..tries {
            let mut left = rng.random_range(0.0..weights.max(f32::MIN_POSITIVE));
            let stars = cells
                .iter()
                .find(|stars| {
                    left -= weight(stars);
                    left <= 0.0
                })
                .unwrap_or(&cells[0]);
            let star = stars[rng.random_range(0..stars.len())];
            let score = self.seed_score(star, memory) + rng.random_range(0.0..SEED_CHANCE);
            // Density is expensive to compute. Skip it if the song cannot win anyway.
            if score + DENSITY_WEIGHT * MAX_DENSITY_BONUS <= best.0 {
                continue;
            }
            let density = density(star, free, self.request.count).min(MAX_DENSITY_BONUS);
            let score = score + DENSITY_WEIGHT * density;
            if score > best.0 {
                best = (score, star);
            }
        }
        best.1
    }

    fn possible_seeds(&self, allowed: &[&'a Star], rng: &mut impl Rng) -> Vec<&'a Star> {
        /// Below this many known songs, new ones can be seeds as well.
        const MIN_KNOWN: usize = 10;
        // Choose one of several Vibe texts at random. For an artist, prefer their
        // own songs.
        let vibe = self.filter.vibes.iter().choose(rng);
        let matching = |matches: &dyn Fn(&VibeMatcher, &Star) -> bool| -> Vec<&'a Star> {
            let stars = allowed.iter().copied();
            stars
                .filter(|star| vibe.is_none_or(|vibe| matches(vibe, star)))
                .collect()
        };
        let mut stars = matching(&|vibe, star| vibe.by_artist(star));
        if stars.is_empty() {
            stars = matching(&|vibe, star| vibe.fits(star));
        }
        if stars.is_empty() {
            stars = allowed.to_vec();
        }
        let placed = |heard: bool| {
            (stars.iter().copied())
                .filter(move |star| star.heard.is_some() == heard)
                .filter(|star| !star.spot.direction.is_empty())
        };
        let mut seeds: Vec<&Star> = placed(true).collect();
        if seeds.len() < MIN_KNOWN {
            seeds.extend(placed(false));
        }
        if seeds.is_empty() { stars } else { seeds }
    }

    /// How good a batch around this song would be, without its density.
    fn seed_score(&self, star: &Star, memory: &PickHistory) -> f32 {
        let last = memory.centers.back().filter(|_| self.request.flow);
        // A batch that follows the last one may be close to it, but not to the
        // batches before.
        let skip = usize::from(last.is_some());
        let similarity = (memory.centers.iter().rev().skip(skip))
            .map(|center| center.similarity(&star.spot))
            .fold(0.0, f32::max);
        let distance = (memory.regions.iter().rev().skip(skip))
            .map(|at| (star.at[0] - at[0]).hypot(star.at[1] - at[1]))
            .fold(1.0, f32::min);
        let step = last.map_or(0.0, |last| {
            let off = (last.similarity(&star.spot) - BATCH_SIMILARITY) / BATCH_SIMILARITY_RANGE;
            STEP_WEIGHT * (1.0 - off * off).max(-1.0)
        });
        let taste = (star.heard.as_ref()).map_or(NEW_SEED_TASTE, |heard| heard.taste(self.now));
        distance - similarity
            + step
            + VIBE_SEED_WEIGHT * self.filter.strength(star)
            + SEED_TASTE_WEIGHT * taste
            + SEED_ARTIST_WEIGHT * self.artist_taste(star).ln_1p()
    }

    /// The mean position of the seed and the known songs around it.
    fn start_position(&self, seed: &Star) -> Position {
        let allowed = |star: &Star| self.filter.allows(star);
        let around = (self.galaxy).similar_known_songs(seed, CENTER_SONGS - 1, allowed);
        let songs: Vec<&Star> = std::iter::once(seed).chain(around).collect();
        let start = Position::mean(songs.iter().map(|star| &star.spot));
        // Similar songs can drift away from the Vibe text, so pull the start back.
        let vibe = self.filter.vibes.iter().find(|vibe| vibe.fits(seed));
        match vibe.and_then(VibeMatcher::place) {
            Some(middle) => Position::mean([&start, middle]),
            None => start,
        }
    }

    /// Prepare the candidates of a batch around the seed.
    fn selection(
        &self,
        seed: &Star,
        free: &[&'a Star],
        memory: &mut PickHistory,
        rng: &mut impl Rng,
    ) -> Selection<'a> {
        let anchors = self.start_position(seed);
        let last = memory.last.as_ref().filter(|_| self.request.flow);
        let previous = last.unwrap_or(&seed.spot).clone();
        let average_taste = {
            let known = free.iter().filter_map(|star| star.heard.as_ref());
            let (count, sum) = known.fold((0, 0.0), |(count, sum), heard| {
                (count + 1, sum + heard.taste(self.now))
            });
            sum / count.max(1) as f32
        };
        // Use integer indices, because comparing names is slow.
        let mut names: HashMap<&str, usize> = HashMap::new();
        let mut by_artist: Vec<usize> = Vec::new();
        for artist in self.request.artists {
            let next = names.len();
            let index = *names.entry(artist).or_insert(next);
            by_artist.resize(names.len(), 0);
            by_artist[index] += 1;
        }
        let recent_artists: HashSet<&str> = memory.artists.iter().map(String::as_str).collect();
        let candidates: Vec<Candidate> = (free.iter())
            .map(|star| {
                let next = names.len();
                let direction = &star.spot.direction;
                Candidate {
                    star,
                    artist: *names.entry(&star.artist).or_insert(next),
                    size: star.listeners.map(artist_size),
                    by_named_artist: self.filter.names_artist(star),
                    value: self.song_value(star, average_taste, &recent_artists)
                        + rng.random_range(0.0..PICK_CHANCE),
                    start: direction.similarity(&anchors.direction),
                    recent: [0.0; ARTIST_GAP - 1],
                    previous: direction.similarity(&previous.direction),
                    taken: false,
                }
            })
            .collect();
        by_artist.resize(names.len(), 0);
        let mut last_artists = [usize::MAX; ARTIST_GAP - 1];
        let tail = self.request.artists.len().saturating_sub(ARTIST_GAP - 1);
        let mut prior_artists = 0;
        for (slot, artist) in last_artists.iter_mut().zip(&self.request.artists[tail..]) {
            if let Some(&index) = names.get(artist.as_str()) {
                *slot = index;
            }
            prior_artists += 1;
        }
        let size = self.request.count.min(candidates.len());
        Selection {
            criteria: self.request.criteria,
            candidates,
            anchors,
            previous,
            quotas: Quotas::new(self.request.criteria, memory, size),
            by_artist,
            artist_limit: 1 + (self.request.artists.len() + size) / SONGS_PER_REPEATED_ARTIST,
            prior_artists,
            last_artists,
            chosen: Vec::with_capacity(size),
        }
    }

    /// The score of a song by itself, without its similarity to the batch.
    fn song_value(&self, star: &Star, average_taste: f32, recent_artists: &HashSet<&str>) -> f32 {
        let mut value = VIBE_WEIGHT * self.filter.strength(star);
        if let Some(heard) = &star.heard {
            value += TASTE_WEIGHT * (heard.taste(self.now) - average_taste);
            if let Some(last) = heard.listening.last {
                let days = ((self.now - last) / DAY).max(0) as f32;
                value += LONG_UNHEARD_BONUS * (days / 365.0).min(1.0)
                    - JUST_HEARD_PENALTY * (-days / JUST_HEARD_DAYS).exp();
            }
        } else {
            let artist_taste = self.artist_taste(star);
            value += ARTIST_TASTE_WEIGHT * artist_taste.ln_1p().min(3.0);
            // Lower hits unless popularity was requested, since the user probably
            // knows them.
            if let Some(plays) = star.plays.filter(|_| !self.filter.sized()) {
                let hit = (plays as f32 / HIT_PLAYS).log10().clamp(0.0, 1.0);
                value -= hit
                    * if artist_taste > 0.0 {
                        HIT_PENALTY_KNOWN_ARTIST
                    } else {
                        HIT_PENALTY
                    };
            }
        }
        if self.filter.names_artist(star) {
            value += NAMED_ARTIST_BONUS;
        } else if recent_artists.contains(star.artist.as_str()) {
            value -= RECENT_ARTIST_PENALTY;
        }
        value
    }

    fn artist_taste(&self, star: &Star) -> f32 {
        let taste = self.galaxy.artist_taste.get(&star.artist);
        taste.copied().unwrap_or_default()
    }
}

/// How many of the next songs belong to a share. The rounding error is carried
/// over to the next batch.
fn quota(due: &mut f32, share: f32, size: usize) -> usize {
    let wanted = share * size as f32 + *due;
    let count = (wanted.round().max(0.0) as usize).min(size);
    *due = (wanted - count as f32).clamp(-1.0, 1.0);
    count
}

/// Average similarity of the closest candidates. High if a batch can start
/// here.
fn density(star: &Star, free: &[&Star], size: usize) -> f32 {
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

fn date(at: i64) -> String {
    chrono::DateTime::from_timestamp(at, 0)
        .unwrap_or_default()
        .format("%B %Y")
        .to_string()
}

/// A short explanation for the pick.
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
    if galaxy
        .artist_taste
        .get(&star.artist)
        .is_some_and(|f| *f > 0.0)
    {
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
mod tests;
