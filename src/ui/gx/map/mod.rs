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
    light::StarPainter,
    spiral::{Camera, GalaxyPosition, Projection, Section, Star, to_polar},
};
use super::super::widgets::{DIM, STRONG, TEXT, draw_text, fit_width};
use crate::gx::{self, Pick, Region, Session, View};

/// Time between two frames while the galaxy rotates, and between two views.
const FRAME_INTERVAL: Duration = Duration::from_millis(100);
const TRANSITION_INTERVAL: Duration = Duration::from_millis(50);
/// Duration of the animation between two views.
const TRANSITION: Duration = Duration::from_millis(700);
/// Rotation in radians per second.
const ROTATION_SPEED: f64 = 0.03;
/// Faint stars to show until the first map is ready.
const PLACEHOLDER_STARS: usize = 1400;
/// How far from a star a click still counts, in rows.
const CLICK_RADIUS: f64 = 3.0;

#[derive(Debug)]
pub struct Map {
    pub version: Option<u64>,
    data: gx::Map,
    view: View,
    stars: Vec<Star>,
    /// The regions of this view with the positions of their names.
    regions: Vec<(Region, GalaxyPosition)>,
    /// The stars on the screen, in the same order.
    projected: Vec<Projection>,
    polar: Vec<(f64, f64)>,
    /// The star of every visible cell. Later ones are on top.
    clickable: Vec<usize>,
    transition: Option<Transition>,
    /// The rotation in radians, and when it was last advanced.
    angle: f64,
    last_frame: Option<Instant>,
    /// There are only placeholder stars.
    loading: bool,
    /// Names on the screen, with the indices of their regions.
    labels: Vec<(Rect, usize)>,
    area: Rect,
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

/// Everything that a frame depends on.
#[derive(Clone, Copy)]
pub struct Scene<'a> {
    pub session: &'a Session,
    /// The batch of the current song.
    pub batch: &'a [&'a Pick],
    /// The queue ID of the current song.
    pub playing: Option<u32>,
    /// Music is playing and rotation is not turned off.
    pub rotating: bool,
    /// The rotation speed from the config. 1 is the default.
    pub speed: f64,
    pub view: View,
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
            data: gx::Map::default(),
            view,
            stars: Vec::new(),
            regions: Vec::new(),
            projected: Vec::new(),
            polar: Vec::new(),
            clickable: Vec::new(),
            transition: None,
            angle: 0.75,
            last_frame: None,
            loading: false,
            labels: Vec::new(),
            area: Rect::default(),
        }
    }

    pub fn load(&mut self, map: gx::Map) {
        self.version = Some(map.version);
        self.polar = to_polar(map.stars.iter().map(|star| (star.x, star.y)));
        self.data = map;
        self.loading = false;
        // The stars of an older map are other songs, so nothing moves between them.
        self.transition = None;
        self.clickable.clear();
        self.place_stars();
    }

    /// Fill the galaxy with evenly distributed stars that stand for no songs.
    fn start_loading(&mut self) {
        self.loading = true;
        self.stars = (0..PLACEHOLDER_STARS)
            .map(|index| {
                let angle = scatter(index, 0.618_034);
                let distance = index as f64 / PLACEHOLDER_STARS as f64;
                let height = scatter(index, 0.754_878) * 2.0 - 1.0;
                Star {
                    position: GalaxyPosition::new((angle, distance), height, None),
                    heard: false,
                    matches: false,
                }
            })
            .collect();
        self.projected.clear();
    }

    /// Calculate the position of every star in the current view.
    fn place_stars(&mut self) {
        self.labels.clear();
        let view = self.view as usize;
        let regions = &self.data.regions[view];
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
    pub fn label_at(&self, at: Position) -> Option<&Region> {
        let (_, index) = self.labels.iter().find(|(area, _)| area.contains(at))?;
        Some(&self.regions[*index].0)
    }

    pub fn view(&self) -> View {
        self.view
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
        let session = scene.session;
        // The animation already shows that a search is running.
        let problem = session.problem.as_ref().filter(|_| !session.busy);
        let empty = self.stars.is_empty() || self.loading;
        let busy = session.busy || empty && session.problem.is_none();
        if empty && !busy {
            let text = problem.map_or("", String::as_str);
            draw_centered(area, buf, area.height / 2, text, DIM.into());
            self.stars.clear();
            self.loading = false;
            return None;
        }
        if self.stars.is_empty() {
            self.start_loading();
        }
        if self.view != scene.view && !self.loading {
            self.view = scene.view;
            if !self.projected.is_empty() {
                self.transition = Some(Transition {
                    start: scene.now,
                    from: std::mem::take(&mut self.projected),
                });
            }
            self.place_stars();
        }
        let rotating = (scene.rotating || busy) && scene.speed > 0.0;
        // Do not jump after a pause between two frames.
        let elapsed = self.last_frame.map_or(0.0, |last| {
            let elapsed = scene.now.duration_since(last);
            elapsed.min(2 * FRAME_INTERVAL).as_secs_f64()
        });
        self.last_frame = Some(scene.now);
        if rotating {
            let turned = elapsed * ROTATION_SPEED * scene.speed;
            self.angle = (self.angle + turned) % std::f64::consts::TAU;
        }
        self.project_stars(scene.now, rotating);

        let markers = self.markers(scene);
        let visible = StarPainter {
            stars: &self.stars,
            projected: &self.projected,
        }
        .paint(area, buf);
        if !self.loading {
            self.clickable = visible;
        }
        self.draw_markers(buf, &markers);

        let message =
            problem.map(|text| draw_centered(area, buf, area.height - 1, text, TEXT.into()));
        if self.transition.is_some() {
            return Some(TRANSITION_INTERVAL);
        }
        if rotating {
            return Some(FRAME_INTERVAL);
        }
        // Names are only readable while nothing moves.
        self.draw_labels(area, buf, scene, message);
        None
    }

    /// Update the places on the screen if anything has moved.
    fn project_stars(&mut self, now: Instant, rotating: bool) {
        if rotating || self.projected.is_empty() || self.transition.is_some() {
            let camera = Camera::new(self.angle);
            let position = |star: &Star| star.position.project(&camera);
            self.projected.clear();
            self.projected.extend(self.stars.iter().map(position));
        }
        if let Some(transition) = &self.transition
            && !transition.apply(now, &mut self.projected)
        {
            self.transition = None;
        }
    }

    fn markers(&self, scene: &Scene<'_>) -> Markers {
        let mut markers = Markers {
            playing: None,
            others: Vec::new(),
        };
        // The indices of the picks belong to the version of the session.
        if self.version != Some(scene.session.version) || self.loading {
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

    fn draw_markers(&mut self, buf: &mut Buffer, markers: &Markers) {
        for (index, at) in &markers.others {
            self.clickable.push(*index);
            buf.set_string(at.x, at.y, "○", DIM);
        }
        // The current song is above all others.
        if let Some((index, at)) = markers.playing {
            self.clickable.push(index);
            buf.set_string(at.x, at.y, "●", STRONG);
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
        let camera = Camera::new(self.angle);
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
                    STRONG
                } else {
                    DIM.into()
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
pub fn is_selected(session: &Session, region: &Region) -> bool {
    let text = session.inputs.get(&region.input);
    if region.input == "sound" {
        super::vibe_terms(text).any(|term| term.eq_ignore_ascii_case(&region.text))
    } else {
        text == region.text
    }
}

/// Draw a centered line of text and return its area.
fn draw_centered(area: Rect, buf: &mut Buffer, y: u16, text: &str, style: Style) -> Rect {
    let text = fit_width(text, text.width().min(area.width.into()));
    let width = text.width() as u16;
    let place = Rect::new(area.x + (area.width - width) / 2, area.y + y, width, 1);
    draw_text(buf, place, 0, &text, style);
    place
}
