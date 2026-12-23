//! The galaxy: every song is a star, and songs that sound alike are close to
//! each other. It has more dimensions than a screen, so it can be turned to
//! look along another one.
use std::{
    f64::consts::FRAC_PI_2,
    time::{Duration, Instant},
};

use chrono::DateTime;
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    symbols::Marker,
    widgets::{
        Widget,
        canvas::{Canvas, Line as Stroke, Points},
    },
};
use unicode_width::UnicodeWidthStr;

use super::look::{Look, fit, put, short};
use crate::mpd::commands::gx::{GxPick, GxScales, GxSession, GxStars};

const TURN: Duration = Duration::from_millis(800);
/// Stars that decide where the name of a region is along the other dimensions.
const NEIGHBORS: usize = 40;
/// Songs without a place in time are to the right of this.
const NEVER_HEARD: f64 = 0.72;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Galaxy,
    Closeup,
    Released,
    Plays,
    Listeners,
    Listened,
}

impl View {
    const ALL: [Self; 6] = [
        Self::Galaxy,
        Self::Closeup,
        Self::Released,
        Self::Plays,
        Self::Listeners,
        Self::Listened,
    ];

    pub fn next(self) -> Self {
        let at = Self::ALL.iter().position(|view| *view == self);
        Self::ALL[(at.unwrap_or(0) + 1) % Self::ALL.len()]
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Galaxy => "Galaxy",
            Self::Closeup => "Close up",
            Self::Released => "By release",
            Self::Plays => "By song plays",
            Self::Listeners => "By listeners",
            Self::Listened => "By listening",
        }
    }

    /// Which dimension runs from left to right.
    fn axis(self) -> usize {
        match self {
            Self::Galaxy | Self::Closeup => 0,
            Self::Released => 1,
            Self::Plays => 2,
            Self::Listeners => 3,
            Self::Listened => 4,
        }
    }

    /// What the values at the bottom mean, and the values.
    fn scale(self, scales: &GxScales) -> Vec<String> {
        match self {
            Self::Galaxy | Self::Closeup => Vec::new(),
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

/// A place from -1 to 1 along every dimension that can run across the screen,
/// and its height, which stays.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Place {
    across: [Option<f64>; 5],
    y: f64,
}

impl Place {
    fn new(star: &[i32; 8]) -> Self {
        let small = |v: i32| f64::from(v) / 1000.0;
        let rank = |v: i32| (v >= 0).then(|| small(v) * 2.0 - 1.0);
        let [x, y, _, _, released, plays, listeners, listened] = *star;
        // New songs wait next to the present.
        let listened = rank(listened).map_or_else(
            || NEVER_HEARD + 0.05 + f64::from((x * 31 + y * 17).rem_euclid(230)) / 1000.0,
            along_time,
        );
        Self {
            across: [
                Some(small(x)),
                rank(released),
                rank(plays),
                rank(listeners),
                Some(listened),
            ],
            y: small(y),
        }
    }
}

fn along_time(rank: f64) -> f64 {
    f64::midpoint(rank, 1.0) * (NEVER_HEARD + 0.95) - 1.0
}

#[derive(Debug, Clone, Copy)]
struct Star {
    place: Place,
    heard: bool,
    fits: bool,
}

/// The part of the plane that fills the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    x: [f64; 2],
    y: [f64; 2],
}

impl Window {
    const ALL: Self = Self {
        x: [-1.05, 1.05],
        y: [-1.05, 1.05],
    };

    /// Around these places, and some of what is next to them.
    fn around(places: impl Iterator<Item = (f64, f64)>) -> Self {
        let mut range = None::<[f64; 4]>;
        for (x, y) in places {
            let [a, b, c, d] = range.unwrap_or([x, x, y, y]);
            range = Some([a.min(x), b.max(x), c.min(y), d.max(y)]);
        }
        let Some([a, b, c, d]) = range else {
            return Self::ALL;
        };
        let side = |from: f64, to: f64| {
            let half = ((to - from) * 0.7).max(0.16);
            let middle = f64::midpoint(from, to);
            [middle - half, middle + half]
        };
        Self {
            x: side(a, b),
            y: side(c, d),
        }
    }

    fn blend(from: Self, to: Self, part: f64) -> Self {
        let mix =
            |a: [f64; 2], b: [f64; 2]| [a[0] + (b[0] - a[0]) * part, a[1] + (b[1] - a[1]) * part];
        Self {
            x: mix(from.x, to.x),
            y: mix(from.y, to.y),
        }
    }

