//! The map: every song is a star in a spiral galaxy that slowly rotates. Similar
//! songs are close to each other.
mod dots;
mod light;
mod spiral;

use std::time::{Duration, Instant};

use ratatui::{
    buffer::Buffer,
    layout::{Offset, Position, Rect},
    style::Style,
};
use unicode_width::UnicodeWidthStr;

use self::{
    dots::{cell, distance_in_rows, nearest_cell},
    light::{PaintBuffers, Pulse, StarPainter},
    spiral::{Camera, GalaxyPosition, Projection, Section, Star, to_polar},
};
use super::styles::{GxStyles, draw_text, fit_width};
pub use crate::config::gx::GxView as View;
use crate::mpd::commands::gx::{GxMap, GxPick, GxRegion, GxSession, VIEWS};

/// Time between two frames while the galaxy rotates, and while more moves.
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const FAST_FRAME_INTERVAL: Duration = Duration::from_millis(50);
/// Duration of the animation between two views.
const TRANSITION: Duration = Duration::from_millis(700);
/// Rotation in radians per second.
const ROTATION_SPEED: f64 = 0.12;
/// How much faster the galaxy rotates during a search.
const SEARCH_SPEED: f64 = 2.0;
/// Speed changes are gradual. After this many seconds, 63% of a change is done.
const SPEED_EASING: f64 = 0.5;
/// During a search, a ring of light starts in the center once per interval. In
/// seconds.
const PULSE_INTERVAL: f64 = 1.7;
/// Placeholder stars to show while the first map is prepared, and the seconds
/// after which 63% of the distance to their positions is left behind.
const PLACEHOLDER_STARS: usize = 1400;
const LOADING_TIME: f64 = 2.2;
/// How far from a star a click still counts, in rows.
const CLICK_RADIUS: f64 = 3.0;

#[derive(Debug)]
pub struct Map {
    pub version: Option<u64>,
    data: GxMap,
    view: View,
    stars: Vec<Star>,
    /// The regions of this view with the positions of their names.
    regions: Vec<(GxRegion, GalaxyPosition)>,
    /// The stars on the screen, in the same order.
    projected: Vec<Projection>,
    polar: Vec<(f64, f64)>,
    /// The star of every visible cell. Later ones are on top.
    clickable: Vec<usize>,
    transition: Option<Transition>,
    motion: Motion,
    /// Set while there are only placeholder stars.
    loading_since: Option<Instant>,
    /// Names on the screen, with the indices of their regions.
    labels: Vec<(Rect, usize)>,
    area: Rect,
    paint_buffers: PaintBuffers,
}

/// Moves the stars from their last places on the screen to new ones.
#[derive(Debug)]
struct Transition {
    start: Instant,
    from: Vec<Projection>,
}

impl Transition {
    /// Replace the final places by those at this time. Returns false at the end.
    fn apply(&self, now: Instant, places: &mut [Projection]) -> bool {
        let time = now.duration_since(self.start).as_secs_f64() / TRANSITION.as_secs_f64();
        if time >= 1.0 {
            return false;
        }
        // Start and end slowly.
        let progress = time * time * (3.0 - 2.0 * time);
        let between = |a: f64, b: f64| a + (b - a) * progress;
        for (to, from) in places.iter_mut().zip(&self.from) {
            to.at = (between(from.at.0, to.at.0), between(from.at.1, to.at.1));
            to.nearness = between(from.nearness, to.nearness);
        }
        true
    }
}

/// The rotation of the galaxy.
#[derive(Debug)]
struct Motion {
    angle: f64,
    /// 1 while music plays, more during a search, and 0 at rest.
    speed: f64,
    last_frame: Option<Instant>,
    /// When it became faster than usual, for the pulses.
    fast_since: Option<Instant>,
}

impl Motion {
    fn advance(&mut self, scene: &Scene<'_>, busy: bool) {
        // Do not jump after a pause between two frames.
        const MAX_FRAME: f64 = 0.5;
        let elapsed = self.last_frame.map_or(0.0, |last| {
            let elapsed = scene.now.duration_since(last).as_secs_f64();
            elapsed.min(MAX_FRAME)
        });
        self.last_frame = Some(scene.now);
        let usual = if scene.rotating { 1.0 } else { 0.0 };
        let target = if busy { SEARCH_SPEED } else { usual };
        self.speed += (target - self.speed) * (1.0 - (-elapsed / SPEED_EASING).exp());
        // Skip the slow end of the easing.
        if !busy && self.speed < 1.2 {
            self.speed = usual;
        }
        if !self.is_fast() {
            self.fast_since = None;
        } else if self.fast_since.is_none() {
            self.fast_since = Some(scene.now);
        }
        let turned = elapsed * ROTATION_SPEED * scene.speed * self.speed;
        self.angle = (self.angle + turned) % std::f64::consts::TAU;
    }

