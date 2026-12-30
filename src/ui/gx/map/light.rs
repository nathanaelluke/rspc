//! Colors the stars and the light behind them.
use ratatui::{buffer::Buffer, layout::Rect, style::Color};

use super::{
    super::super::widgets::{BACKGROUND, DIM, SOFT, WHITE},
    dots::{Density, Dots, Point, cell},
    scatter,
    spiral::{Projection, Star},
};

/// The strongest light behind crowded parts of the galaxy.
const GLOW_STRENGTH: f64 = 0.19;
/// The most dots to fill, as a share of all dots. More would hide the shape of
/// the galaxy, so the remaining stars only add to the light.
const MAX_FILLED: f64 = 0.13;
/// Shades of light. With fewer different colors, less has to be sent to the
/// terminal when things move.
const BACKGROUND_SHADES: u8 = 12;
const STAR_SHADES: u8 = 8;
/// Plastic-constant stride for deterministic star subsampling, uncorrelated with Z-height.
const SUBSAMPLE_STRIDE: f64 = 0.754_877_666;
/// Brightness curves for the glow and the depth of the stars.
const GLOW_GAMMA: f64 = 0.7;
const SPARSE_BOOST: f64 = 0.3;
const FAINT_BASE: f64 = 0.12;
const DEPTH_BASE: f64 = 0.45;
const DEPTH_RANGE: f64 = 0.75;
const HEARD_BASE: f64 = 0.25;
const UNHEARD_BASE: f64 = 0.35;
const UNHEARD_RANGE: f64 = 0.35;
const DEPTH_TIEBREAKER: f64 = 0.01;

/// Songs that do not match the text boxes.
const OTHER: Color = Color::from_u32(0x0025_2525);

/// Blend two colors. A part of 0 gives the first one, and 1 the second one.
fn mix(from: Color, to: Color, part: f64) -> Color {
    let (Color::Rgb(r, g, b), Color::Rgb(red, green, blue)) = (from, to) else {
        return to;
    };
    let part = part.clamp(0.0, 1.0);
    let mix = |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * part) as u8;
    Color::Rgb(mix(r, red), mix(g, green), mix(b, blue))
}

/// Round a value from 0 to 1 to the nearest shade.
fn quantize(value: f64, shades: u8) -> f64 {
    (value.clamp(0.0, 1.0) * f64::from(shades)).round() / f64::from(shades)
}

pub struct StarPainter<'a> {
    pub stars: &'a [Star],
    /// Where the stars are on the screen.
    pub projected: &'a [Projection],
}

impl StarPainter<'_> {
    /// Returns the visible stars.
    pub fn paint(&self, area: Rect, buf: &mut Buffer) -> Vec<usize> {
        let size = (usize::from(area.width), usize::from(area.height));
        let matching = (self.stars.iter().zip(self.projected))
            .filter(|(star, _)| star.matches)
            .map(|(_, projected)| projected.at);
        let density = Density::new(matching, size, (3.0, 1.5));
        let background = self.background(area, &density);
        for (at, color) in area.positions().zip(&background) {
            if *color != BACKGROUND {
                buf[at].set_bg(*color);
            }
        }
        let dots = self.dots(area, &background, &density);
        dots.render(buf);
        dots.visible_stars().collect()
    }

    fn background(&self, area: Rect, density: &Density) -> Vec<Color> {
        let light = area.positions().map(|at| {
            let density = density.at_cell((at.x - area.x).into(), (at.y - area.y).into());
            if density == 0.0 {
                return BACKGROUND;
            }
            let glow = density.clamp(0.0, 1.0).powf(GLOW_GAMMA);
            mix(
                BACKGROUND,
                WHITE,
                GLOW_STRENGTH * quantize(glow, BACKGROUND_SHADES),
            )
        });
        light.collect()
    }

    fn dots(&self, area: Rect, background: &[Color], density: &Density) -> Dots {
        let matching = self.stars.iter().filter(|star| star.matches).count();
        // The fewer songs match, the brighter each one is.
        let boost = SPARSE_BOOST * (1.0 - matching as f64 / self.stars.len().max(1) as f64);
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
            if scatter(index, SUBSAMPLE_STRIDE) >= share {
                continue;
            }
            let Projection { at, nearness } = *projected;
            if !star.matches {
                let color = faint_color(at, area, background);
                dots.draw(index, at, color, nearness * DEPTH_TIEBREAKER);
                continue;
            }
            // Stars in the distance are darker.
            let light = density.at(at).min(1.0) * (DEPTH_BASE + nearness * DEPTH_RANGE);
            let color = star_color(star, quantize(light, STAR_SHADES), boost);
            // Known songs win over new ones in the same cell.
            let priority = if star.heard { 2.0 } else { 1.0 };
            dots.draw(index, at, color, priority + nearness * DEPTH_TIEBREAKER);
        }
        dots
    }
}

fn star_color(star: &Star, light: f64, boost: f64) -> Color {
    if star.heard {
        let part = HEARD_BASE + boost + light * (1.0 - HEARD_BASE - boost);
        mix(DIM, WHITE, part)
    } else {
        let part = UNHEARD_BASE + boost + light * UNHEARD_RANGE;
        mix(OTHER, SOFT, part)
    }
}

/// The color of songs that do not match: a little brighter than the light behind
/// them.
fn faint_color(at: Point, area: Rect, background: &[Color]) -> Color {
    let index = cell(at, area).map(|at| {
        usize::from(at.y - area.y) * usize::from(area.width) + usize::from(at.x - area.x)
    });
    let behind = index.and_then(|index| background.get(index));
    behind.map_or(OTHER, |color| mix(*color, SOFT, FAINT_BASE))
}
