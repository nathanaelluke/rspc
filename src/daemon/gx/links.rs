//! Computes song directions from shared genres, artists, playlists and Spotify
//! recommendations. Songs with many common links point the same way, even
//! without a direct link.
use rand::{Rng, SeedableRng, rngs::SmallRng};

/// More dimensions did not improve the results.
pub const DIMENSIONS: usize = 128;
/// Propagation rounds. Two rounds also bring songs together that are only
/// linked through a third one.
const ROUNDS: usize = 2;
const SIMD_LANES: usize = 8;
const MAX_THREADS: usize = 4;
/// Below this, starting another thread costs more than it saves.
const MIN_SONGS_PER_THREAD: usize = 1000;

type Row = [f32; DIMENSIONS];

/// A unit vector relative to the average of all songs. Empty for songs without
/// links.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Direction(Option<std::sync::Arc<Row>>);
impl Direction {
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }
    /// Cosine similarity.
    #[inline]
    pub fn similarity(&self, other: &Self) -> f32 {
        let (Some(a), Some(b)) = (&self.0, &other.0) else {
            return 0.0;
        };
        let (a, b) = (a.as_chunks::<SIMD_LANES>().0, b.as_chunks::<SIMD_LANES>().0);
        let mut lanes = [0.0_f32; SIMD_LANES];
        for (a, b) in a.iter().zip(b) {
            for ((sum, a), b) in lanes.iter_mut().zip(a).zip(b) {
                *sum += a * b;
            }
        }
        lanes.iter().sum()
    }
    pub fn mean<'a>(directions: impl IntoIterator<Item = &'a Self>) -> Self {
        Self::unit(&Self::sum(directions))
    }
    fn sum<'a>(directions: impl IntoIterator<Item = &'a Self>) -> Row {
        let mut sum = [0.0; DIMENSIONS];
        for direction in directions {
            if let Some(row) = &direction.0 {
                add(&mut sum, row.as_slice(), 1.0);
            }
        }
        sum
    }
    /// Length of the sum of these vectors. Dividing summed similarities by it gives the
    /// similarity to their mean.
    pub fn length<'a>(directions: impl IntoIterator<Item = &'a Self>) -> f32 {
        length(&Self::sum(directions))
    }
    fn unit(row: &Row) -> Self {
        let mut row = *row;
        if normalize(&mut row) {
            Self(Some(row.into()))
        } else {
            Self::default()
        }
    }
}

fn add(sum: &mut Row, row: &[f32], weight: f32) {
    for (sum, value) in sum.iter_mut().zip(row) {
        *sum += value * weight;
    }
}
fn length(row: &Row) -> f32 {
    row.iter().map(|v| v * v).sum::<f32>().sqrt()
}
/// Scale to unit length. Returns false for a zero vector.
fn normalize(row: &mut Row) -> bool {
    let length = length(row);
    if length < 1e-6 {
        return false;
    }
    for value in row {
        *value /= length;
    }
    true
}

/// All links of one type.
pub struct LinkSet {
    /// Weight compared to the other types.
    weight: f32,
    names: Vec<String>,
    /// For every song, its links and their strengths.
    songs: Vec<Vec<(usize, f32)>>,
}
impl LinkSet {
    pub fn new(weight: f32, songs: usize) -> Self {
        Self {
            weight,
            names: Vec::new(),
            songs: vec![Vec::new(); songs],
        }
    }
    /// Link these songs. The name seeds the random row, so it must be stable.
    pub fn link(&mut self, name: String, members: &[(usize, f32)]) {
        // A single song has nothing to link to.
        if members.len() < 2 {
            return;
        }
        for (song, strength) in members {
            self.songs[*song].push((self.names.len(), *strength));
        }
        self.names.push(name);
    }
    /// Normalize, so that songs with many links do not count more.
    fn normalize_members(&mut self) {
        for ties in &mut self.songs {
            let length = ties.iter().map(|(_, w)| w * w).sum::<f32>().sqrt();
            for (_, weight) in ties {
                *weight *= self.weight / length.max(1e-6);
            }
        }
    }
}

/// Long lists describe their songs less precisely, so they count less.
pub fn rarity(songs: usize, members: usize) -> f32 {
    (1.0 + songs as f32 / members.max(1) as f32).ln()
}

/// A random row derived from the name (FNV-1a).
fn random(name: &str) -> Row {
    let seed = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    let mut rng = SmallRng::seed_from_u64(seed);
    let size = (DIMENSIONS as f32).sqrt().recip();
    std::array::from_fn(|_| if rng.random::<bool>() { size } else { -size })
}

