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
/// Plastic-constant stride for deterministic star subsampling, uncorrelated with Z-height.
const SUBSAMPLE_STRIDE: f64 = 0.754_877_666;
/// Brightness curves for background glow, halo falloff, depth shading and pulses.
const GLOW_GAMMA: f64 = 0.7;
const HALO_FALLOFF: f64 = 1.5;
const SPARSE_BOOST: f64 = 0.3;
const FAINT_BASE: f64 = 0.12;
const FAINT_PULSE: f64 = 0.6;
const DEPTH_BASE: f64 = 0.45;
const DEPTH_RANGE: f64 = 0.75;
const HEARD_BASE: f64 = 0.25;
const UNHEARD_BASE: f64 = 0.35;
const UNHEARD_RANGE: f64 = 0.35;
const PULSE_BRIGHTEN: f64 = 0.8;
const DEPTH_TIEBREAKER: f64 = 0.01;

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

/// Reusable scratch buffers for painting frames without per-frame allocations.
#[derive(Debug, Default)]
pub struct PaintBuffers {
    density: Density,
    background: Vec<Color>,
    pub dots: Dots,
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
    pub fn paint(&self, area: Rect, buf: &mut Buffer, buffers: &mut PaintBuffers) {
        let size = (usize::from(area.width), usize::from(area.height));
        let matching = (self.stars.iter().zip(self.projected))
            .filter(|(star, _)| star.matches)
            .map(|(_, projected)| projected.at);
        buffers.density.compute(matching, size, (3.0, 1.5));
        // Without a known background color there is nothing to brighten.
        buffers.background.clear();
        if let Some(color) = self.styles.background {
            self.fill_background(color, area, &buffers.density, &mut buffers.background);
        }
        for (at, color) in area.positions().zip(&buffers.background) {
            if Some(*color) != self.styles.background {
                buf[at].set_bg(*color);
            }
        }
        self.fill_dots(
            area,
            &buffers.background,
            &buffers.density,
            &mut buffers.dots,
        );
        buffers.dots.render(buf);
    }

    fn fill_background(&self, dark: Color, area: Rect, density: &Density, out: &mut Vec<Color>) {
        out.extend(area.positions().map(|at| {
            let density = density.at_cell((at.x - area.x).into(), (at.y - area.y).into());
            let glow = if density == 0.0 {
                0.0
            } else {
                let glow = density.clamp(0.0, 1.0).powf(GLOW_GAMMA);
                GLOW_STRENGTH * self.brightness * quantize(glow, BACKGROUND_SHADES)
            };
            let halo = self.halo(at);
            let light = glow + halo * (1.0 - glow);
            if light == 0.0 {
                dark
            } else {
                mix(dark, self.styles.bright, light)
            }
        }));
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
        let light = (1.0 - x.hypot(y) / HALO_RADIUS).max(0.0).powf(HALO_FALLOFF);
        HALO_STRENGTH * quantize(light, BACKGROUND_SHADES)
    }

    fn fill_dots(&self, area: Rect, background: &[Color], density: &Density, dots: &mut Dots) {
        let matching = self.stars.iter().filter(|star| star.matches).count();
        // The fewer songs match, the brighter each one is.
        let boost = SPARSE_BOOST * (1.0 - matching as f64 / self.stars.len().max(1) as f64);
        let max_dots = MAX_FILLED * (area.width as usize * area.height as usize * 8) as f64;
        let share = |stars: usize| max_dots / stars.max(1) as f64;
        let matching_share = share(matching);
        let other_share = share(self.stars.len() - matching);

        dots.reset(area);
        for (index, (star, projected)) in self.stars.iter().zip(self.projected).enumerate() {
            let share = if star.matches {
                matching_share
            } else {
                other_share
            };
            if scatter(index, SUBSAMPLE_STRIDE) >= share {
                continue;
            }
            let Projection { at, nearness } = *projected;
            let pulse =
                (self.pulse.as_ref()).map_or(0.0, |pulse| pulse.light_at(star.position.radius()));
            if !star.matches {
                let color =
                    self.faint_color(at, area, background, FAINT_BASE + FAINT_PULSE * pulse);
                dots.draw(index, at, color, pulse + nearness * DEPTH_TIEBREAKER);
                continue;
            }
            // Stars in the distance are darker.
            let light = density.at(at).min(1.0) * (DEPTH_BASE + nearness * DEPTH_RANGE);
            let color = self.star_color(star, quantize(light, STAR_SHADES), boost, pulse);
            // Known songs win over new ones in the same cell.
            let priority = if star.heard { 2.0 } else { 1.0 };
            dots.draw(
                index,
                at,
                color,
                priority + pulse + nearness * DEPTH_TIEBREAKER,
            );
        }
    }

    fn star_color(&self, star: &Star, light: f64, boost: f64, pulse: f64) -> Color {
        let styles = self.styles;
        let color = if star.heard {
            let part = HEARD_BASE + boost + light * (1.0 - HEARD_BASE - boost);
            mix(styles.new, styles.bright, part)
        } else {
            let part = UNHEARD_BASE + boost + light * UNHEARD_RANGE;
            mix(styles.other, styles.heard, part)
        };
        let color = if pulse > 0.0 {
            mix(color, styles.bright, PULSE_BRIGHTEN * pulse)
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