    /// Whether a search is running or has just ended.
    fn is_fast(&self) -> bool {
        self.speed > 1.0
    }

    fn pulse(&self, now: Instant) -> Option<Pulse> {
        let elapsed = now.duration_since(self.fast_since?).as_secs_f64();
        let strength = (self.speed - 1.0) / (SEARCH_SPEED - 1.0);
        Some(Pulse::new((elapsed / PULSE_INTERVAL).fract(), strength))
    }
}

impl View {
    const ALL: [Self; VIEWS] = [Self::Genre, Self::Released, Self::Plays, Self::Listeners];

    /// The same names as next to the boxes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Genre => "Genre",
            Self::Released => "Released",
            Self::Plays => "Song plays",
            Self::Listeners => "Artist listeners",
        }
    }

    /// The name in the protocol.
    pub fn id(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Released => "released",
            Self::Plays => "plays",
            Self::Listeners => "listeners",
        }
    }

    pub fn next(self) -> Self {
        Self::ALL[(self as usize + 1) % VIEWS]
    }

    pub fn previous(self) -> Self {
        Self::ALL[(self as usize + VIEWS - 1) % VIEWS]
    }
}

/// Everything that a frame depends on.
#[derive(Clone, Copy)]
pub struct Scene<'a> {
    pub session: &'a GxSession,
    /// The batch of the current song.
    pub batch: &'a [&'a GxPick],
    /// The queue ID of the current song.
    pub playing: Option<u32>,
    /// Music is playing and rotation is not turned off.
    pub rotating: bool,
    /// The rotation speed from the config. 1 is the default.
    pub speed: f64,
    pub view: View,
    pub styles: &'a GxStyles,
    pub now: Instant,
}

/// Picks that are visible in this frame, with their stars.
struct Markers {
    playing: Option<(usize, Position)>,
    others: Vec<(usize, Position)>,
}

impl Map {
    pub fn new(view: View) -> Self {
        Self {
            version: None,
            data: GxMap::default(),
            view,
            stars: Vec::new(),
            regions: Vec::new(),
            projected: Vec::new(),
            polar: Vec::new(),
            clickable: Vec::new(),
            transition: None,
            motion: Motion {
                angle: 0.75,
                speed: 0.0,
                last_frame: None,
                fast_since: None,
            },
            loading_since: None,
            labels: Vec::new(),
            area: Rect::default(),
            paint_buffers: PaintBuffers::default(),
        }
    }

    pub fn load(&mut self, map: GxMap) {
        self.version = Some(map.version);
        self.polar = to_polar(map.stars.iter().map(|star| (star.x, star.y)));
        self.data = map;
        // Placeholders turn into the real stars. The stars of an older map are other
        // songs, so there is no transition from them.
        let was_loading = self.loading_since.take().is_some();
        self.transition = (self.motion.last_frame)
            .filter(|_| was_loading && !self.projected.is_empty())
            .map(|start| {
                let from = self.projected.iter().copied().cycle();
                Transition {
                    start,
                    from: from.take(self.data.stars.len()).collect(),
                }
            });
        self.clickable.clear();
        self.place_stars();
    }

    /// Fill the galaxy with evenly distributed stars that stand for no songs.
    fn start_loading(&mut self, now: Instant) {
        self.loading_since = Some(now);
        self.stars = (0..PLACEHOLDER_STARS)
            .map(|index| {
                let angle = scatter(index, 0.618_034);
                let distance = index as f64 / PLACEHOLDER_STARS as f64;
                let height = scatter(index, 0.754_878) * 2.0 - 1.0;
                Star {
                    position: GalaxyPosition::new((angle, distance), height, None),
                    heard: index % 9 == 0,
                    matches: true,
                }
            })
            .collect();
        self.projected.clear();
    }

