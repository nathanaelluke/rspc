//! The space that songs live in. Its many dimensions are the directions that
//! come from the ties between songs, the year of release, how known the song
//! and its artist are, and when the user listened. Close together means
//! similar. The map is this space drawn flat.
use super::links::Direction;
use rand::{RngExt, SeedableRng, rngs::SmallRng};
use std::collections::HashMap;

/// Moods describe many genres alike, so they say less about where a song
/// belongs, and they make poor names for regions.
const MOODS: &[&str] = &[
    "angst",
    "atmospheric",
    "calm",
    "chill",
    "classy",
    "cozy",
    "dark",
    "emotional",
    "energetic",
    "epic",
    "ethereal",
    "fast",
    "gentle",
    "happy",
    "love",
    "melancholy",
    "mellow",
    "moody",
    "motivation",
    "nature",
    "nostalgia",
    "peaceful",
    "pump up",
    "quiet",
    "rain",
    "relaxing",
    "romantic",
    "sad",
    "slow",
    "smooth",
    "soft",
    "soothing",
    "soulful",
    "spiritual",
    "spooky",
    "tranquil",
    "upbeat",
];
const MOOD_WEIGHT: f32 = 0.45;

pub fn is_mood(tag: &str) -> bool {
    MOODS.binary_search(&tag).is_ok()
}

/// Tags with their weights, ordered by tag and scaled to length one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sound(Vec<(u16, f32)>);
impl Sound {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn mean<'a>(sounds: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut sum: HashMap<u16, f32> = HashMap::new();
        for (tag, weight) in sounds.into_iter().flat_map(|sound| &sound.0) {
            *sum.entry(*tag).or_default() += weight;
        }
        Self::unit(sum.into_iter().collect())
    }
    fn unit(mut tags: Vec<(u16, f32)>) -> Self {
        let length = tags.iter().map(|(_, w)| w * w).sum::<f32>().sqrt();
        if length <= f32::EPSILON {
            return Self::default();
        }
        tags.sort_unstable_by_key(|(tag, _)| *tag);
        for (_, weight) in &mut tags {
            *weight /= length;
        }
        Self(tags)
    }
}

/// A dimension between two kinds of songs. Tags name some songs at both ends;
/// all others are somewhere along the way.
pub struct Poles {
    low: &'static [&'static str],
    high: &'static [&'static str],
}
/// Calm to energetic, dark to bright, and acoustic to electronic.
pub const FEELS: [Poles; 3] = [
    Poles {
        low: &[
            "calm", "gentle", "mellow", "peaceful", "quiet", "relaxing", "slow", "soothing",
            "tranquil",
        ],
        high: &["energetic", "epic", "fast", "motivation", "pump up"],
    },
    Poles {
        low: &["angst", "dark", "melancholy", "moody", "sad", "spooky"],
        high: &["cozy", "happy", "upbeat"],
    },
    Poles {
        low: &[
            "acoustic",
            "bluegrass",
            "classical",
            "classical piano",
            "folk",
            "singer-songwriter",
        ],
        high: &[
            "edm",
            "electro",
            "electronic",
            "electronica",
            "electropop",
            "house",
            "techno",
        ],
    },
];
/// Where every song is along these dimensions.
pub fn feels(songs: &[(&[(String, f32)], &Direction)]) -> Vec<[Option<f32>; FEELS.len()]> {
    let ways = FEELS.map(|poles| {
        let [low, high] = [poles.low, poles.high].map(|names| {
            Direction::mean(
                songs
                    .iter()
                    .filter(|(tags, _)| tags.iter().any(|(tag, _)| names.contains(&tag.as_str())))
                    .map(|(_, direction)| *direction),
            )
        });
        if low.is_empty() || high.is_empty() {
            Direction::default()
        } else {
            Direction::between(&low, &high)
        }
    });
    songs
        .iter()
        .map(|(_, direction)| {
            ways.each_ref().map(|way| {
                (!way.is_empty() && !direction.is_empty()).then(|| direction.similarity(way))
            })
        })
        .collect()
}

/// The dimensions besides sound.
#[derive(Clone, Copy, Debug)]
pub enum Axis {
    Released,
    Plays,
    Listeners,
    Listened,
}
const AXES: usize = 4;
/// How much a song moves away for being entirely different in one dimension.
/// The direction decides first; these tell apart what belongs together.
const AXIS_WEIGHTS: [f32; AXES] = [0.08, 0.04, 0.05, 0.04];

