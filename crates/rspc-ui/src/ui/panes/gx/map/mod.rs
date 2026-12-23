//! The galaxy: every song is a star, and songs that sound alike are close to
//! each other. It has more dimensions than a screen, so it can be drawn as
//! different kinds of maps that compare different things.
mod dots;
mod layout;
mod paint;

use std::time::{Duration, Instant};

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};
use unicode_width::UnicodeWidthStr;

pub use self::layout::{Dimension, Style, View};
use self::{
    dots::{Dots, Window},
    layout::{Point, Star, along_time, never_heard, on_arm, places, turned},
};
use super::look::{Look, fit, put};
use crate::mpd::commands::gx::{GxPick, GxScales, GxSession, GxStars};

/// The way of the stars from one map to the next.
const FLIGHT: Duration = Duration::from_millis(900);
/// Time between the pictures of flying stars, and of a map that turns.
const FRAME: Duration = Duration::from_millis(33);
const SLOW_FRAME: Duration = Duration::from_millis(100);
/// Radians in a second.
const TURNING: f64 = 0.12;
/// Stars that decide where the name of a region is on other maps.
const NEIGHBORS: usize = 40;

#[derive(Debug)]
struct Label {
    name: String,
    at: Point,
    /// The stars around it.
    near: Vec<usize>,
}

/// What decides where the stars are.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shown {
    view: View,
    center: Option<usize>,
}

#[derive(Debug)]
pub struct Map {
    pub version: Option<u64>,
    stars: Vec<Star>,
    labels: Vec<Label>,
    /// The arm of the spiral for every region.
    arms: Vec<usize>,
    scales: GxScales,
    shown: Option<Shown>,
    /// Where the stars belong, where they are, and where they set off.
    goal: Vec<Option<Point>>,
    now: Vec<Option<Point>>,
    from: Vec<Option<Point>>,
    windows: [Window; 2],
    /// How near the stars are on a map with depth.
    near: Vec<f64>,
    since: Option<Instant>,
    angle: f64,
    turned: Option<Instant>,
    /// Where the names of regions are on the screen.
    names: Vec<(Rect, String)>,
}

/// What there is to draw.
#[derive(Clone, Copy)]
pub struct Scene<'a> {
    pub session: &'a GxSession,
    /// The batch that plays.
    pub batch: &'a [&'a GxPick],
    /// The queue ID of the song that plays.
    pub playing: Option<u32>,
    /// Music plays now, so things may move.
    pub lively: bool,
    pub view: View,
    pub look: &'a Look,
    pub now: Instant,
}

impl Map {
    pub fn new() -> Self {
        Self {
            version: None,
            stars: Vec::new(),
            labels: Vec::new(),
            arms: Vec::new(),
            scales: GxScales::default(),
            shown: None,
            goal: Vec::new(),
            now: Vec::new(),
            from: Vec::new(),
            windows: [Window::ALL; 2],
            near: Vec::new(),
            since: None,
            angle: 0.75,
            turned: None,
            names: Vec::new(),
        }
    }

    pub fn load(&mut self, map: GxStars) {
        let mut stars: Vec<_> = map.stars.iter().map(Star::new).collect();
        let small = |v: i32| f64::from(v) / 1000.0;
        let labels: Vec<(String, Point)> = map
            .labels
            .into_iter()
            .map(|(name, x, y)| (name, (small(x), small(y))))
            .collect();
        let far = |a: Point, b: Point| (a.0 - b.0).hypot(a.1 - b.1);
        for star in &mut stars {
            star.region = (0..labels.len())
                .min_by(|a, b| far(labels[*a].1, star.at).total_cmp(&far(labels[*b].1, star.at)))
                .unwrap_or(0);
        }
        // Regions next to each other become arms next to each other.
        let mut around: Vec<usize> = (0..labels.len()).collect();
        let angle = |region: usize| labels[region].1.1.atan2(labels[region].1.0);
        around.sort_by(|a, b| angle(*a).total_cmp(&angle(*b)));
        self.arms = vec![0; labels.len()];
        for (arm, region) in around.into_iter().enumerate() {
            self.arms[region] = arm;
        }
        self.labels = labels
            .into_iter()
            .map(|(name, at)| {
                let mut near: Vec<usize> = (0..stars.len()).collect();
                let count = NEIGHBORS.min(near.len());
                if count < near.len() {
                    near.select_nth_unstable_by(count, |a, b| {
                        far(stars[*a].at, at).total_cmp(&far(stars[*b].at, at))
                    });
                    near.truncate(count);
                }
                Label { name, at, near }
            })
            .collect();
        self.stars = stars;
        self.scales = map.scales;
        self.version = Some(map.version);
        // Stars of another map cannot fly to their places on this one.
        self.shown = None;
    }