    /// Calculate the position of every star in the current view.
    fn place_stars(&mut self) {
        self.labels.clear();
        let view = self.view as usize;
        let regions = self.data.regions.get(self.view.id());
        let regions = regions.map_or(&[][..], Vec::as_slice);
        // Genres are wherever their songs are. Other regions are equal sections.
        let has_sections = self.view != View::Genre;
        let stars = &self.data.stars;
        self.stars = (self.polar.iter().copied())
            .zip(stars)
            .enumerate()
            .map(|(index, (polar, star))| {
                let section = star.regions[view]
                    .filter(|&region| has_sections && region < regions.len())
                    .map(|index| Section {
                        index,
                        count: regions.len(),
                    });
                let height = scatter(index, 0.618) * 2.0 - 1.0;
                Star {
                    position: GalaxyPosition::new(polar, height, section),
                    heard: star.heard,
                    matches: star.matches,
                }
            })
            .collect();
        self.regions = (regions.iter().enumerate())
            .map(|(index, region)| {
                let stars = self.stars.iter().zip(stars);
                let own = stars.filter(|(_, star)| star.regions[view] == Some(index));
                let label = GalaxyPosition::outside(own.map(|(star, _)| star.position));
                (region.clone(), label)
            })
            .collect();
        self.projected.clear();
    }

    /// The region whose name is at this position.
    pub fn label_at(&self, at: Position) -> Option<&GxRegion> {
        let (_, index) = self.labels.iter().find(|(area, _)| area.contains(at))?;
        Some(&self.regions[*index].0)
    }

    pub fn view(&self) -> View {
        self.view
    }

    #[cfg(test)]
    pub(crate) fn advance_clock(&mut self, elapsed: Duration) {
        if let Some(transition) = &mut self.transition {
            transition.start -= elapsed;
        }
        if let Some(last_frame) = &mut self.motion.last_frame {
            *last_frame -= elapsed;
        }
        if let Some(fast_since) = &mut self.motion.fast_since {
            *fast_since -= elapsed;
        }
        if let Some(loading_since) = &mut self.loading_since {
            *loading_since -= elapsed;
        }
    }

    /// The region of the star at this position in the last frame, or of the nearest
    /// one if the cell is empty. Empty if this view has no regions.
    pub fn region_at(&self, at: Position) -> Option<&str> {
        if !self.area.contains(at) {
            return None;
        }
        let mut nearest = None;
        let mut nearest_distance = CLICK_RADIUS;
        for &index in self.clickable.iter().rev() {
            let place = self.projected[index].at;
            let region = self.data.stars[index].regions[self.view as usize];
            if cell(place, self.area) == Some(at) {
                nearest = Some(region);
                break;
            }
            let distance = distance_in_rows(place, at, self.area);
            if distance <= nearest_distance && (region.is_some() || self.regions.is_empty()) {
                nearest = Some(region);
                nearest_distance = distance;
            }
        }
        let region = nearest?;
        if self.regions.is_empty() {
            return Some("");
        }
        Some(&self.regions.get(region?)?.0.name)
    }

    /// Draw the galaxy. Returns the time until the next frame if anything moves.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) -> Option<Duration> {
        self.labels.clear();
        self.clickable.clear();
        if area.height < 4 || area.width < 20 {
            self.area = Rect::default();
            return None;
        }
        self.area = area;
        let Scene {
            session, styles, ..
        } = *scene;
        // The animation already shows that a search is running.
        let problem = session.problem.as_ref().filter(|_| !session.busy);
        let empty = self.stars.is_empty() || self.loading_since.is_some();
        let busy = session.busy || empty && session.problem.is_none();
        if empty && !busy {
            let text = problem.map_or("", String::as_str);
            draw_centered(area, buf, area.height / 2, text, styles.dim);
            self.stars.clear();
            self.loading_since = None;
            return None;
        }
        if self.stars.is_empty() {
            self.start_loading(scene.now);
        }
        if self.view != scene.view && self.loading_since.is_none() {
            self.view = scene.view;
            if !self.projected.is_empty() {
                self.transition = Some(Transition {
                    start: scene.now,
                    from: std::mem::take(&mut self.projected),
                });
            }
            self.place_stars();
        }
        self.motion.advance(scene, busy);
        self.project_stars(scene.now);

        let markers = self.markers(scene);
        StarPainter {
            stars: &self.stars,
            projected: &self.projected,
            styles,
            playing: markers.playing.map(|(_, at)| at),
            pulse: self.motion.pulse(scene.now),
            brightness: 1.0 - self.loading_remaining(scene.now),
        }
        .paint(area, buf, &mut self.paint_buffers);
        if self.loading_since.is_none() {
            self.clickable
                .extend(self.paint_buffers.dots.visible_stars());
        }
        self.draw_markers(buf, &markers, styles);