/// A point in the whole space.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spot {
    pub direction: Direction,
    /// Only for names; genres are part of the direction.
    pub sound: Sound,
    /// One unit apart is entirely different.
    axes: [Option<f32>; AXES],
}
impl Spot {
    pub fn new(
        direction: Direction,
        sound: Sound,
        year: Option<i32>,
        plays: Option<u64>,
        listeners: Option<u64>,
        listened: Option<i64>,
    ) -> Self {
        // A thousand times more listeners, 25 years or 4 years of listening.
        let known = |count: Option<u64>| count.map(|n| (n as f32 + 1.0).log10() / 3.0);
        let mut axes = [None; AXES];
        axes[Axis::Released as usize] = year.map(|year| year as f32 / 25.0);
        axes[Axis::Plays as usize] = known(plays);
        axes[Axis::Listeners as usize] = known(listeners);
        axes[Axis::Listened as usize] = listened.map(|at| (at / 86_400) as f32 / 1461.0);
        Self {
            direction,
            sound,
            axes,
        }
    }
    /// 1 at the same spot. Everything unknown counts as no difference.
    pub fn similarity(&self, other: &Self) -> f32 {
        let apart: f32 = self
            .axes
            .iter()
            .zip(&other.axes)
            .zip(AXIS_WEIGHTS)
            .map(|((a, b), weight)| match (a, b) {
                (Some(a), Some(b)) => (a - b).abs().min(1.0) * weight,
                _ => 0.0,
            })
            .sum();
        self.direction.similarity(&other.direction) - apart
    }
    /// The middle of several spots.
    pub fn mean<'a>(spots: impl IntoIterator<Item = &'a Self> + Clone) -> Self {
        let mut axes = [None; AXES];
        for (index, axis) in axes.iter_mut().enumerate() {
            let values = spots
                .clone()
                .into_iter()
                .filter_map(|spot| spot.axes[index]);
            let (count, sum) = values.fold((0_u32, 0.0), |(n, sum), value| (n + 1, sum + value));
            *axis = (count > 0).then_some(sum / count as f32);
        }
        Self {
            direction: Direction::mean(spots.clone().into_iter().map(|spot| &spot.direction)),
            sound: Sound::mean(spots.into_iter().map(|spot| &spot.sound)),
            axes,
        }
    }
}

/// The tags in use and how much each one tells songs apart.
#[derive(Clone, Debug, Default)]
pub struct Vocabulary {
    names: Vec<String>,
    index: HashMap<String, u16>,
    weights: Vec<f32>,
}
impl Vocabulary {
    pub fn new<'a>(songs: impl IntoIterator<Item = &'a [(String, f32)]>) -> Self {
        let mut counts: HashMap<&str, u32> = HashMap::new();
        let mut total = 0_u32;
        for tags in songs {
            total += 1;
            for (tag, _) in tags {
                *counts.entry(tag).or_default() += 1;
            }
        }
        let mut names: Vec<_> = counts.into_iter().collect();
        // The most common first, in case there are more than fit.
        names.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        names.truncate(usize::from(u16::MAX));
        let weights = names
            .iter()
            .map(|(name, count)| {
                let rarity = (1.0 + total as f32 / *count as f32).ln();
                rarity * if is_mood(name) { MOOD_WEIGHT } else { 1.0 }
            })
            .collect();
        let names: Vec<_> = names.into_iter().map(|(name, _)| name.to_owned()).collect();
        Self {
            index: names
                .iter()
                .enumerate()
                .map(|(i, name)| (name.clone(), i as u16))
                .collect(),
            names,
            weights,
        }
    }
    /// How much each tag of a song ties it to others with the same tag.
    pub fn weights<'a>(
        &'a self,
        tags: &'a [(String, f32)],
    ) -> impl Iterator<Item = (usize, f32)> + 'a {
        tags.iter().filter_map(|(tag, weight)| {
            let index = usize::from(*self.index.get(tag)?);
            Some((index, weight * self.weights[index]))
        })
    }
    pub fn names(&self) -> &[String] {
        &self.names
    }
    pub fn sound(&self, tags: &[(String, f32)]) -> Sound {
        Sound::unit(
            self.weights(tags)
                .map(|(tag, weight)| (tag as u16, weight))
                .collect(),
        )
    }
    /// The genre that says most about this sound, or else its mood.
    pub fn name(&self, sound: &Sound) -> Option<&str> {
        self.name_except(sound, &[])
    }
    fn name_except(&self, sound: &Sound, used: &[&str]) -> Option<&str> {
        let strongest = |moods: bool| {
            sound
                .0
                .iter()
                .filter(|(tag, _)| {
                    let name = self.names[usize::from(*tag)].as_str();
                    is_mood(name) == moods && !used.contains(&name)
                })
                .max_by(|a, b| a.1.total_cmp(&b.1))
        };
        let (tag, _) = strongest(false).or_else(|| strongest(true))?;
        Some(&self.names[usize::from(*tag)])
    }
}