/// Random projection of the link matrix. Every song is the sum of the rows of
/// its links, and every round replaces those rows with the mean of their songs.
pub fn directions(songs: usize, mut kinds: Vec<LinkSet>) -> Vec<Direction> {
    let mut rows: Vec<Vec<Row>> = Vec::new();
    for kind in &mut kinds {
        kind.normalize_members();
        rows.push(kind.names.iter().map(|name| random(name)).collect());
    }
    let mut total = vec![[0.0; DIMENSIONS]; songs];
    // Rows are independent, so the number of threads does not change the
    // result.
    let part = songs
        .div_ceil(std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS)))
        .max(MIN_SONGS_PER_THREAD);
    for step in 0..ROUNDS {
        let mut places = vec![[0.0; DIMENSIONS]; songs];
        std::thread::scope(|scope| {
            for (index, places) in places.chunks_mut(part).enumerate() {
                let (kinds, rows) = (&kinds, &rows);
                scope.spawn(move || {
                    for (kind, rows) in kinds.iter().zip(rows) {
                        for (place, ties) in places.iter_mut().zip(&kind.songs[index * part..]) {
                            for (tie, weight) in ties {
                                add(place, &rows[*tie], *weight);
                            }
                        }
                    }
                });
            }
        });
        center(&mut places, &kinds);
        for (total, place) in total.iter_mut().zip(&places) {
            add(total, place, 1.0);
        }
        if step + 1 == ROUNDS {
            break;
        }
        std::thread::scope(|scope| {
            for (kind, rows) in kinds.iter().zip(&mut rows) {
                let places = &places;
                scope.spawn(move || {
                    rows.fill([0.0; DIMENSIONS]);
                    for (place, ties) in places.iter().zip(&kind.songs) {
                        for (tie, weight) in ties {
                            add(&mut rows[*tie], place, *weight);
                        }
                    }
                    for row in rows {
                        normalize(row);
                    }
                });
            }
        });
    }
    total.iter().map(Direction::unit).collect()
}

/// Subtract the average, which carries no information about a single song.
fn center(places: &mut [Row], kinds: &[LinkSet]) {
    let tied = |song: usize| kinds.iter().any(|kind| !kind.songs[song].is_empty());
    let mut mean = [0.0; DIMENSIONS];
    let mut count = 0.0;
    for (_, place) in places.iter().enumerate().filter(|(song, _)| tied(*song)) {
        add(&mut mean, place, 1.0);
        count += 1.0;
    }
    for (song, place) in places.iter_mut().enumerate() {
        if tied(song) {
            add(place, &mean, -1.0 / count);
            if !normalize(place) {
                *place = [0.0; DIMENSIONS];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn members(songs: impl IntoIterator<Item = usize>) -> Vec<(usize, f32)> {
        songs.into_iter().map(|song| (song, 1.0)).collect()
    }

    #[test]
    fn songs_with_common_ties_point_the_same_way() {
        let mut genres = LinkSet::new(1.0, 41);
        let mut lists = LinkSet::new(1.0, 41);
        for genre in 0..4 {
            genres.link(
                format!("genre {genre}"),
                &members((0..40).filter(|song| song % 4 == genre && *song != 8)),
            );
        }
        // Song 8 has no genre, but it is in lists with songs that have one.
        lists.link("list a".into(), &members([0, 4, 8]));
        lists.link("list b".into(), &members([8, 12, 16]));
        lists.link("alone".into(), &members([40]));
        let places = directions(41, vec![genres, lists]);
        let near = |a: usize, b: usize| places[a].similarity(&places[b]);
        assert!((near(3, 3) - 1.0).abs() < 1e-4);
        assert!(near(3, 7) > 0.9);
        assert!(near(3, 6) < 0.2);
        assert!(near(8, 0) > 0.5);
        // Not in any list with it, only one step further.
        assert!(near(8, 20) > near(8, 21) + 0.4);
        assert!(places[40].is_empty());
        assert_eq!(near(40, 0), 0.0);
        let middle = Direction::mean([&places[3], &places[7]]);
        assert!(middle.similarity(&places[3]) > 0.95);
    }

    #[test]
    fn tiny_libraries_do_not_break() {
        assert!(directions(0, vec![LinkSet::new(1.0, 0)]).is_empty());
        let mut ties = LinkSet::new(1.0, 2);
        ties.link("both".into(), &members([0, 1]));
        // Nothing tells them apart, so there are no directions.
        assert!(directions(2, vec![ties]).iter().all(Direction::is_empty));
        assert!(Direction::mean([]).is_empty());
    }
}
