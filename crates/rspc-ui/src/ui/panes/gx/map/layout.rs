//! The kinds of maps, what they can compare, and where every star goes.
use std::f64::consts::TAU;

use chrono::DateTime;

use super::super::look::short;
use crate::mpd::commands::gx::GxScales;

pub type Point = (f64, f64);

/// Songs without a place in time are to the right of this.
const NEVER_HEARD: f64 = 0.72;
/// How far the arms of the spiral wind around it.
const WINDING: f64 = 4.2;

/// What a map compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Dimension {
    /// How songs sound, as places on the galaxy.
    #[default]
    Sound,
    Energy,
    Mood,
    Texture,
    Tempo,
    Released,
    Plays,
    Listeners,
    Listened,
}

impl Dimension {
    const ALL: [Self; 9] = [
        Self::Sound,
        Self::Energy,
        Self::Mood,
        Self::Texture,
        Self::Tempo,
        Self::Released,
        Self::Plays,
        Self::Listeners,
        Self::Listened,
    ];

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    pub fn previous(self) -> Self {
        Self::ALL[(self as usize + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Sound => "Sound",
            Self::Energy => "Energy",
            Self::Mood => "Mood",
            Self::Texture => "Texture",
            Self::Tempo => "Tempo",
            Self::Released => "Release",
            Self::Plays => "Song plays",
            Self::Listeners => "Listeners",
            Self::Listened => "Listening",
        }
    }

    /// For the row next to the map.
    pub fn row(self) -> String {
        match self {
            Self::Sound => "Galaxy".to_owned(),
            other => format!("By {}", other.title().to_lowercase()),
        }
    }

    /// The values at even distances.
    pub fn scale(self, scales: &GxScales) -> Vec<String> {
        let ends = |low: &str, high: &str| vec![low.to_owned(), high.to_owned()];
        match self {
            Self::Sound => Vec::new(),
            Self::Energy => ends("calm", "energetic"),
            Self::Mood => ends("dark", "bright"),
            Self::Texture => ends("acoustic", "electronic"),
            Self::Tempo => scales.tempo.iter().map(ToString::to_string).collect(),
            Self::Released => scales.released.iter().map(ToString::to_string).collect(),
            Self::Plays => scales.plays.iter().copied().map(short).collect(),
            Self::Listeners => scales.listeners.iter().copied().map(short).collect(),
            Self::Listened => scales
                .listened
                .iter()
                .filter_map(|at| DateTime::from_timestamp(*at, 0))
                .map(|at| at.format("%b %Y").to_string())
                .collect(),
        }
    }
}

/// A kind of map.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Style {
    #[default]
    Nebula,
    Stars,
    Contours,
    Countries,
    Depth,
    Spiral,
    Orbit,
    Light,
    Closeup,
}

impl Style {
    pub const ALL: [Self; 9] = [
        Self::Nebula,
        Self::Stars,
        Self::Contours,
        Self::Countries,
        Self::Depth,
        Self::Spiral,
        Self::Orbit,
        Self::Light,
        Self::Closeup,
    ];

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % Self::ALL.len()]
    }

    pub fn previous(self) -> Self {
        Self::ALL[(self as usize + Self::ALL.len() - 1) % Self::ALL.len()]
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Nebula => "Nebula",
            Self::Stars => "Stars",
            Self::Contours => "Contours",
            Self::Countries => "Countries",
            Self::Depth => "3D",
            Self::Spiral => "Spiral",
            Self::Orbit => "Orbit",
            Self::Light => "Light",
            Self::Closeup => "Close up",
        }
    }

    /// Whether left and right mean something.
    pub fn is_flat(self) -> bool {
        !matches!(self, Self::Depth | Self::Spiral | Self::Orbit | Self::Light)
    }
}

/// What is drawn: a kind of map and what it compares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct View {
    pub style: Style,
    pub across: Dimension,
    pub up: Dimension,
}

impl View {
    /// These maps show one more dimension than the galaxy has on its own.
    pub fn extra(self) -> Dimension {
        if self.across == Dimension::Sound {
            Dimension::Energy
        } else {
            self.across
        }
    }