pub type Point = [f32; 2];

/// More would not look different, but takes much longer to arrange.
const LANDMARKS: usize = 700;
const NEIGHBORS: usize = 4;

/// Places for all songs between -1 and 1, so that similar ones are close.
/// Places that are already known stay as they are.
pub fn arrange(spots: &[&Spot], known: &[Option<Point>]) -> Vec<Point> {
    let mut rng = SmallRng::seed_from_u64(7);
    let anchored = known.iter().filter(|at| at.is_some()).count();
    let mut anchors: Vec<(usize, Point)> = if anchored * 2 >= spots.len() && anchored > 0 {
        known
            .iter()
            .enumerate()
            .filter_map(|(i, at)| Some((i, (*at)?)))
            .collect()
    } else {
        let mut placed: Vec<_> = (0..spots.len())
            .filter(|&i| !spots[i].direction.is_empty())
            .collect();
        // An even selection keeps the result the same for the same songs.
        if placed.len() > LANDMARKS {
            let step = placed.len() as f32 / LANDMARKS as f32;
            placed = (0..LANDMARKS)
                .map(|i| placed[(i as f32 * step) as usize])
                .collect();
        }
        let points: Vec<_> = placed.iter().map(|&i| spots[i]).collect();
        placed
            .iter()
            .copied()
            .zip(spread(embed(&points, &mut rng)))
            .collect()
    };
    let mut places = vec![None; spots.len()];
    for (index, at) in &anchors {
        places[*index] = Some(*at);
    }
    if anchors.len() > 2 * LANDMARKS {
        let step = anchors.len() as f32 / (2 * LANDMARKS) as f32;
        anchors = (0..2 * LANDMARKS)
            .map(|i| anchors[(i as f32 * step) as usize])
            .collect();
    }
    spots
        .iter()
        .zip(places)
        .map(|(spot, place)| {
            place.unwrap_or_else(|| between_neighbors(spot, spots, &anchors, &mut rng))
        })
        .collect()
}

fn between_neighbors(
    spot: &Spot,
    spots: &[&Spot],
    anchors: &[(usize, Point)],
    rng: &mut SmallRng,
) -> Point {
    let mut near: Vec<(f32, Point)> = anchors
        .iter()
        .map(|(index, at)| (spot.similarity(spots[*index]), *at))
        .collect();
    let count = NEIGHBORS.min(near.len());
    if count < near.len() {
        near.select_nth_unstable_by(count, |a, b| b.0.total_cmp(&a.0));
    }
    near.truncate(count);
    let best = near.iter().map(|(s, _)| *s).fold(0.0, f32::max);
    if best <= 0.0 {
        // Nothing is known about it: somewhere at the rim.
        let angle = rng.random_range(0.0..std::f32::consts::TAU);
        return [angle.cos() * 0.98, angle.sin() * 0.98];
    }
    let (mut sum, mut at) = (0.0, [0.0, 0.0]);
    for (similarity, place) in near {
        // Far neighbors would pull songs into the empty space between groups.
        let weight = (similarity / best).powi(12);
        sum += weight;
        at[0] += place[0] * weight;
        at[1] += place[1] * weight;
    }
    let mut scatter = || (rng.random_range(-1.0..1.0_f32) + rng.random_range(-1.0..1.0)) * 0.025;
    [
        (at[0] / sum + scatter()).clamp(-1.0, 1.0),
        (at[1] / sum + scatter()).clamp(-1.0, 1.0),
    ]
}

