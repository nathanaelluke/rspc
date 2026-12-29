//! The shape of the galaxy. The player places songs on a plane, with similar ones
//! next to each other. This module bends the plane into a spiral with two arms
//! and projects it onto the screen. Neighbors stay neighbors.
use std::f64::consts::TAU;

use super::dots::Point;

const ARMS: f64 = 2.0;
/// Radians that an arm turns on its way from the center to the rim.
const ARM_LENGTH: f64 = 7.0;
/// How strongly stars are pulled towards the center line of the nearest arm. This
/// is applied twice. At 1 or more, stars would pass each other.
const ARM_PULL: f64 = 0.7;
/// The angle of a star depends on its rank among the stars that are about as far
/// from the center: this share of all stars on either side.
const NEIGHBOR_SHARE: f64 = 0.08;
/// Distance of the camera from the center, which is 1 from the rim.
const CAMERA_DISTANCE: f64 = 3.0;
/// Inner core and outer rim radii of the spiral disk.
const CORE_RADIUS: f64 = 0.03;
const DISK_SPAN: f64 = 0.94;
const RADIAL_EXPONENT: f64 = 0.7;
/// Radius where the spiral arm pull reaches full strength.
const ARM_CORE_FALLOFF: f64 = 0.2;
/// Disk thickness at the rim and the extra bulge at the core.
const RIM_THICKNESS: f64 = 0.04;
const CORE_BULGE: f64 = 0.24;
const BULGE_FALLOFF: f64 = 0.24;
/// Radius for region labels placed just outside the rim.
const LABEL_RADIUS: f64 = 1.05;
/// Perspective screen scaling and vertical framing offset.
const SCREEN_SCALE_X: f64 = 0.96;
const SCREEN_SCALE_Y: f64 = 1.15;
const SCREEN_OFFSET_Y: f64 = 0.12;
/// Camera tilt baseline and slow oscillation amplitude (radians).
const CAMERA_TILT_BASE: f64 = 0.62;
const CAMERA_TILT_SWAY: f64 = 0.2;

#[derive(Debug)]
pub struct Star {
    pub position: GalaxyPosition,
    pub heard: bool,
    pub matches: bool,
}

/// Turn points on the plane into an angle and a distance from the center, both
/// from 0 to 1. The result fills the galaxy evenly, whatever shape the songs form
/// on the plane.
pub fn to_polar(points: impl Iterator<Item = (i32, i32)>) -> Vec<Point> {
    let points: Vec<Point> = points.map(|(x, y)| (x.into(), y.into())).collect();
    if points.is_empty() {
        return Vec::new();
    }
    if points.len() == 1 {
        return vec![(0.0, 0.0)];
    }
    let mut order: Vec<usize> = (0..points.len()).collect();
    let distance = |index: usize| points[index].0.hypot(points[index].1);
    order.sort_by(|a, b| distance(*a).total_cmp(&distance(*b)));
    let angles: Vec<f64> = order
        .iter()
        .map(|i| points[*i].1.atan2(points[*i].0))
        .collect();
    let mut sorted = angles.clone();
    sorted.sort_by(f64::total_cmp);
    let angle_ranks: Vec<usize> = angles
        .iter()
        .map(|angle| sorted.partition_point(|other| other < angle))
        .collect();
    // Move a window over the stars from the center outwards.
    let neighbors = (points.len() as f64 * NEIGHBOR_SHARE).ceil() as usize;
    let mut window = Counts::new(points.len());
    let (mut start, mut end) = (0, 0);
    let mut polar = vec![(0.0, 0.0); points.len()];
    for (rank, index) in order.into_iter().enumerate() {
        while end < (rank + neighbors).min(points.len()) {
            window.add(angle_ranks[end], 1);
            end += 1;
        }
        while start < rank.saturating_sub(neighbors) {
            window.add(angle_ranks[start], -1);
            start += 1;
        }
        polar[index] = (
            f64::from(window.count_below(angle_ranks[rank])) / (end - start) as f64,
            rank as f64 / points.len() as f64,
        );
    }
    polar
}

/// Counts values below a limit without looking at all of them (a Fenwick tree).
/// Large libraries would take too long otherwise.
struct Counts(Vec<i32>);

impl Counts {
    fn new(values: usize) -> Self {
        Self(vec![0; values + 1])
    }

    fn add(&mut self, value: usize, count: i32) {
        let mut at = value + 1;
        while let Some(sum) = self.0.get_mut(at) {
            *sum += count;
            at += at.isolate_lowest_one();
        }
    }

    fn count_below(&self, limit: usize) -> i32 {
        let (mut at, mut count) = (limit, 0);
        while at > 0 {
            count += self.0[at];
            at &= at - 1;
        }
        count
    }
}

/// One of the equal sections that the galaxy is divided into.
#[derive(Debug, Clone, Copy)]
pub struct Section {
    pub index: usize,
    pub count: usize,
}

/// A position in the galaxy. The radius of the galaxy is 1.
#[derive(Debug, Clone, Copy)]
pub struct GalaxyPosition {
    /// On the disk, seen from above.
    on_disk: Point,
    height: f64,
}

