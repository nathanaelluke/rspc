//! Chooses the songs of a batch.
mod filter;
mod selection;

use super::{
    DAY,
    criteria::{Criteria, SIZE_SHARES, artist_size},
    galaxy::{Galaxy, Star},
    history::History,
    space::Position,
    vibe::VibeMatcher,
};
use rand::{Rng, seq::IteratorRandom};
use selection::{Candidate, Quotas, Selection, density, free_songs, reason};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

pub use filter::{Filter, count_matching, count_new, has_enough, usable_during_search, wanted};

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

#[cfg(test)]
mod tests;