        let message =
            problem.map(|text| draw_centered(area, buf, area.height - 1, text, styles.text));
        if busy || self.transition.is_some() || self.motion.is_fast() {
            return Some(FAST_FRAME_INTERVAL);
        }
        if scene.rotating {
            return Some(FRAME_INTERVAL);
        }
        // Names are only readable while nothing moves.
        self.draw_labels(area, buf, scene, message);
        None
    }

    /// Update the places on the screen if anything has moved.
    fn project_stars(&mut self, now: Instant) {
        if self.motion.speed > 0.0 || self.projected.is_empty() || self.transition.is_some() {
            let camera = Camera::new(self.motion.angle);
            let remaining = self.loading_remaining(now);
            let position = |star: &Star| star.position.while_loading(remaining).project(&camera);
            self.projected.clear();
            self.projected.extend(self.stars.iter().map(position));
        }
        if let Some(transition) = &self.transition
            && !transition.apply(now, &mut self.projected)
        {
            self.transition = None;
        }
    }

    /// The part of their way that placeholder stars still have to go.
    fn loading_remaining(&self, now: Instant) -> f64 {
        self.loading_since.map_or(0.0, |since| {
            let elapsed = now.duration_since(since).as_secs_f64();
            (-elapsed / LOADING_TIME).exp()
        })
    }

    fn markers(&self, scene: &Scene<'_>) -> Markers {
        let mut markers = Markers {
            playing: None,
            others: Vec::new(),
        };
        // The indices of the picks belong to the version of the session.
        if self.version != Some(scene.session.version) || self.loading_since.is_some() {
            return markers;
        }
        for pick in scene.batch {
            let Some(index) = pick.star else { continue };
            let star = self.projected.get(index);
            let Some(at) = star.and_then(|star| cell(star.at, self.area)) else {
                continue;
            };
            if Some(pick.id) == scene.playing {
                markers.playing = Some((index, at));
            } else {
                markers.others.push((index, at));
            }
        }
        markers
    }

    fn draw_markers(&mut self, buf: &mut Buffer, markers: &Markers, styles: &GxStyles) {
        for (index, at) in &markers.others {
            self.clickable.push(*index);
            buf.set_string(at.x, at.y, "○", styles.dim);
        }
        // The current song is above all others.
        if let Some((index, at)) = markers.playing {
            self.clickable.push(index);
            buf.set_string(at.x, at.y, "●", styles.strong);
        }
    }

    /// Write the names of the regions around the galaxy, without covering each other
    /// or the message.
    fn draw_labels(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        scene: &Scene<'_>,
        message: Option<Rect>,
    ) {
        let camera = Camera::new(self.motion.angle);
        let mut taken: Vec<Rect> = message.into_iter().collect();
        for (index, (region, position)) in self.regions.iter().enumerate() {
            let width = region.name.width() as u16;
            if width == 0 || width > area.width {
                continue;
            }
            let at = nearest_cell(position.project(&camera).at, area);
            let x = at.x.saturating_sub(width / 2);
            let x = x.clamp(area.x, area.right() - width);
            // If the row is taken, try the ones above and below.
            let place = [0, -1, 1, -2, 2]
                .into_iter()
                .map(|y| Rect::new(x, at.y, width, 1).offset(Offset { x: 0, y }))
                .find(|place| {
                    // Keep a gap, or two names look like one.
                    let with_gap = Rect {
                        x: place.x.saturating_sub(1),
                        width: width + 2,
                        ..*place
                    };
                    area.intersection(*place) == *place
                        && !taken.iter().any(|other| other.intersects(with_gap))
                });
            if let Some(place) = place {
                let style = if is_selected(scene.session, region) {
                    scene.styles.strong
                } else {
                    scene.styles.dim
                };
                draw_text(buf, place, 0, &region.name, style);
                taken.push(place);
                self.labels.push((place, index));
            }
        }
    }
}

/// A value from 0 to 1 that looks random but is always the same for an index.
/// Multiples of an irrational ratio, such as the golden one, never form clusters.
fn scatter(index: usize, ratio: f64) -> f64 {
    (index as f64 * ratio).fract()
}

/// Whether the text boxes select this region.
pub fn is_selected(session: &GxSession, region: &GxRegion) -> bool {
    let text = session.inputs.get(&region.input).map_or("", String::as_str);
    if region.input == "sound" {
        list_contains(text, &region.text)
    } else {
        text == region.text
    }
}

/// Whether a comma-separated list contains this name.
pub fn list_contains(list: &str, name: &str) -> bool {
    list.split([',', ';'])
        .any(|item| item.trim().eq_ignore_ascii_case(name))
}

/// Draw a centered line of text and return its area.
fn draw_centered(area: Rect, buf: &mut Buffer, y: u16, text: &str, style: Style) -> Rect {
    let text = fit_width(text, text.width().min(area.width.into()));
    let width = text.width() as u16;
    let place = Rect::new(area.x + (area.width - width) / 2, area.y + y, width, 1);
    draw_text(buf, place, 0, &text, style);
    place
}
