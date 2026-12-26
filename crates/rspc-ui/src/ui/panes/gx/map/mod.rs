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
/// So many times faster it turns while the player looks for songs.
const HURRY: f64 = 7.0;
/// Seconds to get most of the way to another speed.
const EASE: f64 = 0.5;
/// Meanwhile a ring of light goes out from the middle every so many seconds,
/// and is this wide.
const WAVE: f64 = 1.7;
const WAVE_WIDTH: f64 = 0.13;
/// Without a map there is dust, which takes about so many seconds to gather.
const DUST: usize = 1400;
const GATHERING: f64 = 2.2;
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
    /// How fast it turns: 1 while music plays, and more during a search.
    pace: f64,
    /// Since when it does not rest, for the waves.
    waiting: Option<Instant>,
    /// Since when there is only dust.
    dust: Option<Instant>,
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
            pace: 0.0,
            waiting: None,
            dust: None,
            names: Vec::new(),
            area: Rect::default(),
        }
    }

    pub fn load(&mut self, map: GxStars) {
        self.version = Some(map.version);
        self.data = map;
        // These stars are others, so they cannot fly. Only dust becomes them.
        let dust = self.dust.take().and(self.turned);
        self.flight = dust.filter(|_| !self.seen.is_empty()).map(|now| {
            let from = self.seen.iter().copied().cycle();
            (now, from.take(self.data.stars.len()).collect())
        });
        self.arrange();
    }

    /// A galaxy of nobody's songs, for as long as there is no map.
    fn gather(&mut self, now: Instant) {
        self.dust = Some(now);
        self.stars = (0..DUST)
            .map(|index| {
                let part = |by: f64| (index as f64 * by).fract();
                Star {
                    spot: Spot::new(
                        (part(0.618_034), index as f64 / DUST as f64),
                        part(0.754_878) * 2.0 - 1.0,
                        None,
                    ),
                    heard: index % 9 == 0,
                    fits: true,
                }
            })
            .collect();
        self.seen.clear();
    }

    /// Give every star its place in this view.
    fn arrange(&mut self) {
        self.names.clear();
        let regions = self.data.regions.get(self.view.id());
        let regions = regions.map_or(&[][..], Vec::as_slice);
        // Genres are where their songs are. Everything else has sections.
        let sections = (self.view != View::Genre && !regions.is_empty()).then_some(regions.len());
        let stars = &self.data.stars;
        self.stars = (unroll(stars.iter().map(|star| [star[0], star[1]])).into_iter())
            .zip(stars)
            .enumerate()
            .map(|(index, (at, star))| {
                let region = usize::try_from(star[FIRST_VIEW + self.view as usize])
                    .ok()
                    .filter(|&index| index < regions.len());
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
        if area.height < 4 || area.width < 20 {
            self.area = Rect::default();
            return None;
        }
        self.area = area;
        let Scene { session, look, .. } = *scene;
        // The galaxy itself shows that a search goes on.
        let problem = session.problem.as_ref().filter(|_| !session.busy);
        let empty = self.stars.is_empty() || self.dust.is_some();
        let busy = session.busy || empty && session.problem.is_none();
        if empty && !busy {
            let text = problem.map_or("", String::as_str);
            write(area, buf, area.height / 2, text, look.dim);
            self.stars.clear();
            self.dust = None;
            return None;
        }
        if self.stars.is_empty() {
            self.gather(scene.now);
        }
        if self.view != scene.view && self.dust.is_none() {
            self.view = scene.view;
            self.flight = Some((scene.now, std::mem::take(&mut self.seen)));
            self.arrange();
        }
        self.turn(scene, busy);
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
        self.paint(area, buf, &mut dots, scene, playing);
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
        let message = problem.map(|text| write(area, buf, area.height - 1, text, look.text));
        // Names that move would be in the way.
        if busy || self.flight.is_some() || self.pace > 1.0 {
            return Some(FLIGHT_FRAME);
        }
        if !scene.lively {
            self.render_names(area, buf, scene, message);
        }
        scene.lively.then_some(FRAME)
    }

    /// Turn on. It rests while nothing plays and nobody waits for songs.
    fn turn(&mut self, scene: &Scene<'_>, busy: bool) {
        let time = self.turned.map_or(0.0, |last| {
            scene.now.duration_since(last).as_secs_f64().min(0.5)
        });
        self.turned = Some(scene.now);
        let usual = f64::from(u8::from(scene.lively));
        let wanted = if busy { HURRY } else { usual };
        self.pace += (wanted - self.pace) * (1.0 - (-time / EASE).exp());
        // There is no need to see the last bit of it.
        if !busy && self.pace < 1.2 {
            self.pace = usual;
        }
        if self.pace <= 1.0 {
            self.waiting = None;
        } else if self.waiting.is_none() {
            self.waiting = Some(scene.now);
        }
        self.angle = (self.angle + time * TURNING * self.pace) % std::f64::consts::TAU;
        if self.pace > 0.0 || self.seen.is_empty() || self.flight.is_some() {
            let camera = Camera::new(self.angle);
            let left = self.left(scene.now);
            self.seen.clear();
            self.seen.extend(
                self.stars
                    .iter()
                    .map(|star| star.spot.coming(left).seen(&camera)),
            );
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

    /// The part of its way that the dust still has to go.
    fn left(&self, now: Instant) -> f64 {
        self.dust.map_or(0.0, |since| {
            let time = now.duration_since(since).as_secs_f64();
            (-time / GATHERING).exp()
        })
    }

    /// How much of the light that goes out from the middle is this far away.
    fn wave(&self, now: Instant) -> impl Fn(f64) -> f64 + use<> {
        let time = self
            .waiting
            .map_or(0.0, |since| now.duration_since(since).as_secs_f64() / WAVE);
        let strength = ((self.pace - 1.0) / (HURRY - 1.0)).clamp(0.0, 1.0);
        // It leaves the galaxy before the next one begins.
        let ring = time.fract() * (1.0 + 4.0 * WAVE_WIDTH) - WAVE_WIDTH;
        move |far| {
            let light = (-((far - ring) / WAVE_WIDTH).powi(2)).exp();
            step(strength * light, 8)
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
        scene: &Scene<'_>,
        playing: Option<Position>,
    ) {
        let look = scene.look;
        let wave = self.wave(scene.now);
        // Dust comes out of the dark.
        let shine = 1.0 - self.left(scene.now);
        let size = (usize::from(area.width), usize::from(area.height));
        let fitting = (self.stars.iter().zip(&self.seen))
            .filter(|(star, _)| star.fits)
            .map(|(_, (at, _))| *at);
        let crowd = Crowd::new(fitting, size, (3.0, 1.5));
        let light = |at: Position| {
            let glow = crowd.at((at.x - area.x).into(), (at.y - area.y).into());
            let glow = 0.19 * shine * step(glow.clamp(0.0, 1.0).powf(0.7), 12);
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
            let lit = wave(star.spot.far());
            if !star.fits {
                dots.star(*at, faint(*at, 0.12 + 0.6 * lit), lit);
                continue;
            }
            // What is far away is darker.
            let glow = step(crowd.near(*at).min(1.0) * (0.45 + near * 0.75), 8);
            let (color, weight) = if star.heard {
                let part = 0.25 + rare + glow * (0.75 - rare);
                (mix(look.new, look.bright, part), 2.0)
            } else {
                let part = 0.35 + rare + glow * 0.35;
                (mix(look.outside, look.heard, part), 1.0)
            };
            let color = mix(color, look.bright, 0.8 * lit);
            let color = mix(look.outside, color, shine);
            dots.star(*at, color, weight + lit);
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
