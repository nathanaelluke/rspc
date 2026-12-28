//! t-SNE, which arranges points on a plane so that close neighbors stay close.
//! This is the exact algorithm from "Visualizing Data using t-SNE" (van der
//! Maaten and Hinton, 2008), whose names are used here. It compares all pairs,
//! which is fast enough for the few hundred songs that it is used for.
use rand::{Rng, rngs::SmallRng};

/// The number of neighbors that each point is placed by. The usual range is 5 to
/// 50. Few points need fewer, or they all count as neighbors.
const PERPLEXITY: f32 = 28.0;
const MIN_PERPLEXITY: f32 = 1.5;
const POINTS_PER_NEIGHBOR: f32 = 3.0;
/// Steps of the search for the right bandwidth, and the error to stop at.
const BANDWIDTH_STEPS: usize = 40;
const ENTROPY_TOLERANCE: f32 = 1e-3;
/// The smallest affinity, so that no two points are entirely unrelated.
const MIN_AFFINITY: f32 = 1e-12;

const ITERATIONS: usize = 450;
/// At first, neighbors attract each other more and points move slower. This forms
/// the clusters before they are arranged.
const EARLY_ITERATIONS: usize = 120;
const EARLY_EXAGGERATION: f32 = 10.0;
const EARLY_MOMENTUM: f32 = 0.5;
const MOMENTUM: f32 = 0.8;
/// The learning rate grows with the number of points, since each one then has a
/// smaller part of the total affinity.
const POINTS_PER_RATE: f32 = 12.0;
const MIN_RATE: f32 = 50.0;
/// Each point starts at a random place at most this far from the center.
const START_RADIUS: f32 = 1e-2;
/// Speed up while a point keeps its direction and slow down when it turns.
const GAIN_STEP: f32 = 0.2;
const GAIN_DECAY: f32 = 0.8;
const MIN_GAIN: f32 = 0.01;

type Point = [f32; 2];

/// A symmetric matrix with a row of `n` values for every point.
struct Matrix {
    n: usize,
    values: Vec<f32>,
}
impl Matrix {
    fn new(n: usize) -> Self {
        let values = vec![0.0; n * n];
        Self { n, values }
    }
    fn row(&self, i: usize) -> &[f32] {
        &self.values[i * self.n..(i + 1) * self.n]
    }
    fn set_pair(&mut self, i: usize, j: usize, value: f32) {
        self.values[i * self.n + j] = value;
        self.values[j * self.n + i] = value;
    }
}

/// Place `n` points by their distances. The scale of the result is arbitrary.
pub fn embed(n: usize, distance: impl Fn(usize, usize) -> f32, rng: &mut SmallRng) -> Vec<Point> {
    if n < 3 {
        return (0..n).map(|i| [i as f32, 0.0]).collect();
    }
    let mut distances = Matrix::new(n);
    for i in 0..n {
        for j in 0..i {
            distances.set_pair(i, j, distance(i, j));
        }
    }
    let affinities = affinities(&distances);
    let mut layout = Layout::new(n, rng);
    let mut closeness = Matrix::new(n);
    for step in 0..ITERATIONS {
        let (exaggeration, momentum) = if step < EARLY_ITERATIONS {
            (EARLY_EXAGGERATION, EARLY_MOMENTUM)
        } else {
            (1.0, MOMENTUM)
        };
        layout.step(&affinities, &mut closeness, exaggeration, momentum);
    }
    layout.at
}

/// How much every two points belong together. All values add up to 1.
fn affinities(distances: &Matrix) -> Matrix {
    let n = distances.n;
    let perplexity = PERPLEXITY
        .min((n - 1) as f32 / POINTS_PER_NEIGHBOR)
        .max(MIN_PERPLEXITY);
    let mut one_sided = Matrix::new(n);
    for i in 0..n {
        let row = distances.row(i);
        let bandwidth = bandwidth(i, row, perplexity.ln());
        let affinities = &mut one_sided.values[i * n..(i + 1) * n];
        let mut sum = f32::MIN_POSITIVE;
        for (j, distance) in row.iter().enumerate() {
            if j != i {
                affinities[j] = (-distance * bandwidth).exp();
                sum += affinities[j];
            }
        }
        for value in affinities {
            *value /= sum;
        }
    }
    let scale = (2 * n) as f32;
    for i in 0..n {
        one_sided.values[i * n + i] = 0.0;
        for j in 0..i {
            let sum = one_sided.values[i * n + j] + one_sided.values[j * n + i];
            one_sided.set_pair(i, j, (sum / scale).max(MIN_AFFINITY));
        }
    }
    one_sided
}