    /// The cell of a place.
    fn cell(&self, (x, y): (f64, f64), area: Rect) -> Option<Position> {
        let part = |v: f64, [from, to]: [f64; 2]| (v - from) / (to - from);
        let (x, y) = (part(x, self.x), part(y, self.y));
        if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) || area.is_empty() {
            return None;
        }
        Some(Position {
            x: area.x + (x * f64::from(area.width)) as u16,
            y: area.bottom() - 1 - (y * f64::from(area.height)) as u16,
        })
    }
}

/// Turns from one dimension to another and moves closer or away.
#[derive(Debug, Clone, Copy)]
struct Camera {
    axes: [usize; 2],
    windows: [Window; 2],
    /// From 0 to 1; steady at 1.
    part: f64,
    since: Option<Instant>,
}

impl Camera {
    fn new() -> Self {
        Self {
            axes: [0; 2],
            windows: [Window::ALL; 2],
            part: 1.0,
            since: None,
        }
    }

    fn window(&self) -> Window {
        Window::blend(self.windows[0], self.windows[1], self.part)
    }

    /// Aim at something else, or go on moving. True while it moves.
    fn aim(&mut self, axis: usize, window: Window, now: Instant) -> bool {
        self.advance(now);
        if axis != self.axes[1] || window != self.windows[1] {
            self.windows = [self.window(), window];
            self.axes = [self.axes[1], axis];
            self.part = 0.0;
            self.since = Some(now);
        }
        self.since.is_some()
    }

    fn advance(&mut self, now: Instant) {
        let Some(since) = self.since else { return };
        let part = now.duration_since(since).as_secs_f64() / TURN.as_secs_f64();
        if part >= 1.0 {
            self.part = 1.0;
            self.since = None;
        } else {
            // Slow at both ends.
            self.part = part * part * (3.0 - 2.0 * part);
        }
    }

    /// Where a place is on the plane. The turn is a rotation from one
    /// dimension into the other.
    fn see(&self, place: &Place) -> Option<(f64, f64)> {
        let [from, to] = self.axes.map(|axis| place.across[axis]);
        let x = if self.part >= 1.0 || self.axes[0] == self.axes[1] {
            to?
        } else {
            match (from, to) {
                (Some(from), Some(to)) => {
                    let (sin, cos) = (self.part * FRAC_PI_2).sin_cos();
                    from * cos + to * sin
                }
                (Some(from), None) if self.part < 0.5 => from,
                (None, Some(to)) if self.part >= 0.5 => to,
                _ => return None,
            }
        };
        Some((x, place.y))
    }
}

#[derive(Debug)]
pub struct Map {
    pub version: Option<u64>,
    stars: Vec<Star>,
    labels: Vec<(String, Place)>,
    scales: GxScales,
    camera: Camera,
    /// Where the names of regions are on the screen.
    names: Vec<(Rect, String)>,
}

impl Map {
    pub fn new() -> Self {
        Self {
            version: None,
            stars: Vec::new(),
            labels: Vec::new(),
            scales: GxScales::default(),
            camera: Camera::new(),
            names: Vec::new(),
        }
    }

    pub fn load(&mut self, map: GxStars) {
        let stars: Vec<_> = map
            .stars
            .iter()
            .map(|star| Star {
                place: Place::new(star),
                heard: star[2] != 0,
                fits: star[3] != 0,
            })
            .collect();
        self.labels = map
            .labels
            .into_iter()
            .map(|(name, x, y)| {
                let at = [f64::from(x) / 1000.0, f64::from(y) / 1000.0];
                let place = region(&stars, at);
                (name, place)
            })
            .collect();
        self.stars = stars;
        self.scales = map.scales;
        self.version = Some(map.version);
    }

    /// The region whose name is at this place.
    pub fn name_at(&self, at: Position) -> Option<&str> {
        self.names
            .iter()
            .find(|(area, _)| area.contains(at))
            .map(|(_, name)| name.as_str())
    }

    /// Draws the galaxy. True while it moves and needs to be drawn again.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) -> bool {
        self.names.clear();
        if area.height < 4 || area.width < 20 {
            return false;
        }
        let Scene {
            session,
            batch,
            playing,
            view,
            look,
            now,
        } = *scene;
        self.render_heading(area, buf, session, look);
        let plot = Rect {
            y: area.y + 1,
            height: area.height - 2,
            ..area
        };
        if self.stars.is_empty() {
            let text = match (&session.problem, &session.working) {
                (Some(problem), _) => problem,
                (None, Some(working)) => working,
                (None, None) => "Getting ready",
            };
            let lines = textwrap::wrap(text, usize::from(plot.width.min(60)));
            let top = plot.height.saturating_sub(lines.len() as u16) / 2;
            for (line, y) in lines.iter().zip(top..) {
                let pad = usize::from(plot.width).saturating_sub(line.width()) / 2;
                let line = format!("{:pad$}{line}", "");
                put(buf, plot, y, &line, look.dim);
            }
            return false;
        }