/// t-SNE: neighbors in the whole space end up as neighbors on the map.
fn embed(spots: &[&Spot], rng: &mut SmallRng) -> Vec<Point> {
    let n = spots.len();
    if n < 3 {
        return (0..n).map(|i| [i as f32, 0.0]).collect();
    }
    let mut distances = vec![0.0_f32; n * n];
    for i in 0..n {
        for j in 0..i {
            let distance = (1.0 - spots[i].similarity(spots[j])).max(0.0);
            distances[i * n + j] = distance;
            distances[j * n + i] = distance;
        }
    }
    let wanted = (28.0_f32).min((n - 1) as f32 / 3.0).max(1.5).ln();
    let mut attraction = vec![0.0_f32; n * n];
    for i in 0..n {
        let row = &distances[i * n..(i + 1) * n];
        let (mut low, mut high, mut beta) = (0.0_f32, f32::INFINITY, 1.0_f32);
        for _ in 0..40 {
            let (mut sum, mut weighted) = (f32::MIN_POSITIVE, 0.0);
            for (j, d) in row.iter().enumerate() {
                if j != i {
                    let p = (-d * beta).exp();
                    sum += p;
                    weighted += d * p;
                }
            }
            let entropy = sum.ln() + beta * weighted / sum;
            if (entropy - wanted).abs() < 1e-3 {
                break;
            }
            if entropy > wanted {
                low = beta;
                beta = if high.is_finite() {
                    (low + high) / 2.0
                } else {
                    beta * 2.0
                };
            } else {
                high = beta;
                beta = (low + high) / 2.0;
            }
        }
        let mut sum = f32::MIN_POSITIVE;
        for (j, d) in row.iter().enumerate() {
            if j != i {
                attraction[i * n + j] = (-d * beta).exp();
                sum += attraction[i * n + j];
            }
        }
        for value in &mut attraction[i * n..(i + 1) * n] {
            *value /= sum;
        }
    }
    for i in 0..n {
        for j in 0..i {
            let mean = (attraction[i * n + j] + attraction[j * n + i]) / (2 * n) as f32;
            attraction[i * n + j] = mean.max(1e-12);
            attraction[j * n + i] = mean.max(1e-12);
        }
    }
    let mut at: Vec<Point> = (0..n)
        .map(|_| [rng.random_range(-1e-2..1e-2), rng.random_range(-1e-2..1e-2)])
        .collect();
    let mut speed = vec![[0.0_f32; 2]; n];
    let mut gain = vec![[1.0_f32; 2]; n];
    let mut closeness = vec![0.0_f32; n * n];
    let rate = (n as f32 / 12.0).max(50.0);
    const STEPS: usize = 450;
    for step in 0..STEPS {
        let early = step < 120;
        let pull = if early { 10.0 } else { 1.0 };
        let momentum = if early { 0.5 } else { 0.8 };
        let mut total = 0.0;
        for i in 0..n {
            for j in 0..i {
                let (x, y) = (at[i][0] - at[j][0], at[i][1] - at[j][1]);
                let close = 1.0 / (1.0 + x * x + y * y);
                closeness[i * n + j] = close;
                closeness[j * n + i] = close;
                total += 2.0 * close;
            }
        }
        for i in 0..n {
            let mut force = [0.0_f32; 2];
            for j in 0..n {
                if j != i {
                    let close = closeness[i * n + j];
                    let f = (pull * attraction[i * n + j] - close / total) * close * 4.0;
                    force[0] += f * (at[i][0] - at[j][0]);
                    force[1] += f * (at[i][1] - at[j][1]);
                }
            }
            for axis in 0..2 {
                let same = (force[axis] > 0.0) == (speed[i][axis] > 0.0);
                gain[i][axis] = if same {
                    gain[i][axis] * 0.8
                } else {
                    gain[i][axis] + 0.2
                }
                .max(0.01);
                speed[i][axis] = momentum * speed[i][axis] - rate * gain[i][axis] * force[axis];
            }
        }
        for (place, speed) in at.iter_mut().zip(&speed) {
            place[0] += speed[0];
            place[1] += speed[1];
        }
    }
    at
}

/// Fit the points into the square without letting outliers shrink the rest.
fn spread(mut points: Vec<Point>) -> Vec<Point> {
    for axis in 0..2 {
        let mut values: Vec<_> = points.iter().map(|p| p[axis]).collect();
        values.sort_unstable_by(f32::total_cmp);
        let at = |part: f32| {
            values
                .get(((values.len().max(1) - 1) as f32 * part) as usize)
                .copied()
                .unwrap_or_default()
        };
        let (low, high) = (at(0.01), at(0.99));
        let half = ((high - low) / 2.0).max(f32::MIN_POSITIVE);
        for point in &mut points {
            point[axis] = ((point[axis] - (low + high) / 2.0) / half * 0.95).clamp(-1.0, 1.0);
        }
    }
    points
}