    /// The region whose name is at this place.
    pub fn name_at(&self, at: Position) -> Option<&str> {
        self.names
            .iter()
            .find(|(area, _)| area.contains(at))
            .map(|(_, name)| name.as_str())
    }

    /// Draws the galaxy. Returns when it needs to be drawn again because it
    /// moves.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) -> Option<Duration> {
        self.names.clear();
        if area.height < 4 || area.width < 20 {
            return None;
        }
        self.render_heading(area, buf, scene);
        let plot = Rect {
            y: area.y + 1,
            height: area.height - 2,
            ..area
        };
        let Scene {
            session,
            batch,
            playing,
            view,
            look,
            ..
        } = *scene;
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
            return None;
        }

        // Older picks may have been chosen on another version of the map.
        let current = self.version == Some(session.version);
        let star = |pick: &GxPick| pick.star.filter(|star| current && *star < self.stars.len());
        let picks: Vec<Option<usize>> = batch.iter().map(|pick| star(pick)).collect();
        let center = batch
            .iter()
            .zip(&picks)
            .find_map(|(pick, star)| star.filter(|_| Some(pick.id) == playing));
        let part = self.advance(scene, center, &picks);
        let window = Window::blend(self.windows[0], self.windows[1], part);

        let mut dots = Dots::new(plot, window);
        self.paint(plot, buf, &mut dots, window, scene, part);
        let seen: Vec<_> = picks
            .iter()
            .map(|star| star.and_then(|star| self.now[star]))
            .collect();
        // The songs that play one after another are a constellation.
        for pair in seen.windows(2) {
            if let [Some(a), Some(b)] = pair {
                dots.line(*a, *b, look.text.fg.unwrap_or_default(), f64::MAX);
            }
        }
        dots.render(buf);

        let mut taken = Taken::default();
        render_picks(
            plot,
            buf,
            batch.iter().zip(&seen),
            window,
            scene,
            &mut taken,
        );
        self.render_labels(plot, buf, window, scene, &mut taken);
        let flying = self.since.is_some();
        if !flying {
            self.render_scale(area, buf, scene);
        }
        if flying {
            Some(FRAME)
        } else if view.style == Style::Depth && scene.lively {
            Some(SLOW_FRAME)
        } else {
            None
        }
    }

    /// Move everything to where it is now. Returns how much of the flight is
    /// over, from 0 to 1.
    fn advance(
        &mut self,
        scene: &Scene<'_>,
        center: Option<usize>,
        picks: &[Option<usize>],
    ) -> f64 {
        let view = scene.view;
        let shown = Shown {
            view,
            center: center.filter(|_| view.style == Style::Orbit),
        };
        let first = self.shown.is_none();
        let mut depart = false;
        if self.shown != Some(shown) {
            self.goal = places(&self.stars, view, center, &self.arms);
            self.shown = Some(shown);
            depart = true;
        }
        let window = if view.style == Style::Closeup {
            let place = |star: &Option<usize>| star.and_then(|star| self.goal[star]);
            Window::around(picks.iter().filter_map(place))
        } else {
            Window::ALL
        };
        let before = self.part(scene.now);
        if depart || window != self.windows[1] {
            self.windows = [
                Window::blend(self.windows[0], self.windows[1], before),
                window,
            ];
            self.from = std::mem::take(&mut self.now);
            self.since = Some(scene.now);
        }
        if first {
            self.since = None;
        }

        // It rests while nothing plays.
        if view.style == Style::Depth {
            if scene.lively
                && let Some(last) = self.turned
            {
                let time = scene.now.duration_since(last).as_secs_f64().min(0.5);
                self.angle = (self.angle + time * TURNING) % std::f64::consts::TAU;
            }
            self.turned = Some(scene.now);
            let seen = |star| turned(star, view, self.angle);
            let seen: Vec<_> = self.stars.iter().map(seen).collect();
            self.goal = seen.iter().map(|star| Some(star.as_ref()?.0)).collect();
            self.near = seen
                .into_iter()
                .map(|star| star.map_or(0.0, |s| s.1))
                .collect();
        } else {
            self.turned = None;
        }

        let part = self.part(scene.now);
        if part >= 1.0 {
            self.since = None;
            self.now.clone_from(&self.goal);
            return 1.0;
        }
        self.now = self
            .from
            .iter()
            .zip(&self.goal)
            .map(|places| match places {
                (Some(from), Some(to)) => Some((
                    from.0 + (to.0 - from.0) * part,
                    from.1 + (to.1 - from.1) * part,
                )),
                (Some(from), None) if part < 0.5 => Some(*from),
                (None, Some(to)) if part >= 0.5 => Some(*to),
                _ => None,
            })
            .collect();
        part
    }

    fn part(&self, now: Instant) -> f64 {
        let Some(since) = self.since else { return 1.0 };
        let part = now.duration_since(since).as_secs_f64() / FLIGHT.as_secs_f64();
        if part >= 1.0 {
            return 1.0;
        }
        // Slow at both ends.
        part * part * (3.0 - 2.0 * part)
    }

    fn render_heading(&self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) {
        let Scene {
            session,
            view,
            look,
            ..
        } = *scene;
        if self.stars.is_empty() {
            return;
        }
        // The other maps use light for something else.
        let legend: &[_] = match view.style {
            Style::Contours | Style::Depth | Style::Light => &[],
            _ => &[("● heard", look.heard), ("● new", look.new)],
        };
        let width: usize = legend.iter().map(|(text, _)| text.width() + 2).sum();
        let left = usize::from(area.width).saturating_sub(width);
        let mut x = area.x + left as u16;
        for (text, color) in legend {
            buf.set_string(x + 2, area.y, text, look.dim);
            buf[(x + 2, area.y)].set_fg(*color);
            x += 2 + text.width() as u16;
        }
        let (text, style) = match (&session.working, &session.problem) {
            (Some(working), _) => (format!("{working}..."), look.dim),
            (None, Some(problem)) => (problem.clone(), look.strong),
            (None, None) => (view.title(), look.dim),
        };
        put(buf, area, 0, fit(&text, left).trim_end(), style);
    }

    /// Where the name of a region is on this map: in the middle of its songs.
    fn label_place(&self, region: usize, view: View) -> Option<Point> {
        let label = &self.labels[region];
        match (view.style, view.across, view.up) {
            (Style::Spiral, _, Dimension::Sound) if self.since.is_none() => {
                let turn = self.arms[region] as f64 / self.arms.len() as f64;
                return Some(on_arm(turn, 0.8));
            }
            (
                Style::Nebula | Style::Stars | Style::Contours | Style::Countries | Style::Closeup,
                Dimension::Sound,
                Dimension::Sound,
            ) if self.since.is_none() => return Some(label.at),
            _ => {}
        }
        // Regions are where you listened to them, not where new songs wait.
        let by_time = [view.across, view.up].contains(&Dimension::Listened);
        let places: Vec<Point> = label
            .near
            .iter()
            .filter(|star| !by_time || self.stars[**star].heard)
            .filter_map(|star| self.now[*star])
            .collect();
        let count = places.len() as f64;
        (!places.is_empty()).then(|| {
            (
                places.iter().map(|at| at.0).sum::<f64>() / count,
                places.iter().map(|at| at.1).sum::<f64>() / count,
            )
        })
    }

    fn render_labels(
        &mut self,
        plot: Rect,
        buf: &mut Buffer,
        window: Window,
        scene: &Scene<'_>,
        taken: &mut Taken,
    ) {
        let look = scene.look;
        let sounds = scene
            .session
            .inputs
            .get("sound")
            .cloned()
            .unwrap_or_default();
        for region in 0..self.labels.len() {
            let place = self.label_place(region, scene.view);
            let Some(at) = place.and_then(|at| window.cell(at, plot)) else {
                continue;
            };
            let name = &self.labels[region].name;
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
            let style = if has(&sounds, name) {
                look.strong
            } else {
                look.text
            };
            put(buf, area, 0, &format!(" {name} "), style);
            self.names.push((area, name.clone()));
        }
    }

    fn render_scale(&self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) {
        let Scene { view, look, .. } = *scene;
        let bottom = area.height - 1;
        if !view.style.is_flat() {
            // From the middle to the rim, or from dark to light.
            let mut ends = match (view.style, view.across) {
                (Style::Spiral, Dimension::Sound) => Dimension::Listened.scale(&self.scales),
                (Style::Spiral, across) => across.scale(&self.scales),
                (Style::Light, _) => view.extra().scale(&self.scales),
                _ => Vec::new(),
            };
            if let (Some(low), Some(high)) = (ends.pop(), ends.drain(..).next()) {
                let text = if view.style == Style::Light {
                    format!("○ {high}   ● {low}")
                } else {
                    format!("● {low}   ○ {high}")
                };
                let pad = usize::from(area.width).saturating_sub(text.width()) / 2;
                put(buf, area, bottom, &format!("{:pad$}{text}", ""), look.dim);
            }
            return;
        }
        if view.style == Style::Closeup {
            return;
        }
        self.render_across(area, buf, view.across, look);
        let up = view.up.scale(&self.scales);
        if let (Some(low), Some(high)) = (up.first(), up.last()) {
            for (y, text) in [(1, high), (area.height.saturating_sub(2), low)] {
                put(buf, area, y, text, look.dim);
            }
        }
    }

    fn render_across(&self, area: Rect, buf: &mut Buffer, across: Dimension, look: &Look) {
        let values = across.scale(&self.scales);
        if values.is_empty() {
            return;
        }
        let bottom = area.bottom() - 1;
        let mut free = area.x;
        let mut write = |place: f64, text: &str| {
            let width = text.width() as u16;
            let (part, _) = Window::ALL.part((place, 0.0));
            let x = area.x + (part * f64::from(area.width)) as u16;
            let x = x
                .saturating_sub(width / 2)
                .clamp(area.x, area.right().saturating_sub(width).max(area.x));
            if x >= free {
                buf.set_stringn(x, bottom, text, width.into(), look.dim);
                free = x + width + 2;
            }
        };
        let last = (values.len() - 1).max(1) as f64;
        for (index, value) in values.iter().enumerate() {
            let rank = index as f64 / last * 2.0 - 1.0;
            let place = if across == Dimension::Listened {
                along_time(rank)
            } else {
                rank
            };
            write(place, value);
        }
        if across == Dimension::Listened {
            write(never_heard(), "never heard");
        }
    }
}