        // Older picks may have been chosen on another version of the map.
        let current = self.version == Some(session.version);
        let places: Vec<_> = batch
            .iter()
            .map(|pick| {
                let star = pick.star.filter(|_| current)?;
                self.stars.get(star).map(|star| star.place)
            })
            .collect();
        let window = if view == View::Closeup {
            Window::around(
                places
                    .iter()
                    .flatten()
                    .filter_map(|place| Some((place.across[0]?, place.y))),
            )
        } else {
            Window::ALL
        };
        let mut camera = self.camera;
        let moving = camera.aim(view.axis(), window, now);
        self.camera = camera;
        let window = camera.window();

        let mut layers = [Vec::new(), Vec::new(), Vec::new()];
        for star in &self.stars {
            if let Some(at) = camera.see(&star.place) {
                layers[if star.fits {
                    1 + usize::from(star.heard)
                } else {
                    0
                }]
                .push(at);
            }
        }
        let seen: Vec<_> = places
            .iter()
            .map(|place| camera.see(place.as_ref()?))
            .collect();
        Canvas::default()
            .marker(Marker::Braille)
            .x_bounds(window.x)
            .y_bounds(window.y)
            .paint(|ctx| {
                for (layer, color) in layers.iter().zip([look.outside, look.new, look.heard]) {
                    ctx.draw(&Points::new(layer, color));
                    ctx.layer();
                }
                // The songs that play one after another are a constellation.
                for pair in seen.windows(2) {
                    if let [Some(a), Some(b)] = pair {
                        ctx.draw(&Stroke {
                            x1: a.0,
                            y1: a.1,
                            x2: b.0,
                            y2: b.1,
                            color: look.text.fg.unwrap_or_default(),
                        });
                    }
                }
            })
            .render(plot, buf);

        let mut taken = Taken::default();
        render_picks(
            plot,
            buf,
            batch.iter().zip(&seen),
            window,
            playing,
            look,
            &mut taken,
        );
        self.render_labels(plot, buf, session, &camera, look, &mut taken);
        self.render_scale(area, buf, view, moving, look);
        moving
    }

    fn render_heading(&self, area: Rect, buf: &mut Buffer, session: &GxSession, look: &Look) {
        const LEGEND: [&str; 2] = ["● heard", "● new"];
        if self.stars.is_empty() {
            return;
        }
        let width: usize = LEGEND.iter().map(|text| text.width() + 2).sum();
        let left = usize::from(area.width).saturating_sub(width);
        let mut x = area.x + left as u16;
        for (text, color) in LEGEND.into_iter().zip([look.heard, look.new]) {
            buf.set_string(x + 2, area.y, text, look.dim);
            buf[(x + 2, area.y)].set_fg(color);
            x += 2 + text.width() as u16;
        }
        let (text, style) = match (&session.working, &session.problem) {
            (Some(working), _) => (format!("{working}..."), look.dim),
            (None, Some(problem)) => (problem.clone(), look.strong),
            (None, None) => return,
        };
        put(buf, area, 0, fit(&text, left).trim_end(), style);
    }

    fn render_labels(
        &mut self,
        plot: Rect,
        buf: &mut Buffer,
        session: &GxSession,
        camera: &Camera,
        look: &Look,
        taken: &mut Taken,
    ) {
        let sounds = session.inputs.get("sound").cloned().unwrap_or_default();
        for (name, place) in &self.labels {
            let Some(at) = camera
                .see(place)
                .and_then(|at| camera.window().cell(at, plot))
            else {
                continue;
            };
            let width = name.width() as u16;
            if width + 2 > plot.width {
                continue;
            }
            let x =
                at.x.saturating_sub(width / 2)
                    .clamp(plot.x + 1, plot.right() - width - 1);
            // Leave a space on both sides.
            let Some(area) = taken.near(Rect::new(x - 1, at.y, width + 2, 1), plot) else {
                continue;
            };
            let chosen = has(&sounds, name);
            put(
                buf,
                area,
                0,
                &format!(" {name} "),
                if chosen { look.strong } else { look.text },
            );
            self.names.push((area, name.clone()));
        }
    }

    fn render_scale(&self, area: Rect, buf: &mut Buffer, view: View, moving: bool, look: &Look) {
        let values = view.scale(&self.scales);
        if moving || values.is_empty() {
            return;
        }
        let bottom = area.height - 1;
        let mut free = area.x;
        let mut write = |place: f64, text: &str| {
            let width = text.width() as u16;
            let part = (place - Window::ALL.x[0]) / (Window::ALL.x[1] - Window::ALL.x[0]);
            let x = area.x + (part * f64::from(area.width)) as u16;
            let x = x
                .saturating_sub(width / 2)
                .clamp(area.x, area.right().saturating_sub(width).max(area.x));
            if x >= free {
                buf.set_stringn(x, area.y + bottom, text, width.into(), look.dim);
                free = x + width + 2;
            }
        };
        let last = (values.len() - 1).max(1) as f64;
        for (index, value) in values.iter().enumerate() {
            let rank = index as f64 / last * 2.0 - 1.0;
            let place = if view == View::Listened {
                along_time(rank)
            } else {
                rank
            };
            write(place, value);
        }
        if view == View::Listened {
            write(f64::midpoint(NEVER_HEARD, 1.05), "never heard");
        }
    }
}