/// A named region of the map.
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub name: String,
    pub at: Point,
}

const MAX_LABELS: usize = 18;
/// How far the songs reach that name a region.
const REGION: f32 = 0.09;

/// Names for the regions where songs gather, the largest first.
pub fn labels(words: &Vocabulary, songs: &[(&Sound, Point)]) -> Vec<Label> {
    let near =
        |a: &Point, b: &Point, x: f32, y: f32| (a[0] - b[0]).abs() < x && (a[1] - b[1]).abs() < y;
    let known: Vec<_> = songs
        .iter()
        .filter(|(sound, _)| !sound.is_empty())
        .collect();
    let least = (known.len() / 200).max(4);
    let mut centers: Vec<(usize, Point)> = known
        .iter()
        .step_by((known.len() / 600).max(1))
        .map(|(_, center)| {
            let (mut count, mut at) = (0_usize, [0.0, 0.0]);
            for (_, place) in known
                .iter()
                .filter(|(_, at)| near(center, at, REGION, REGION))
            {
                count += 1;
                at[0] += place[0];
                at[1] += place[1];
            }
            (count, [at[0] / count as f32, at[1] / count as f32])
        })
        .filter(|(count, _)| *count >= least)
        .collect();
    centers.sort_by_key(|center| std::cmp::Reverse(center.0));
    let mut chosen: Vec<Label> = Vec::new();
    for (_, at) in centers {
        if chosen.len() == MAX_LABELS {
            break;
        }
        if chosen.iter().any(|other| near(&other.at, &at, 0.3, 0.16)) {
            continue;
        }
        let here = Sound::mean(
            known
                .iter()
                .filter(|(_, place)| near(&at, place, REGION, REGION))
                .map(|(sound, _)| *sound),
        );
        let used: Vec<_> = chosen.iter().map(|label| label.name.as_str()).collect();
        if let Some(name) = words.name_except(&here, &used) {
            let name = name.to_owned();
            chosen.push(Label { name, at });
        }
    }
    chosen
}

#[cfg(test)]
mod tests {
    use super::super::links::{self, Ties};
    use super::*;

    fn tags(names: &[(&str, f32)]) -> Vec<(String, f32)> {
        names.iter().map(|(n, w)| ((*n).to_owned(), *w)).collect()
    }

    /// Songs that only their tags tie together.
    fn spots(songs: &[Vec<(String, f32)>]) -> (Vocabulary, Vec<Spot>) {
        let words = Vocabulary::new(songs.iter().map(Vec::as_slice));
        let mut ties = Ties::new(1.0, songs.len());
        for (tag, name) in words.names().iter().enumerate() {
            let tied: Vec<_> = (songs.iter().enumerate())
                .flat_map(|(song, tags)| words.weights(tags).map(move |tie| (song, tie)))
                .filter(|(_, tie)| tie.0 == tag)
                .map(|(song, tie)| (song, tie.1))
                .collect();
            ties.tie(name.clone(), &tied);
        }
        let spots = links::directions(songs.len(), vec![ties])
            .into_iter()
            .zip(songs)
            .map(|(direction, tags)| {
                Spot::new(direction, words.sound(tags), None, None, None, None)
            })
            .collect();
        (words, spots)
    }

    #[test]
    fn every_dimension_moves_songs_apart() {
        let songs = ["folk", "folk", "house", "house"].map(|name| tags(&[(name, 0.9)]));
        let (_, spots) = spots(&songs);
        let folk = &spots[0];
        let at = |year, plays, listeners, days: i64| {
            Spot::new(
                folk.direction.clone(),
                folk.sound.clone(),
                Some(year),
                Some(plays),
                Some(listeners),
                Some(days * 86_400),
            )
        };
        let here = at(2020, 1_000_000, 100_000, 19_000);
        assert!((here.similarity(&here) - 1.0).abs() < 1e-5);
        for other in [
            at(1980, 1_000_000, 100_000, 19_000),
            at(2020, 1_000, 100_000, 19_000),
            at(2020, 1_000_000, 50_000_000, 19_000),
            at(2020, 1_000_000, 100_000, 17_000),
        ] {
            assert!(here.similarity(&other) < 0.98);
        }
        assert!(here.similarity(&at(2021, 2_000_000, 90_000, 19_100)) > 0.98);
        let unknown = folk.clone();
        assert!((here.similarity(&unknown) - 1.0).abs() < 1e-5);
        let middle = Spot::mean([&at(2000, 1000, 1000, 0), &at(2020, 1000, 1000, 0), &unknown]);
        assert!(middle.similarity(&at(2010, 1000, 1000, 0)) > 0.99);
    }

