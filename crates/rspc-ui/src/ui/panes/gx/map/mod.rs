//! The galaxy: every song is a star on a spiral that slowly turns, next to those
//! that are similar.
mod dots;
mod spiral;

use std::time::{Duration, Instant};

use ratatui::{
    buffer::Buffer,
    layout::{Offset, Position, Rect},
    style::{Color, Style},
};
use unicode_width::UnicodeWidthStr;

use self::{
    dots::{Crowd, Dots, Point, cell, nearest, rows_between},
    spiral::{Camera, Spot, Star, unroll},
};
use super::look::{Look, fit, mix, put, step};
use crate::mpd::commands::gx::{GxPick, GxRegion, GxSession, GxStars};

/// Time between two pictures while it turns.
const FRAME: Duration = Duration::from_millis(100);
/// How long the stars fly to their places in another view.
const FLIGHT: Duration = Duration::from_millis(700);
const FLIGHT_FRAME: Duration = Duration::from_millis(50);
/// Radians in a second.
const TURNING: f64 = 0.12;
/// Where the regions begin in the numbers of a star.
const FIRST_VIEW: usize = 4;
/// How many rows a click may be away from a star.
const REACH: f64 = 3.0;
/// How far the light around the current song goes, in rows.
const HALO: f64 = 4.5;
/// The part of all dots that stars fill at most. Others only give light.
const FULL: f64 = 0.13;
/// So many stars next to a click say which region it is.
const VOTES: usize = 9;

#[derive(Debug)]
pub struct Map {
    pub version: Option<u64>,
    data: GxStars,
    view: View,
    stars: Vec<Star>,
    /// The regions of this view and where their names are.
    regions: Vec<(GxRegion, Spot)>,
    /// Where the stars are on the screen, and how near.
    seen: Vec<(Point, f64)>,
    /// Since when the stars fly, and from where.
    flight: Option<(Instant, Vec<(Point, f64)>)>,
    angle: f64,
    turned: Option<Instant>,
    /// Where the names are on the screen.
    names: Vec<(Rect, usize)>,
    area: Rect,
}

/// What the regions of the galaxy are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    Genre,
    Released,
    Plays,
    Listeners,
}

impl View {
    const ALL: [Self; 4] = [Self::Genre, Self::Released, Self::Plays, Self::Listeners];

