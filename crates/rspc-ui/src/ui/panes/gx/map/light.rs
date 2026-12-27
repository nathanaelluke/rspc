//! Colors the stars and the light behind them.
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Color,
};

use super::{
    super::styles::{GxStyles, mix},
    dots::{Density, Dots, Point, cell},
    scatter,
    spiral::{Projection, Star},
};

/// How far the light around the current song reaches, in rows, and its strength.
const HALO_RADIUS: f64 = 4.5;
const HALO_STRENGTH: f64 = 0.3;
/// The strongest light behind crowded parts of the galaxy.
const GLOW_STRENGTH: f64 = 0.19;
/// The most dots to fill, as a share of all dots. More would hide the shape of
/// the galaxy, so the remaining stars only add to the light.
const MAX_FILLED: f64 = 0.13;
/// Width of the ring of light during a search, compared to the galaxy.
const PULSE_WIDTH: f64 = 0.13;
/// Shades of light. With fewer different colors, less has to be sent to the
/// terminal when things move.
const BACKGROUND_SHADES: u8 = 12;
const STAR_SHADES: u8 = 8;

/// Round a value from 0 to 1 to the nearest shade.
fn quantize(value: f64, shades: u8) -> f64 {
    (value.clamp(0.0, 1.0) * f64::from(shades)).round() / f64::from(shades)
}

/// A ring of light that moves from the center outwards.
pub struct Pulse {
    radius: f64,
    strength: f64,
}

impl Pulse {
    /// `progress` goes from 0 to 1 for every ring.
    pub fn new(progress: f64, strength: f64) -> Self {
        Self {
            // Starts and ends where the ring is not visible.
            radius: progress * (1.0 + 4.0 * PULSE_WIDTH) - PULSE_WIDTH,
            strength: strength.clamp(0.0, 1.0),
        }
    }

    fn light_at(&self, radius: f64) -> f64 {
        let light = (-((radius - self.radius) / PULSE_WIDTH).powi(2)).exp();
        quantize(self.strength * light, STAR_SHADES)
    }
}

pub struct StarPainter<'a> {
    pub stars: &'a [Star],
    /// Where the stars are on the screen.
    pub projected: &'a [Projection],
    pub styles: &'a GxStyles,
    /// The cell of the current song.
    pub playing: Option<Position>,
    pub pulse: Option<Pulse>,
    /// Below 1 while the map is loading.
    pub brightness: f64,
}

impl StarPainter<'_> {
    pub fn paint(&self, area: Rect, buf: &mut Buffer) -> Dots {
        let size = (usize::from(area.width), usize::from(area.height));
        let matching = (self.stars.iter().zip(self.projected))
            .filter(|(star, _)| star.matches)
            .map(|(_, projected)| projected.at);
        let density = Density::new(matching, size, (3.0, 1.5));
        // Without a known background color there is nothing to brighten.
        let background: Vec<Color> = (self.styles.background)
            .map(|color| self.background(color, area, &density))
            .unwrap_or_default();
        for (at, color) in area.positions().zip(&background) {
            if Some(*color) != self.styles.background {
                buf[at].set_bg(*color);
            }
        }
        let dots = self.dots(area, &background, &density);
        dots.render(buf);
        dots
    }

    fn background(&self, dark: Color, area: Rect, density: &Density) -> Vec<Color> {
        area.positions()
            .map(|at| {
                let density = density.at_cell((at.x - area.x).into(), (at.y - area.y).into());
                let glow = if density == 0.0 {
                    0.0
                } else {
                    let glow = density.clamp(0.0, 1.0).powf(0.7);
                    GLOW_STRENGTH * self.brightness * quantize(glow, BACKGROUND_SHADES)
                };
                let halo = self.halo(at);
                let light = glow + halo * (1.0 - glow);
                if light == 0.0 {
                    dark
                } else {
                    mix(dark, self.styles.bright, light)
                }
            })
            .collect()
    }

    /// The light around the current song.
    fn halo(&self, at: Position) -> f64 {
        let Some(song) = self.playing else { return 0.0 };
        // A cell is twice as high as it is wide.
        let x = f64::from(at.x.abs_diff(song.x)) / 2.0;
        let y = f64::from(at.y.abs_diff(song.y));
        if x >= HALO_RADIUS || y >= HALO_RADIUS {
            return 0.0;
        }
        let light = (1.0 - x.hypot(y) / HALO_RADIUS).max(0.0).powf(1.5);
        HALO_STRENGTH * quantize(light, BACKGROUND_SHADES)
    }

    fn dots(&self, area: Rect, background: &[Color], density: &Density) -> Dots {
        let matching = self.stars.iter().filter(|star| star.matches).count();
        // The fewer songs match, the brighter each one is.
        let boost = 0.3 * (1.0 - matching as f64 / self.stars.len().max(1) as f64);
        let max_dots = MAX_FILLED * (area.width as usize * area.height as usize * 8) as f64;
        let share = |stars: usize| max_dots / stars.max(1) as f64;
        let matching_share = share(matching);
        let other_share = share(self.stars.len() - matching);

        let mut dots = Dots::new(area);
        for (index, (star, projected)) in self.stars.iter().zip(self.projected).enumerate() {
            let share = if star.matches {
                matching_share
            } else {
                other_share
            };
            if scatter(index, 0.618) >= share {
                continue;
            }
            let Projection { at, nearness } = *projected;
            let pulse =
                (self.pulse.as_ref()).map_or(0.0, |pulse| pulse.light_at(star.position.radius()));
            if !star.matches {
                let color = self.faint_color(at, area, background, 0.12 + 0.6 * pulse);
                dots.draw(index, at, color, pulse + nearness * 0.01);
                continue;
            }
            // Stars in the distance are darker.
            let light = density.at(at).min(1.0) * (0.45 + nearness * 0.75);
            let color = self.star_color(star, quantize(light, STAR_SHADES), boost, pulse);
            // Known songs win over new ones in the same cell.
            let priority = if star.heard { 2.0 } else { 1.0 };
            dots.draw(index, at, color, priority + pulse + nearness * 0.01);
        }
        dots
    }

    fn star_color(&self, star: &Star, light: f64, boost: f64, pulse: f64) -> Color {
        let styles = self.styles;
        let color = if star.heard {
            let part = 0.25 + boost + light * (0.75 - boost);
            mix(styles.new, styles.bright, part)
        } else {
            let part = 0.35 + boost + light * 0.35;
            mix(styles.other, styles.heard, part)
        };
        let color = if pulse > 0.0 {
            mix(color, styles.bright, 0.8 * pulse)
        } else {
            color
        };
        if self.brightness < 1.0 {
            mix(styles.other, color, self.brightness)
        } else {
            color
        }
    }

    /// The color of songs that do not match: a little brighter than the light behind
    /// them.
    fn faint_color(&self, at: Point, area: Rect, background: &[Color], part: f64) -> Color {
        let index = cell(at, area).map(|at| {
            usize::from(at.y - area.y) * usize::from(area.width) + usize::from(at.x - area.x)
        });
        let behind = index.and_then(|index| background.get(index));
        behind.map_or(self.styles.other, |color| {
            mix(*color, self.styles.heard, part)
        })
    }
}