    #[test]
    fn moods_are_sorted_for_the_search() {
        assert!(MOODS.is_sorted());
        assert!(is_mood("calm") && !is_mood("jazz"));
    }

    #[test]
    fn songs_with_the_same_genre_are_similar() {
        let songs = [
            tags(&[("folk", 0.9), ("calm", 0.8)]),
            tags(&[("folk", 0.8), ("indie folk", 0.6)]),
            tags(&[("house", 0.9), ("calm", 0.2)]),
            tags(&[]),
        ];
        let (words, spots) = spots(&songs);
        assert!((spots[0].similarity(&spots[0]) - 1.0).abs() < 1e-5);
        assert!(spots[0].similarity(&spots[1]) > spots[0].similarity(&spots[2]));
        assert_eq!(spots[0].similarity(&spots[3]), 0.0);
        assert_eq!(words.name(&spots[0].sound), Some("folk"));
        assert_eq!(
            words.name(&words.sound(&tags(&[("calm", 0.5)]))),
            Some("calm")
        );
        assert_eq!(words.name(&spots[3].sound), None);
        let mean = Spot::mean(&spots[..2]);
        assert!(mean.similarity(&spots[0]) > 0.7 && mean.similarity(&spots[1]) > 0.7);
        assert_eq!(words.name(&mean.sound), Some("folk"));
    }

    #[test]
    fn genres_gather_and_known_places_stay() {
        let genres = ["folk", "house", "jazz"];
        let songs: Vec<_> = (0..90)
            .map(|i| tags(&[(genres[i % 3], 0.9), ("calm", 0.1 * (i % 7) as f32)]))
            .collect();
        let (words, spots) = spots(&songs);
        let spots: Vec<_> = spots.iter().collect();
        let places = arrange(&spots, &vec![None; 90]);
        assert_eq!(places, arrange(&spots, &vec![None; 90]));
        assert!(places.iter().flatten().all(|v| (-1.0..=1.0).contains(v)));
        let distance =
            |a: usize, b: usize| (places[a][0] - places[b][0]).hypot(places[a][1] - places[b][1]);
        let mean = |same: bool| {
            let pairs: Vec<_> = (0..90)
                .flat_map(|a| (0..a).map(move |b| (a, b)))
                .filter(|(a, b)| (a % 3 == b % 3) == same)
                .map(|(a, b)| distance(a, b))
                .collect();
            pairs.iter().sum::<f32>() / pairs.len() as f32
        };
        assert!(
            mean(true) * 2.0 < mean(false),
            "{} {}",
            mean(true),
            mean(false)
        );
        let known: Vec<_> = places
            .iter()
            .enumerate()
            .map(|(i, at)| (i != 5).then_some(*at))
            .collect();
        let again = arrange(&spots, &known);
        assert_eq!(again[..5], places[..5]);
        assert!((again[5][0] - places[5][0]).hypot(again[5][1] - places[5][1]) < 0.4);
        let songs: Vec<_> = spots.iter().map(|spot| &spot.sound).zip(places).collect();
        let mut names: Vec<_> = labels(&words, &songs)
            .into_iter()
            .map(|label| label.name)
            .collect();
        names.sort();
        assert_eq!(names, ["folk", "house", "jazz"]);
    }

    #[test]
    fn few_or_unknown_songs_still_get_a_place() {
        let words = Vocabulary::new([]);
        assert!(words.sound(&tags(&[("folk", 1.0)])).is_empty());
        let silent = Spot::default();
        assert!(arrange(&[], &[]).is_empty());
        for count in 1..5 {
            let spots = vec![&silent; count];
            let places = arrange(&spots, &vec![None; count]);
            assert_eq!(places.len(), count);
            assert!(places.iter().flatten().all(|v| v.is_finite()));
        }
        assert!(labels(&words, &[]).is_empty());
    }
}