/// The songs of a batch, and the title of the one that plays.
fn render_picks<'a>(
    plot: Rect,
    buf: &mut Buffer,
    batch: impl Iterator<Item = (&'a &'a GxPick, &'a Option<Point>)>,
    window: Window,
    scene: &Scene<'_>,
    taken: &mut Taken,
) {
    let look = scene.look;
    // These are about the songs around you.
    let titles = matches!(scene.view.style, Style::Closeup | Style::Orbit);
    let mut batch: Vec<_> = batch.collect();
    // The title goes first, so that it finds room.
    batch.sort_by_key(|(pick, _)| Some(pick.id) != scene.playing);
    for (pick, at) in batch {
        let Some(at) = at.and_then(|at| window.cell(at, plot)) else {
            continue;
        };
        let title = fit(&pick.title, 28);
        let title = title.trim_end();
        let playing = Some(pick.id) == scene.playing;
        let text = if playing {
            format!(" {title} ")
        } else if titles {
            format!("● {title}")
        } else {
            "●".to_owned()
        };
        let width = text.width() as u16;
        if width > plot.width {
            continue;
        }
        let mut x = at.x.min(plot.right() - width);
        if playing && scene.view.style == Style::Orbit {
            x = at.x.saturating_sub(width / 2).max(plot.x);
        }
        if let Some(area) = taken.near(Rect::new(x, at.y, width, 1), plot) {
            let style = if playing { look.selected } else { look.text };
            put(buf, area, 0, &text, style);
            if !playing {
                put(buf, area, 0, "●", look.strong);
            }
        }
    }
}

/// Is this one of the names in a list with commas?
pub fn has(list: &str, name: &str) -> bool {
    list.split([',', ';'])
        .any(|item| item.trim().eq_ignore_ascii_case(name))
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
            (0, -2),
            (0, 2),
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