    /// The same names as next to the boxes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Genre => "Genre",
            Self::Released => "Released",
            Self::Plays => "Song plays",
            Self::Listeners => "Artist listeners",
        }
    }

    /// Its name for the player.
    pub fn id(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Released => "released",
            Self::Plays => "plays",
            Self::Listeners => "listeners",
        }
    }

    pub fn step(self, forward: bool) -> Self {
        let count = Self::ALL.len();
        Self::ALL[(self as usize + if forward { 1 } else { count - 1 }) % count]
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
            data: GxStars::default(),
            view: View::default(),
            stars: Vec::new(),
            regions: Vec::new(),
            seen: Vec::new(),
            flight: None,
            angle: 0.75,
            turned: None,
            names: Vec::new(),
            area: Rect::default(),
        }
    }

    pub fn load(&mut self, map: GxStars) {
        self.version = Some(map.version);
        self.data = map;
        // These stars are others, so they cannot fly.
        self.flight = None;
        self.arrange();
    }

    /// Give every star its place in this view.
    fn arrange(&mut self) {
        let regions = self.data.regions.get(self.view.id());
        let regions = regions.map_or(&[][..], Vec::as_slice);
        // Genres are where their songs are. Everything else has sections.
        let sections = (self.view != View::Genre).then_some(regions.len());
        let stars = &self.data.stars;
        self.stars = (unroll(stars.iter().map(|star| [star[0], star[1]])).into_iter())
            .zip(stars)
            .enumerate()
            .map(|(index, (at, star))| {
                let region = usize::try_from(star[FIRST_VIEW + self.view as usize]).ok();
                // Always the same for a song.
                let above = (index as f64 * 0.618).fract() * 2.0 - 1.0;
                Star {
                    spot: Spot::new(at, above, region.zip(sections)),
                    heard: star[2] != 0,
                    fits: star[3] != 0,
                }
            })
            .collect();
        self.regions = (regions.iter().enumerate())
            .map(|(index, region)| {
                let own = self.stars.iter().zip(stars).filter(|(_, star)| {
                    usize::try_from(star[FIRST_VIEW + self.view as usize]) == Ok(index)
                });
                (
                    region.clone(),
                    Spot::outside(own.map(|(star, _)| star.spot)),
                )
            })
            .collect();
        self.seen.clear();
    }

    /// The region whose name is at this place.
    pub fn name_at(&self, at: Position) -> Option<&GxRegion> {
        let (_, index) = self.names.iter().find(|(area, _)| area.contains(at))?;
        Some(&self.regions[*index].0)
    }

    /// The region that most stars next to this place belong to. Its name is
    /// empty in a galaxy without regions.
    pub fn region_at(&self, at: Position) -> Option<&str> {
        if !self.area.contains(at) {
            return None;
        }
        let view = FIRST_VIEW + self.view as usize;
        let mut near: Vec<(f64, i32)> = (self.seen.iter().zip(&self.data.stars))
            .map(|((place, _), star)| (rows_between(*place, at, self.area), star[view]))
            .filter(|(far, region)| *far <= REACH && (*region >= 0 || self.regions.is_empty()))
            .collect();
        near.sort_by(|a, b| a.0.total_cmp(&b.0));
        near.truncate(VOTES);
        let votes = |region: i32| near.iter().filter(|(_, other)| *other == region).count();
        // The nearest one wins a tie.
        let (_, region) = near.iter().rev().max_by_key(|(_, region)| votes(*region))?;
        let region = usize::try_from(*region)
            .ok()
            .and_then(|at| self.regions.get(at));
        Some(region.map_or("", |(region, _)| region.name.as_str()))
    }

    /// Draws the galaxy. Returns when it needs to be drawn again because it
    /// moves.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer, scene: &Scene<'_>) -> Option<Duration> {
        self.names.clear();
        self.area = area;
        if area.height < 4 || area.width < 20 {
            return None;
        }
        let Scene { session, look, .. } = *scene;
        let news = match (&session.working, &session.problem) {
            (Some(working), _) => Some((working, look.dim)),
            (None, Some(problem)) => Some((problem, look.text)),
            (None, None) => None,
        };
        if self.stars.is_empty() {
            let text = news.map_or("Getting ready", |(text, _)| text);
            write(area, buf, area.height / 2, text, look.dim);
            return None;
        }
        if self.view != scene.view {
            self.view = scene.view;
            self.flight = Some((scene.now, std::mem::take(&mut self.seen)));
            self.arrange();
        }
        self.turn(scene);
        // Older picks may have been chosen on another version of the map.
        let current = self.version == Some(session.version);
        let picks: Vec<(&GxPick, Point)> = (scene.batch.iter())
            .filter_map(|pick| {
                let star = pick.star.filter(|_| current)?;
                Some((*pick, self.seen.get(star)?.0))
            })
            .collect();

        let playing = (picks.iter())
            .find(|(pick, _)| Some(pick.id) == scene.playing)
            .and_then(|(_, at)| cell(*at, area));
        let mut dots = Dots::new(area);
        self.paint(area, buf, &mut dots, look, playing);
        dots.render(buf);

        for (pick, at) in &picks {
            let playing = Some(pick.id) == scene.playing;
            if let Some(at) = cell(*at, area).filter(|_| !playing) {
                buf.set_string(at.x, at.y, "●", Style::new().fg(look.heard));
            }
        }
        // The song that plays is above all others.
        if let Some(at) = playing {
            buf.set_string(at.x, at.y, "●", look.strong);
        }
        let message = news.map(|(text, style)| write(area, buf, area.height - 1, text, style));
        // Names that move would be in the way.
        if self.flight.is_some() {
            return Some(FLIGHT_FRAME);
        }
        if !scene.lively {
            self.render_names(area, buf, scene, message);
        }
        scene.lively.then_some(FRAME)
    }

    /// Turn on. It rests while nothing plays.
    fn turn(&mut self, scene: &Scene<'_>) {
        if scene.lively
            && let Some(last) = self.turned
        {
            let time = scene.now.duration_since(last).as_secs_f64().min(0.5);
            self.angle = (self.angle + time * TURNING) % std::f64::consts::TAU;
        }
        self.turned = Some(scene.now);
        if scene.lively || self.seen.is_empty() || self.flight.is_some() {
            let camera = Camera::new(self.angle);
            self.seen.clear();
            self.seen
                .extend(self.stars.iter().map(|star| star.spot.seen(&camera)));
        }
        let Some((since, from)) = &self.flight else {
            return;
        };
        let time = scene.now.duration_since(*since).as_secs_f64() / FLIGHT.as_secs_f64();
        if time >= 1.0 {
            self.flight = None;
            return;
        }
        // Slow at both ends.
        let part = time * time * (3.0 - 2.0 * time);
        let between = |a: f64, b: f64| a + (b - a) * part;
        for ((to, near), (from, was)) in self.seen.iter_mut().zip(from) {
            *to = (between(from.0, to.0), between(from.1, to.1));
            *near = between(*was, *near);
        }
    }

    fn render_names(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        scene: &Scene<'_>,
        message: Option<Rect>,
    ) {
        let look = scene.look;
        let camera = Camera::new(self.angle);
        let mut taken: Vec<Rect> = message.into_iter().collect();
        for (index, (region, spot)) in self.regions.iter().enumerate() {
            let name = &region.name;
            let width = name.width() as u16;
            if width == 0 || width > area.width {
                continue;
            }
            let at = nearest(spot.seen(&camera).0, area);
            let x = at.x.saturating_sub(width / 2);
            let x = x.clamp(area.x, area.right() - width);
            // Names must not cover each other or read as one.
            let place = [0, -1, 1, -2, 2]
                .into_iter()
                .map(|y| Rect::new(x, at.y, width, 1).offset(Offset { x: 0, y }))
                .find(|place| {
                    let wide = Rect {
                        x: place.x.saturating_sub(1),
                        width: width + 2,
                        ..*place
                    };
                    area.intersection(*place) == *place
                        && !taken.iter().any(|other| other.intersects(wide))
                });
            if let Some(place) = place {
                let chosen = asked(scene.session, region);
                let style = if chosen { look.strong } else { look.dim };
                put(buf, place, 0, name, style);
                taken.push(place);
                self.names.push((place, index));
            }
        }
    }

    /// Everything below the names. Light gathers where many songs are, and
    /// around the song that plays.
    fn paint(
        &self,
        area: Rect,
        buf: &mut Buffer,
        dots: &mut Dots,
        look: &Look,
        playing: Option<Position>,
    ) {
        let size = (usize::from(area.width), usize::from(area.height));
        let fitting = (self.stars.iter().zip(&self.seen))
            .filter(|(star, _)| star.fits)
            .map(|(_, (at, _))| *at);
        let crowd = Crowd::new(fitting, size, (3.0, 1.5));
        let light = |at: Position| {
            let glow = crowd.at((at.x - area.x).into(), (at.y - area.y).into());
            let glow = 0.19 * step(glow.clamp(0.0, 1.0).powf(0.7), 12);
            let halo = playing.map_or(0.0, |song| {
                let (x, y) = (at.x.abs_diff(song.x), at.y.abs_diff(song.y));
                // A cell is twice as high as it is wide.
                let far = (f64::from(x) / 2.0).hypot(y.into());
                0.3 * step((1.0 - far / HALO).max(0.0).powf(1.5), 12)
            });
            glow + halo * (1.0 - glow)
        };
        // Without a known background there is nothing to make lighter.
        let behind: Vec<Color> = (look.background.iter())
            .flat_map(|dark| {
                let light = &light;
                (area.positions()).map(move |at| mix(*dark, look.bright, light(at)))
            })
            .collect();
        for (at, color) in area.positions().zip(&behind) {
            if Some(*color) != look.background {
                buf[at].set_bg(*color);
            }
        }
        // What is hardly seen must not be darker than the light behind it.
        let faint = |at: Point, part: f64| {
            let index = cell(at, area)
                .map(|at| usize::from(at.y - area.y) * size.0 + usize::from(at.x - area.x));
            let behind = index.and_then(|index| behind.get(index));
            behind.map_or(look.outside, |color| mix(*color, look.heard, part))
        };
        // Too many dots would hide the shape, so the others only give light.
        let room = FULL * (size.0 * size.1 * 8) as f64;
        let fitting = self.stars.iter().filter(|star| star.fits).count();
        // The fewer songs fit, the clearer each one is.
        let rare = 0.3 * (1.0 - fitting as f64 / self.stars.len().max(1) as f64);
        let part = |count: usize| room / count.max(1) as f64;
        let (fitting, others) = (part(fitting), part(self.stars.len() - fitting));
        for (index, (star, (at, near))) in self.stars.iter().zip(&self.seen).enumerate() {
            // Spread evenly, and always the same ones.
            let turn = (index as f64 * 0.618).fract();
            if turn >= if star.fits { fitting } else { others } {
                continue;
            }
            if !star.fits {
                dots.star(*at, faint(*at, 0.12), 0.0);
                continue;
            }
            // What is far away is darker.
            let glow = step(crowd.near(*at).min(1.0) * (0.45 + near * 0.75), 8);
            if star.heard {
                dots.star(
                    *at,
                    mix(look.new, look.bright, 0.25 + rare + glow * (0.75 - rare)),
                    2.0,
                );
            } else {
                dots.star(
                    *at,
                    mix(look.outside, look.heard, 0.35 + rare + glow * 0.35),
                    1.0,
                );
            }
        }
    }
}

/// Whether the boxes ask for this region already.
pub fn asked(session: &GxSession, region: &GxRegion) -> bool {
    let typed = session.inputs.get(&region.input).map_or("", String::as_str);
    if region.input == "sound" {
        has(typed, &region.text)
    } else {
        typed == region.text
    }
}

/// Is this one of the names in a list with commas?
pub fn has(list: &str, name: &str) -> bool {
    list.split([',', ';'])
        .any(|item| item.trim().eq_ignore_ascii_case(name))
}

/// A line of text in the middle.
fn write(area: Rect, buf: &mut Buffer, y: u16, text: &str, style: Style) -> Rect {
    let text = fit(text, text.width().min(area.width.into()));
    let width = text.width() as u16;
    let place = Rect::new(area.x + (area.width - width) / 2, area.y + y, width, 1);
    put(buf, place, 0, &text, style);
    place
}
