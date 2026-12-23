//! How every kind of map looks.
use ratatui::{buffer::Buffer, layout::Rect, style::Color};

use super::{
    Map, Scene, View,
    dots::{Crowd, Dots, Window},
    layout::{Point, Star, Style},
};
use crate::ui::panes::gx::look::{Look, mix};

impl Map {
    /// Everything below the names. `part` is how much of the flight is over.
    pub(super) fn paint(
        &self,
        plot: Rect,
        buf: &mut Buffer,
        dots: &mut Dots,
        window: Window,
        scene: &Scene<'_>,
        part: f64,
    ) {
        let look = scene.look;
        match scene.view.style {
            // Their shapes need stars that are in place.
            Style::Contours if part >= 1.0 => self.contours(dots, window, look),
            Style::Countries if part >= 1.0 => self.countries(dots, window, scene.view, look),
            Style::Nebula | Style::Spiral => self.nebula(plot, buf, dots, window, look),
            Style::Depth => self.each(dots, look, |index, star| {
                let near = self.near.get(index).copied().unwrap_or(0.0);
                let far = if star.heard { look.new } else { look.outside };
                let color = mix(far, look.bright, (near - 0.25) * 1.6);
                (color, near)
            }),
            Style::Light => {
                let dimension = scene.view.extra();
                self.each(dots, look, |_, star| {
                    let rank = star.rank(dimension).unwrap_or(0.0);
                    (look.shade(rank), rank)
                });
            }
            _ => {
                if scene.view.style == Style::Orbit && part >= 1.0 {
                    rings(dots, look);
                }
                self.each(dots, look, |_, star| {
                    if star.heard {
                        (look.heard, 1.0)
                    } else {
                        (look.new, 0.0)
                    }
                });
            }
        }
    }

    /// The stars on the map. Those that do not fit what is typed are below
    /// all others.
    fn each(&self, dots: &mut Dots, look: &Look, paint: impl Fn(usize, &Star) -> (Color, f64)) {
        for (index, (star, at)) in self.stars.iter().zip(&self.now).enumerate() {
            let Some(at) = at else { continue };
            if star.fits {
                let (color, rank) = paint(index, star);
                dots.star(*at, color, rank);
            } else {
                dots.star(*at, look.outside, -1.0);
            }
        }
    }

    fn fitting(&self) -> impl Iterator<Item = Point> {
        self.stars
            .iter()
            .zip(&self.now)
            .filter(|(star, _)| star.fits)
            .filter_map(|(_, at)| *at)
    }

    /// Light gathers where many songs are.
    fn nebula(&self, plot: Rect, buf: &mut Buffer, dots: &mut Dots, window: Window, look: &Look) {
        let size = (usize::from(plot.width), usize::from(plot.height));
        let crowd = Crowd::new(self.fitting(), window, size, (2.2, 1.1));
        // Without a known background there is nothing to make lighter.
        if let Some(dark) = look.background {
            for y in 0..plot.height {
                for x in 0..plot.width {
                    let glow = crowd.at(x.into(), y.into()).clamp(0.0, 1.0).powf(0.7);
                    if glow > 0.03 {
                        buf[(plot.x + x, plot.y + y)].set_bg(mix(dark, look.bright, glow * 0.19));
                    }
                }
            }
        }
        self.each(dots, look, |index, star| {
            let at = self.now[index].unwrap_or_default();
            let glow = crowd.near(at, window).min(1.0);
            if star.heard {
                (mix(look.new, look.bright, 0.25 + glow * 0.75), 1.0)
            } else {
                (mix(look.outside, look.heard, 0.35 + glow * 0.4), 0.0)
            }
        });
    }

    /// Lines around places that are equally crowded.
    fn contours(&self, dots: &mut Dots, window: Window, look: &Look) {
        let (width, height) = dots.size();
        let crowd = Crowd::new(self.fitting(), window, (width, height), (4.0, 4.0));
        for (level, shade) in [
            (0.04, 0.05),
            (0.12, 0.2),
            (0.25, 0.4),
            (0.45, 0.65),
            (0.75, 1.0),
        ] {
            for y in 0..height {
                for x in 0..width {
                    if crowd.at(x, y) <= level {
                        continue;
                    }
                    let inside = x > 0
                        && y > 0
                        && [(x - 1, y), (x, y - 1), (x + 1, y), (x, y + 1)]
                            .iter()
                            .all(|(x, y)| *x < width && crowd.at(*x, *y) > level);
                    if !inside {
                        dots.fill(x, y, look.shade(shade), level);
                    }
                }
            }
        }
    }

    /// Every region is a country with a coast and borders.
    fn countries(&self, dots: &mut Dots, window: Window, view: View, look: &Look) {
        let (width, height) = dots.size();
        let crowd = Crowd::new(self.fitting(), window, (width, height), (5.2, 5.2));
        let capitals: Vec<Option<Point>> = (0..self.labels.len())
            .map(|region| {
                let (x, y) = window.part(self.label_place(region, view)?);
                Some((x * width as f64, y * height as f64))
            })
            .collect();
        let owner = |x: usize, y: usize| {
            if crowd.at(x, y) < 0.06 {
                return None;
            }
            let far = |at: &Option<Point>| {
                at.map_or(f64::MAX, |at| {
                    (at.0 - x as f64).powi(2) + (at.1 - y as f64).powi(2)
                })
            };
            (0..capitals.len()).min_by(|a, b| far(&capitals[*a]).total_cmp(&far(&capitals[*b])))
        };
        let mut above: Vec<Option<usize>> = Vec::new();
        for y in 0..height {
            let row: Vec<_> = (0..width).map(|x| owner(x, y)).collect();
            for x in 0..width {
                // There is sea around the map.
                let edge = y == 0 || x + 1 == width || y + 1 == height;
                let others = [
                    Some(if x > 0 { row[x - 1] } else { None }),
                    above.get(x).copied(),
                    edge.then_some(None),
                ];
                for other in others.into_iter().flatten().filter(|o| *o != row[x]) {
                    if other.is_none() || row[x].is_none() {
                        dots.fill(x, y, look.shade(0.45), 2.0);
                    } else if (x + y) % 2 == 0 {
                        dots.fill(x, y, look.shade(0.15), 2.0);
                    }
                }
            }
            above = row;
        }
        self.each(dots, look, |_, star| {
            if star.heard {
                (look.heard, 1.0)
            } else {
                (look.new, 0.0)
            }
        });
    }
}

/// Around the song in the middle.
fn rings(dots: &mut Dots, look: &Look) {
    for ring in 1..=4 {
        let far = f64::from(ring) / 4.0;
        for step in 0..ring * 60 {
            let angle = f64::from(step) / f64::from(ring * 60) * std::f64::consts::TAU;
            let at = (far * angle.cos(), far * angle.sin());
            dots.star(at, look.outside, -2.0);
        }
    }
}