/// Find how fast the affinity to point `i` has to fall with the distance for it
/// to have the wanted number of neighbors, given as an entropy. This makes dense
/// and sparse regions comparable.
fn bandwidth(i: usize, distances: &[f32], wanted: f32) -> f32 {
    let (mut low, mut high, mut beta) = (0.0_f32, f32::INFINITY, 1.0_f32);
    for _ in 0..BANDWIDTH_STEPS {
        let (mut sum, mut weighted) = (f32::MIN_POSITIVE, 0.0);
        for (j, distance) in distances.iter().enumerate() {
            if j != i {
                let affinity = (-distance * beta).exp();
                sum += affinity;
                weighted += distance * affinity;
            }
        }
        let entropy = sum.ln() + beta * weighted / sum;
        if (entropy - wanted).abs() < ENTROPY_TOLERANCE {
            break;
        }
        if entropy > wanted {
            low = beta;
        } else {
            high = beta;
        }
        let next = if high.is_finite() {
            (low + high) / 2.0
        } else {
            beta * 2.0
        };
        if !next.is_finite() {
            break;
        }
        beta = next;
    }
    beta
}

/// The points while they are moved by gradient descent.
struct Layout {
    at: Vec<Point>,
    velocity: Vec<Point>,
    gain: Vec<Point>,
    rate: f32,
}
impl Layout {
    fn new(n: usize, rng: &mut SmallRng) -> Self {
        let mut start = || rng.random_range(-START_RADIUS..START_RADIUS);
        Self {
            at: (0..n).map(|_| [start(), start()]).collect(),
            velocity: vec![[0.0; 2]; n],
            gain: vec![[1.0; 2]; n],
            rate: (n as f32 / POINTS_PER_RATE).max(MIN_RATE),
        }
    }

    fn step(
        &mut self,
        affinities: &Matrix,
        closeness: &mut Matrix,
        exaggeration: f32,
        momentum: f32,
    ) {
        let total = self.measure(closeness);
        for i in 0..self.at.len() {
            let force = self.force(i, affinities.row(i), closeness.row(i), exaggeration, total);
            for axis in 0..2 {
                let velocity = &mut self.velocity[i][axis];
                let gain = &mut self.gain[i][axis];
                // The force points uphill, so equal signs mean a change of direction.
                let turns = (force[axis] > 0.0) == (*velocity > 0.0);
                *gain = if turns {
                    *gain * GAIN_DECAY
                } else {
                    *gain + GAIN_STEP
                }
                .max(MIN_GAIN);
                *velocity = momentum * *velocity - self.rate * *gain * force[axis];
            }
        }
        for (at, velocity) in self.at.iter_mut().zip(&self.velocity) {
            at[0] += velocity[0];
            at[1] += velocity[1];
        }
    }

    /// Compute how close every two points are, between 0 and 1, and the total.
    fn measure(&self, closeness: &mut Matrix) -> f32 {
        let mut total = 0.0;
        for (i, a) in self.at.iter().enumerate() {
            for (j, b) in self.at[..i].iter().enumerate() {
                let (x, y) = (a[0] - b[0], a[1] - b[1]);
                let close = 1.0 / (1.0 + x * x + y * y);
                closeness.set_pair(i, j, close);
                total += 2.0 * close;
            }
        }
        total
    }

    /// The gradient for one point: neighbors attract it and all others repel it.
    fn force(
        &self,
        i: usize,
        affinities: &[f32],
        closeness: &[f32],
        exaggeration: f32,
        total: f32,
    ) -> Point {
        let mut force = [0.0_f32; 2];
        for (j, at) in self.at.iter().enumerate() {
            if j != i {
                let close = closeness[j];
                let f = (exaggeration * affinities[j] - close / total) * close * 4.0;
                force[0] += f * (self.at[i][0] - at[0]);
                force[1] += f * (self.at[i][1] - at[1]);
            }
        }
        force
    }
}
