//! Where every star goes, and how that looks from outside. The player says where
//! songs are on a plane, with similar ones next to each other. They only move
//! over to the nearest arm of a spiral, so neighbors stay neighbors.
use std::f64::consts::TAU;

use super::dots::Point;

/// How far the arms wind around the middle.
const WINDING: f64 = 7.0;
const ARMS: f64 = 2.0;
/// How strongly the stars move to the middle of an arm, twice. From 1 on they
/// would pass each other.
const GATHER: f64 = 0.7;
/// The part of all songs that fills a ring on either side of a song.
const RING: f64 = 0.08;

#[derive(Debug)]
pub struct Star {
    pub spot: Spot,
    pub heard: bool,
    pub fits: bool,
}

/// The way around and the way out for places on the plane, both from 0 to 1.
/// They fill the galaxy evenly, whatever shape the songs have on the plane.
pub fn unroll(places: impl Iterator<Item = [i32; 2]>) -> Vec<Point> {
    let places: Vec<Point> = places.map(|[x, y]| (f64::from(x), f64::from(y))).collect();
    let mut order: Vec<usize> = (0..places.len()).collect();
    let far = |index: usize| places[index].0.hypot(places[index].1);
    order.sort_by(|a, b| far(*a).total_cmp(&far(*b)));
    let turns: Vec<f64> = order
        .iter()
        .map(|i| places[*i].1.atan2(places[*i].0))
        .collect();
    // Each one gets its turn among those that are about as far out.
    let wide = (places.len() as f64 * RING).ceil() as usize;
    let mut sorted = turns.clone();
    sorted.sort_by(f64::total_cmp);
    let turns: Vec<usize> = turns
        .iter()
        .map(|turn| sorted.partition_point(|other| other < turn))
        .collect();
    let mut ring = Ring::new(turns.len());
    let (mut first, mut end) = (0, 0);
    let mut unrolled = vec![(0.0, 0.0); places.len()];
    for (rank, index) in order.into_iter().enumerate() {
        while end < (rank + wide).min(turns.len()) {
            ring.change(turns[end], 1);
            end += 1;
        }
        while first < rank.saturating_sub(wide) {
            ring.change(turns[first], -1);
            first += 1;
        }
        unrolled[index] = (
            f64::from(ring.before(turns[rank])) / (end - first) as f64,
            rank as f64 / places.len() as f64,
        );
    }
    unrolled
}

/// Counts what is before a place without looking at all of it (a Fenwick tree).
/// Large libraries would take too long otherwise.
struct Ring(Vec<i32>);

impl Ring {
    fn new(places: usize) -> Self {
        Self(vec![0; places + 1])
    }

    fn change(&mut self, place: usize, by: i32) {
        let mut at = place + 1;
        while let Some(count) = self.0.get_mut(at) {
            *count += by;
            at += at & at.wrapping_neg();
        }
    }

    fn before(&self, place: usize) -> i32 {
        let (mut at, mut count) = (place, 0);
        while at > 0 {
            count += self.0[at];
            at &= at - 1;
        }
        count
    }
}

/// A place on the spiral, which turns as a whole.
#[derive(Debug, Clone, Copy)]
pub struct Spot {
    at: Point,
    above: f64,
}

impl Spot {
    /// `around` and `out` are from 0 to 1, and `above` from -1 to 1. With a
    /// section, which is one of so many, the way around goes through only that.
    pub fn new((around, out): Point, above: f64, section: Option<(usize, usize)>) -> Self {
        let around = section.map_or(around, |(index, count)| {
            (index as f64 + around) / count as f64
        });
        // More songs are in the middle.
        let far = 0.03 + 0.94 * out.powf(0.7);
        // What is between the arms moves to them. The middle is round.
        let gather = GATHER * (1.0 - (-(far / 0.2).powi(2)).exp());
        let mut turn = around * TAU;
        for _ in 0..2 {
            turn -= gather * ((turn - far * WINDING) * ARMS).sin() / ARMS;
        }
        let (sin, cos) = turn.sin_cos();
        // Thick in the middle and thin at the rim.
        let thick = 0.04 + 0.24 * (-(far / 0.24).powi(2)).exp();
        Self {
            at: (far * cos, far * sin),
            above: above * thick,
        }
    }