/// What there is to draw.
#[derive(Clone, Copy)]
pub struct Scene<'a> {
    pub session: &'a GxSession,
    /// The batch that plays.
    pub batch: &'a [&'a GxPick],
    /// The queue ID of the song that plays.
    pub playing: Option<u32>,
    pub view: View,
    pub look: &'a Look,
    pub now: Instant,
}

/// The songs of a batch, and the title of the one that plays.
fn render_picks<'a>(
    plot: Rect,
    buf: &mut Buffer,
    batch: impl Iterator<Item = (&'a &'a GxPick, &'a Option<(f64, f64)>)>,
    window: Window,
    playing: Option<u32>,
    look: &Look,
    taken: &mut Taken,
) {
    let mut batch: Vec<_> = batch.collect();
    // The title goes first, so that it finds room.
    batch.sort_by_key(|(pick, _)| Some(pick.id) != playing);
    for (pick, at) in batch {
        let Some(at) = at.and_then(|at| window.cell(at, plot)) else {
            continue;
        };
        let (text, style) = if Some(pick.id) == playing {
            (
                format!(" {} ", fit(&pick.title, 28).trim_end()),
                look.selected,
            )
        } else {
            ("●".to_owned(), look.strong)
        };
        let width = text.width() as u16;
        let x = at.x.min(plot.right().saturating_sub(width));
        if let Some(area) = taken.near(Rect::new(x, at.y, width, 1), plot) {
            put(buf, area, 0, &text, style);
        }
    }
}

/// Is this one of the names in a list with commas?
pub fn has(list: &str, name: &str) -> bool {
    list.split([',', ';'])
        .any(|item| item.trim().eq_ignore_ascii_case(name))
}

/// The middle of the stars around the name of a region, in every dimension.
fn region(stars: &[Star], [x, y]: [f64; 2]) -> Place {
    let mut near: Vec<_> = stars
        .iter()
        .filter_map(|star| {
            let across = star.place.across[0]?;
            Some(((across - x).hypot(star.place.y - y), star))
        })
        .collect();
    near.sort_by(|a, b| a.0.total_cmp(&b.0));
    near.truncate(NEIGHBORS);
    let mut across = [None; 5];
    for (axis, mean) in across.iter_mut().enumerate() {
        let known: Vec<_> = near
            .iter()
            // Regions are where you listened to them, not where new songs wait.
            .filter(|(_, star)| axis != 4 || star.heard)
            .filter_map(|(_, star)| star.place.across[axis])
            .collect();
        *mean = (!known.is_empty()).then(|| known.iter().sum::<f64>() / known.len() as f64);
    }
    across[0] = Some(x);
    Place { across, y }
}

/// Texts must not cover each other.
#[derive(Default)]
struct Taken(Vec<Rect>);

impl Taken {
    /// This area, or a free one next to it.
    fn near(&mut self, wanted: Rect, bounds: Rect) -> Option<Rect> {
        let beside = i32::from(wanted.width.min(2));
        let area = [
            (0, 0),
            (beside, 0),
            (-beside, 0),
            (0, -1),
            (0, 1),
            (beside, -1),
            (beside, 1),
        ]
        .into_iter()
        .map(|(x, y)| wanted.offset(ratatui::layout::Offset { x, y }))
        .find(|area| {
            bounds.intersection(*area) == *area
                && !self.0.iter().any(|other| {
                    // Texts next to each other would read as one.
                    let wide = Rect {
                        x: other.x.saturating_sub(1),
                        width: other.width + 2,
                        ..*other
                    };
                    wide.intersects(*area)
                })
        })?;
        self.0.push(area);
        Some(area)
    }
}