    /// What the first key changes on this map.
    pub fn compared(self) -> Dimension {
        // Places are always about sound on this map.
        if self.style == Style::Light {
            self.extra()
        } else {
            self.across
        }
    }

    /// Whether this map compares a second thing.
    pub fn has_up(self) -> bool {
        self.style != Style::Light
    }

    /// Whether this map compares something with itself, which is just a line.
    pub fn is_line(self) -> bool {
        self.has_up() && self.across == self.up && self.up != Dimension::Sound
    }

    pub fn title(self) -> String {
        let (across, up) = (self.across.title(), self.up.title());
        let compared = match (self.style, self.across, self.up) {
            (Style::Light, ..) => self.compared().title().to_owned(),
            (_, Dimension::Sound, Dimension::Sound) => across.to_owned(),
            _ => format!("{across} × {up}"),
        };
        format!("{}  {compared}", self.style.title())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Star {
    pub at: Point,
    /// From 0 to 1 along every dimension but sound.
    ranks: [Option<f64>; 8],
    pub heard: bool,
    pub fits: bool,
    /// The region whose name is nearest.
    pub region: usize,
    /// Always the same for a song.
    chance: Point,
}

impl Star {
    pub fn new(star: &[i32; 12]) -> Self {
        let small = |v: i32| f64::from(v) / 1000.0;
        let rank = |v: i32| (v >= 0).then(|| small(v));
        let [
            x,
            y,
            heard,
            fits,
            released,
            plays,
            listeners,
            listened,
            rest @ ..,
        ] = *star;
        let [tempo, energy, mood, texture] = rest;
        let chance = |salt: u32| {
            let seed = (x as u32)
                .wrapping_mul(0x9e37_79b1)
                .wrapping_add((y as u32).wrapping_mul(0x85eb_ca77))
                .wrapping_add(salt.wrapping_mul(0xc2b2_ae3d));
            let mixed = (seed ^ (seed >> 15)).wrapping_mul(0x2c1b_3c6d);
            f64::from((mixed ^ (mixed >> 13)) % 10_000) / 10_000.0
        };
        Self {
            at: (small(x), small(y)),
            ranks: [
                energy, mood, texture, tempo, released, plays, listeners, listened,
            ]
            .map(rank),
            heard: heard != 0,
            fits: fits != 0,
            region: 0,
            chance: (chance(1), chance(2)),
        }
    }

    pub fn rank(&self, dimension: Dimension) -> Option<f64> {
        match dimension {
            Dimension::Sound => None,
            other => self.ranks[other as usize - 1],
        }
    }

    /// From -1 to 1 along a side of the map; `sound` is its place there on the
    /// galaxy.
    fn along(&self, dimension: Dimension, sound: f64) -> Option<f64> {
        match dimension {
            Dimension::Sound => Some(sound),
            // New songs wait next to the present.
            Dimension::Listened => Some(
                self.rank(dimension)
                    .map_or(NEVER_HEARD + 0.05 + self.chance.0 * 0.23, |rank| {
                        along_time(rank * 2.0 - 1.0)
                    }),
            ),
            _ => Some(self.rank(dimension)? * 2.0 - 1.0),
        }
    }

    fn flat(&self, view: View) -> Option<Point> {
        Some((
            self.along(view.across, self.at.0)?,
            self.along(view.up, self.at.1)?,
        ))
    }

    /// Between any two songs along this dimension.
    fn apart(&self, other: &Self, view: View) -> Option<f64> {
        if (view.across, view.up) == (Dimension::Sound, Dimension::Sound) {
            return Some((self.at.0 - other.at.0).hypot(self.at.1 - other.at.1));
        }
        let (a, b) = (self.flat(view)?, other.flat(view)?);
        Some((a.0 - b.0).hypot(a.1 - b.1))
    }
}

pub fn along_time(rank: f64) -> f64 {
    f64::midpoint(rank, 1.0) * (NEVER_HEARD + 0.95) - 1.0
}
/// The middle of the songs that were never heard.
pub fn never_heard() -> f64 {
    f64::midpoint(NEVER_HEARD, 1.05)
}

/// Where the stars are, for maps that hold still. `center` is the star that an
/// orbit goes around; `arms` has the arm of every region.
pub fn places(
    stars: &[Star],
    view: View,
    center: Option<usize>,
    arms: &[usize],
) -> Vec<Option<Point>> {
    match view.style {
        Style::Spiral => stars.iter().map(|star| spiral(star, view, arms)).collect(),
        Style::Orbit => orbit(stars, view, center.and_then(|index| stars.get(index))),
        Style::Light => stars.iter().map(|star| Some(star.at)).collect(),
        _ => stars.iter().map(|star| star.flat(view)).collect(),
    }
}

/// Every region is an arm. What is highest is in the middle; without a
/// dimension, that is what was heard last, and new songs are outside.
fn spiral(star: &Star, view: View, arms: &[usize]) -> Option<Point> {
    let far = match view.across {
        Dimension::Sound | Dimension::Listened => match star.rank(Dimension::Listened) {
            Some(rank) => 0.03 + (1.0 - rank) * 0.62,
            None => 0.45 + 0.52 * star.chance.0.powf(0.8),
        },
        other => 0.04 + 0.92 * (1.0 - star.rank(other)?).sqrt(),
    };
    let turn = match view.up {
        Dimension::Sound => {
            let arm = arms.get(star.region).copied().unwrap_or(0) as f64;
            // Two chances make the middle of an arm the most likely.
            let beside = star.chance.0 + star.chance.1 - 1.0;
            arm / arms.len().max(1) as f64 + beside * 0.06
        }
        other => star.rank(other)?,
    };
    Some(on_arm(turn, far))
}
/// A place on the spiral, `turn` times around and this far from the middle.
pub fn on_arm(turn: f64, far: f64) -> Point {
    let angle = turn * TAU + far * WINDING;
    (far * angle.cos(), far * angle.sin())
}

/// The song in the middle, and all others around it: the more alike, the
/// nearer.
fn orbit(stars: &[Star], view: View, center: Option<&Star>) -> Vec<Option<Point>> {
    let nowhere = Star::new(&[0; 12]);
    let center = center.unwrap_or(&nowhere);
    let far: Vec<_> = stars.iter().map(|star| star.apart(center, view)).collect();
    let angle = |star: &Star| (star.at.1 - center.at.1).atan2(star.at.0 - center.at.0);
    let far = shares(far.iter().copied());
    let angles = shares(stars.iter().map(|star| Some(angle(star))));
    stars
        .iter()
        .zip(far.into_iter().zip(angles))
        .map(|(star, (far, angle))| {
            let far = far?.powf(0.42);
            let angle = angle? * TAU + (star.chance.0 - 0.5) * 0.2;
            Some((far * angle.cos(), far * angle.sin()))
        })
        .collect()
}
/// The position of each value among all of them, from 0 to 1.
fn shares(values: impl Iterator<Item = Option<f64>>) -> Vec<Option<f64>> {
    let values: Vec<_> = values.collect();
    let mut order: Vec<usize> = (0..values.len()).filter(|i| values[*i].is_some()).collect();
    order.sort_by(|a, b| {
        let at = |i: usize| values[i].unwrap_or(0.0);
        at(*a).total_cmp(&at(*b))
    });
    let mut shares = vec![None; values.len()];
    let last = order.len().saturating_sub(1).max(1) as f64;
    for (place, index) in order.into_iter().enumerate() {
        shares[index] = Some(place as f64 / last);
    }
    shares
}

/// Looks at a galaxy with depth from the side. Returns the place on the screen
/// and how near it is, from 0 to 1.
pub fn turned(star: &Star, view: View, angle: f64) -> Option<(Point, f64)> {
    const TILT: f64 = 0.5;
    let (x, y) = star.flat(view)?;
    let z = if view.across == Dimension::Sound {
        // The galaxy alone is flat.
        star.rank(view.extra()).map_or(0.0, |rank| rank * 2.0 - 1.0)
    } else {
        star.at.0
    };
    let (sin, cos) = angle.sin_cos();
    let (x, z) = (x * cos + z * sin, z * cos - x * sin);
    let (sin, cos) = TILT.sin_cos();
    let (y, z) = (y * cos - z * sin, y * sin + z * cos);
    let size = 2.6 / (3.1 - z);
    let near = ((z + 1.6) / 3.2).clamp(0.0, 1.0);
    Some(((x * size * 0.85, y * size * 0.95), near))
}