    /// How far from the middle it is. The rim is at 1.
    pub fn far(self) -> f64 {
        self.at.0.hypot(self.at.1)
    }

    /// On the way here from the dark around the galaxy, with this part of the
    /// way left. It winds in, like dust that falls together.
    pub fn coming(self, left: f64) -> Self {
        if left == 0.0 {
            return self;
        }
        let (sin, cos) = (left * (2.6 - self.far())).sin_cos();
        let (x, y) = self.at;
        let size = 1.0 + left * 1.5;
        Self {
            at: ((x * cos - y * sin) * size, (x * sin + y * cos) * size),
            above: self.above * (1.0 + left * 6.0),
        }
    }

    /// Outside the galaxy in the direction of these places, for their name.
    pub fn outside(spots: impl Iterator<Item = Self>) -> Self {
        let (x, y) = spots.fold((0.0, 0.0), |(x, y), spot| (x + spot.at.0, y + spot.at.1));
        let far = x.hypot(y).max(f64::MIN_POSITIVE);
        Self {
            at: (x / far * 1.05, y / far * 1.05),
            above: 0.0,
        }
    }

    /// The place on the screen from -1 to 1, and how near it is from 0 to 1.
    pub fn seen(self, camera: &Camera) -> (Point, f64) {
        let ((sin, cos), (x, y)) = (camera.turn, self.at);
        // The arms trail behind.
        let (x, y) = (x * cos + y * sin, y * cos - x * sin);
        let (sin, cos) = camera.tilt;
        let (y, z) = (y * sin + self.above * cos, self.above * sin - y * cos);
        let size = 3.0 / (3.0 - z);
        let at = (x * size * 0.96, y * size * 1.15 + 0.12);
        (at, f64::midpoint(z, 1.0))
    }
}

/// Where the spiral is seen from. These are sines and cosines.
pub struct Camera {
    turn: Point,
    tilt: Point,
}

impl Camera {
    pub fn new(angle: f64) -> Self {
        Self {
            turn: angle.sin_cos(),
            // Once around, it is seen more from above and more from the side.
            tilt: (0.62 + 0.2 * angle.sin()).sin_cos(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyone_gets_the_turn_among_those_as_far_out() {
        let plane: Vec<[i32; 2]> = (0..300).map(|i| [i * 37 % 41 - 20, i * 53 % 43]).collect();
        let far = |i: usize| f64::from(plane[i][0]).hypot(plane[i][1].into());
        let turn = |i: usize| f64::from(plane[i][1]).atan2(plane[i][0].into());
        let mut order: Vec<usize> = (0..300).collect();
        order.sort_by(|a, b| far(*a).total_cmp(&far(*b)));
        let unrolled = unroll(plane.iter().copied());
        for (rank, index) in order.iter().enumerate() {
            let ring = &order[rank.saturating_sub(24)..(rank + 24).min(300)];
            let before = ring.iter().filter(|i| turn(**i) < turn(*index)).count();
            assert_eq!(unrolled[*index].0, before as f64 / ring.len() as f64);
        }
        assert_eq!(unroll(std::iter::empty()).len(), 0);
    }

    #[test]
    fn neighbors_on_the_plane_stay_neighbors() {
        let plane: Vec<[i32; 2]> = (0..2500)
            .map(|i| [i % 50 * 40 - 980, i / 50 * 40 - 980])
            .collect();
        let camera = Camera::new(0.0);
        let seen: Vec<Point> = unroll(plane.iter().copied())
            .into_iter()
            .map(|at| Spot::new(at, 0.0, None).seen(&camera).0)
            .collect();
        let far = |a: usize, b: usize| (seen[a].0 - seen[b].0).hypot(seen[a].1 - seen[b].1);
        let mean = |step: usize| {
            let all = (0..2500 - step).filter(|i| i % 50 < 50 - step % 50);
            let all: Vec<f64> = all.map(|i| far(i, i + step)).collect();
            all.iter().sum::<f64>() / all.len() as f64
        };
        // Next to each other, and far away.
        let (right, below, away) = (mean(1), mean(50), mean(25));
        assert!(
            right * 5.0 < away && below * 5.0 < away,
            "{right} {below} {away}"
        );
    }
}