impl GalaxyPosition {
    /// `angle` and `distance` are from 0 to 1, and `height` from -1 to 1. With a
    /// section, the angle covers only that section.
    pub fn new((angle, distance): Point, height: f64, section: Option<Section>) -> Self {
        let angle = section.map_or(angle, |section| {
            (section.index as f64 + angle) / section.count as f64
        });
        // The exponent puts more songs near the center.
        let radius = CORE_RADIUS + DISK_SPAN * distance.powf(RADIAL_EXPONENT);
        // Pull the stars between the arms towards them, but keep the center round.
        let pull = ARM_PULL * (1.0 - (-(radius / ARM_CORE_FALLOFF).powi(2)).exp());
        let mut angle = angle * TAU;
        for _ in 0..2 {
            angle -= pull * ((angle - radius * ARM_LENGTH) * ARMS).sin() / ARMS;
        }
        let (sin, cos) = angle.sin_cos();
        // Thick in the center and thin at the rim.
        let thickness = RIM_THICKNESS + CORE_BULGE * (-(radius / BULGE_FALLOFF).powi(2)).exp();
        Self {
            on_disk: (radius * cos, radius * sin),
            height: height * thickness,
        }
    }

    pub fn radius(self) -> f64 {
        self.on_disk.0.hypot(self.on_disk.1)
    }

    /// The position during the loading animation, in which the stars spiral in
    /// from outside. `remaining` goes from 1 to 0.
    pub fn while_loading(self, remaining: f64) -> Self {
        if remaining == 0.0 {
            return self;
        }
        let (sin, cos) = (remaining * (2.6 - self.radius())).sin_cos();
        let (x, y) = self.on_disk;
        let scale = 1.0 + remaining * 1.5;
        Self {
            on_disk: ((x * cos - y * sin) * scale, (x * sin + y * cos) * scale),
            height: self.height * (1.0 + remaining * 6.0),
        }
    }

    /// A position just outside the rim, in the average direction of these ones.
    pub fn outside(positions: impl Iterator<Item = Self>) -> Self {
        let (x, y) = positions.fold((0.0, 0.0), |(x, y), position| {
            (x + position.on_disk.0, y + position.on_disk.1)
        });
        let length = x.hypot(y).max(f64::MIN_POSITIVE);
        Self {
            on_disk: (x / length * LABEL_RADIUS, y / length * LABEL_RADIUS),
            height: 0.0,
        }
    }

    /// Project the position onto the screen.
    pub fn project(self, camera: &Camera) -> Projection {
        let ((sin, cos), (x, y)) = (camera.rotation, self.on_disk);
        // The arms trail behind the rotation.
        let (x, y) = (x * cos + y * sin, y * cos - x * sin);
        let (sin, cos) = camera.tilt;
        let (y, depth) = (y * sin + self.height * cos, self.height * sin - y * cos);
        let scale = CAMERA_DISTANCE / (CAMERA_DISTANCE - depth);
        Projection {
            at: (
                x * scale * SCREEN_SCALE_X,
                y * scale * SCREEN_SCALE_Y + SCREEN_OFFSET_Y,
            ),
            nearness: f64::midpoint(depth, 1.0),
        }
    }
}

/// Where a star is on the screen.
#[derive(Debug, Clone, Copy)]
pub struct Projection {
    /// From -1 to 1 in both directions.
    pub at: Point,
    /// From 0 at the back to 1 at the front.
    pub nearness: f64,
}

/// The direction the galaxy is seen from, as sines and cosines.
pub struct Camera {
    rotation: Point,
    tilt: Point,
}

impl Camera {
    pub fn new(angle: f64) -> Self {
        Self {
            rotation: angle.sin_cos(),
            // The tilt changes slowly between a view from above and one from the
            // side, once per rotation.
            tilt: (CAMERA_TILT_BASE + CAMERA_TILT_SWAY * angle.sin()).sin_cos(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn angles_are_ranked_among_stars_at_the_same_distance() {
        let plane: Vec<(i32, i32)> = (0..300).map(|i| (i * 37 % 41 - 20, i * 53 % 43)).collect();
        let distance = |i: usize| f64::from(plane[i].0).hypot(plane[i].1.into());
        let angle = |i: usize| f64::from(plane[i].1).atan2(plane[i].0.into());
        let mut order: Vec<usize> = (0..300).collect();
        order.sort_by(|a, b| distance(*a).total_cmp(&distance(*b)));
        let polar = to_polar(plane.iter().copied());
        for (rank, index) in order.iter().enumerate() {
            let window = &order[rank.saturating_sub(24)..(rank + 24).min(300)];
            let below = window.iter().filter(|i| angle(**i) < angle(*index)).count();
            assert_eq!(polar[*index].0, below as f64 / window.len() as f64);
        }
        assert_eq!(to_polar(std::iter::empty()).len(), 0);
    }

    #[test]
    fn neighbors_on_the_plane_stay_neighbors() {
        let plane: Vec<(i32, i32)> = (0..2500)
            .map(|i| (i % 50 * 40 - 980, i / 50 * 40 - 980))
            .collect();
        let camera = Camera::new(0.0);
        let shown: Vec<Point> = to_polar(plane.iter().copied())
            .into_iter()
            .map(|at| GalaxyPosition::new(at, 0.0, None).project(&camera).at)
            .collect();
        let distance =
            |a: usize, b: usize| (shown[a].0 - shown[b].0).hypot(shown[a].1 - shown[b].1);
        let mean = |step: usize| {
            let all = (0..2500 - step).filter(|i| i % 50 < 50 - step % 50);
            let all: Vec<f64> = all.map(|i| distance(i, i + step)).collect();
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
