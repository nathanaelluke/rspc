//! Draws stars as Braille characters, which have 2 by 4 dots per cell. All dots of
//! a cell share one color, which is that of the star with the highest priority.
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Color,
};

pub type Point = (f64, f64);

/// The bit of every dot in a Braille character, by row and column.
const BRAILLE_BITS: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];
const FIRST_BRAILLE: u32 = 0x2800;

/// Convert a projected point to a part of the width and height, from the top left.
/// Points outside of 0 to 1 are not visible.
fn to_fraction((x, y): Point) -> Point {
    (0.5 + x / 2.1, 0.5 - y / 2.1)
}

fn is_visible((x, y): Point) -> bool {
    (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y)
}

/// Convert a fraction in `[0.0, 1.0)` into an in-bounds index `0..len`.
/// Guards against IEEE-754 rounding where `1.0_f64.next_down() * len as f64 == len as f64`.
fn scale_index(frac: f64, len: usize) -> usize {
    ((frac * len as f64) as usize).min(len - 1)
}

/// The distance between a point and the center of a cell, in rows.
pub fn distance_in_rows(point: Point, cell: Position, area: Rect) -> f64 {
    let (x, y) = to_fraction(point);
    let x = x * f64::from(area.width) - f64::from(cell.x - area.x) - 0.5;
    let y = y * f64::from(area.height) - f64::from(cell.y - area.y) - 0.5;
    // A cell is twice as high as it is wide.
    (x / 2.0).hypot(y)
}

/// The cell of a point. For points outside the area, the nearest one.
pub fn nearest_cell(point: Point, area: Rect) -> Position {
    let (x, y) = to_fraction(point);
    let clamped = |part: f64, size: u16| {
        let last = f64::from(size.saturating_sub(1));
        (part * f64::from(size)).clamp(0.0, last) as u16
    };
    Position {
        x: area.x + clamped(x, area.width),
        y: area.y + clamped(y, area.height),
    }
}

/// The cell of a point, if it is inside the area.
pub fn cell(point: Point, area: Rect) -> Option<Position> {
    let (x, y) = to_fraction(point);
    if !is_visible((x, y)) || area.is_empty() {
        return None;
    }
    Some(Position {
        x: area.x + scale_index(x, usize::from(area.width)) as u16,
        y: area.y + scale_index(y, usize::from(area.height)) as u16,
    })
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    /// The star that gave the cell its color.
    star: usize,
    bits: u8,
    priority: f64,
    color: Color,
}

#[derive(Debug, Default)]
pub struct Dots {
    area: Rect,
    cells: Vec<Cell>,
}

impl Dots {
    pub fn reset(&mut self, area: Rect) {
        let empty = Cell {
            star: 0,
            bits: 0,
            priority: f64::MIN,
            color: Color::Reset,
        };
        let len = usize::from(area.width) * usize::from(area.height);
        self.area = area;
        self.cells.clear();
        self.cells.resize(len, empty);
    }

    /// Draw a star as a single dot.
    pub fn draw(&mut self, star: usize, at: Point, color: Color, priority: f64) {
        let at = to_fraction(at);
        if !is_visible(at) || self.area.is_empty() {
            return;
        }
        let columns = usize::from(self.area.width);
        let rows = usize::from(self.area.height);
        let x = scale_index(at.0, columns * 2);
        let y = scale_index(at.1, rows * 4);
        let Some(cell) = self.cells.get_mut(y / 4 * columns + x / 2) else {
            return;
        };
        cell.bits |= BRAILLE_BITS[y % 4][x % 2];
        if priority >= cell.priority {
            cell.star = star;
            cell.priority = priority;
            cell.color = color;
        }
    }

    /// The star that gave each visible cell its color.
    pub fn visible_stars(&self) -> impl Iterator<Item = usize> + '_ {
        self.cells
            .iter()
            .filter(|cell| cell.bits != 0)
            .map(|cell| cell.star)
    }

    pub fn render(&self, buf: &mut Buffer) {
        for (at, cell) in self.area.positions().zip(&self.cells) {
            if cell.bits > 0 {
                let symbol = char::from_u32(FIRST_BRAILLE + u32::from(cell.bits));
                buf[at].set_char(symbol.unwrap_or(' ')).set_fg(cell.color);
            }
        }
    }
}

/// How many stars are around each cell. The busiest cells have about 1.
#[derive(Debug, Default)]
pub struct Density {
    width: usize,
    height: usize,
    values: Vec<f64>,
    scratch: Vec<f64>,
    used: Vec<f64>,
}

impl Density {
    /// Every star counts for the cells around it, by a bell curve of this width
    /// and height.
    pub fn compute(
        &mut self,
        points: impl Iterator<Item = Point>,
        (width, height): (usize, usize),
        spread: (f64, f64),
    ) {
        let len = width * height;
        self.width = width;
        self.height = height;
        self.values.clear();
        self.values.resize(len, 0.0);
        if width > 0 && height > 0 {
            for (x, y) in points.map(to_fraction).filter(|at| is_visible(*at)) {
                let column = scale_index(x, width);
                let row = scale_index(y, height);
                self.values[row * width + column] += 1.0;
            }
        }
        blur(
            &self.values,
            width,
            height,
            spread.0,
            true,
            &mut self.scratch,
        );
        blur(
            &self.scratch,
            width,
            height,
            spread.1,
            false,
            &mut self.values,
        );
        // Scale by a high percentile instead of the maximum, so that one dense spot
        // does not leave everything else dark.
        self.used.clear();
        self.used
            .extend(self.values.iter().copied().filter(|v| *v > 1e-9));
        if !self.used.is_empty() {
            let at = (self.used.len() * 199 / 200).min(self.used.len() - 1);
            let peak = *self.used.select_nth_unstable_by(at, f64::total_cmp).1;
            for value in &mut self.values {
                *value /= peak;
            }
        }
    }

    pub fn at_cell(&self, x: usize, y: usize) -> f64 {
        if x >= self.width || y >= self.height {
            return 0.0;
        }
        self.values.get(y * self.width + x).copied().unwrap_or(0.0)
    }

    pub fn at(&self, point: Point) -> f64 {
        let (x, y) = to_fraction(point);
        if !is_visible((x, y)) || self.width == 0 || self.height == 0 {
            return 0.0;
        }
        self.at_cell(scale_index(x, self.width), scale_index(y, self.height))
    }
}

/// A Gaussian blur in one direction.
fn blur(
    values: &[f64],
    width: usize,
    height: usize,
    sigma: f64,
    horizontal: bool,
    blurred: &mut Vec<f64>,
) {
    let radius = (sigma * 3.0).ceil() as usize;
    let kernel: Vec<f64> = (0..=radius)
        .map(|distance| (-0.5 * (distance as f64 / sigma.max(1e-6)).powi(2)).exp())
        .collect();
    let sum: f64 = kernel[0] + 2.0 * kernel[1..].iter().sum::<f64>();
    blurred.clear();
    blurred.resize(values.len(), 0.0);
    let (stride, count) = if horizontal {
        (1, width)
    } else {
        (width, height)
    };
    for (index, value) in values.iter().enumerate().filter(|(_, v)| **v > 0.0) {
        let place = if horizontal {
            index % width
        } else {
            index / width
        };
        let first = index - place * stride;
        for to in place.saturating_sub(radius)..(place + radius + 1).min(count) {
            blurred[first + to * stride] += value * kernel[to.abs_diff(place)] / sum;
        }
    }
}
