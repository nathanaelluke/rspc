//! Braille dots, eight to a cell. A cell has one color: that of its most
//! important dot.
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Color,
};

use super::layout::Point;

const BITS: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];

/// The part of the plane that fills the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub x: [f64; 2],
    pub y: [f64; 2],
}

impl Window {
    pub const ALL: Self = Self {
        x: [-1.05, 1.05],
        y: [-1.05, 1.05],
    };

    /// Around these places, and some of what is next to them.
    pub fn around(places: impl Iterator<Item = Point>) -> Self {
        let mut range = None::<[f64; 4]>;
        for (x, y) in places {
            let [a, b, c, d] = range.unwrap_or([x, x, y, y]);
            range = Some([a.min(x), b.max(x), c.min(y), d.max(y)]);
        }
        let Some([a, b, c, d]) = range else {
            return Self::ALL;
        };
        let side = |from: f64, to: f64| {
            let half = ((to - from) * 0.7).max(0.16);
            let middle = f64::midpoint(from, to);
            [middle - half, middle + half]
        };
        Self {
            x: side(a, b),
            y: side(c, d),
        }
    }

    pub fn blend(from: Self, to: Self, part: f64) -> Self {
        let mix =
            |a: [f64; 2], b: [f64; 2]| [a[0] + (b[0] - a[0]) * part, a[1] + (b[1] - a[1]) * part];
        Self {
            x: mix(from.x, to.x),
            y: mix(from.y, to.y),
        }
    }

    /// How far a place is from the left and from the top; 0 to 1 is inside.
    pub fn part(&self, (x, y): Point) -> Point {
        let part = |v: f64, [from, to]: [f64; 2]| (v - from) / (to - from);
        (part(x, self.x), 1.0 - part(y, self.y))
    }

    /// The cell of a place.
    pub fn cell(&self, at: Point, area: Rect) -> Option<Position> {
        let (x, y) = self.part(at);
        if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) || area.is_empty() {
            return None;
        }
        Some(Position {
            x: area.x + (x * f64::from(area.width)) as u16,
            y: area.y + (y * f64::from(area.height)) as u16,
        })
    }
}

#[derive(Clone, Copy)]
struct Cell {
    bits: u8,
    rank: f64,
    color: Color,
}

pub struct Dots {
    area: Rect,
    window: Window,
    cells: Vec<Cell>,
}

impl Dots {
    pub fn new(area: Rect, window: Window) -> Self {
        let empty = Cell {
            bits: 0,
            rank: f64::MIN,
            color: Color::Reset,
        };
        Self {
            area,
            window,
            cells: vec![empty; usize::from(area.width) * usize::from(area.height)],
        }
    }

    /// Dots from left to right and from top to bottom.
    pub fn size(&self) -> (usize, usize) {
        (
            usize::from(self.area.width) * 2,
            usize::from(self.area.height) * 4,
        )
    }

    /// Fill one dot. `rank` says which color wins in a cell.
    pub fn fill(&mut self, x: usize, y: usize, color: Color, rank: f64) {
        let (width, height) = self.size();
        if x >= width || y >= height {
            return;
        }
        let cell = &mut self.cells[y / 4 * (width / 2) + x / 2];
        cell.bits |= BITS[y % 4][x % 2];
        if rank >= cell.rank {
            cell.rank = rank;
            cell.color = color;
        }
    }

    fn place(&self, at: Point) -> Point {
        let (x, y) = self.window.part(at);
        let (width, height) = self.size();
        (x * width as f64, y * height as f64)
    }

    pub fn star(&mut self, at: Point, color: Color, rank: f64) {
        let (x, y) = self.place(at);
        if x >= 0.0 && y >= 0.0 {
            self.fill(x as usize, y as usize, color, rank);
        }
    }

    pub fn line(&mut self, from: Point, to: Point, color: Color, rank: f64) {
        let ((x0, y0), (x1, y1)) = (self.place(from), self.place(to));
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).min(4_000.0).ceil();
        for step in 0..=steps as usize {
            let part = step as f64 / steps.max(1.0);
            let (x, y) = (x0 + (x1 - x0) * part, y0 + (y1 - y0) * part);
            if x >= 0.0 && y >= 0.0 {
                self.fill(x as usize, y as usize, color, rank);
            }
        }
    }

    pub fn render(&self, buf: &mut Buffer) {
        let width = usize::from(self.area.width).max(1);
        for (index, cell) in self.cells.iter().enumerate().filter(|(_, c)| c.bits > 0) {
            let (x, y) = ((index % width) as u16, (index / width) as u16);
            let symbol = char::from_u32(0x2800 + u32::from(cell.bits)).unwrap_or(' ');
            buf[(self.area.x + x, self.area.y + y)]
                .set_char(symbol)
                .set_fg(cell.color);
        }
    }
}

/// How crowded the plane is, on a grid. The usual peak is 1.
pub struct Crowd {
    pub width: usize,
    pub height: usize,
    pub values: Vec<f64>,
}

impl Crowd {
    /// `blur` is how far a star reaches, in fields of the grid.
    pub fn new(
        places: impl Iterator<Item = Point>,
        window: Window,
        (width, height): (usize, usize),
        blur: (f64, f64),
    ) -> Self {
        let mut values = vec![0.0; width * height];
        for at in places {
            let (x, y) = window.part(at);
            if (0.0..1.0).contains(&x) && (0.0..1.0).contains(&y) {
                let (column, row) = (x * width as f64, y * height as f64);
                values[row as usize * width + column as usize] += 1.0;
            }
        }
        let values = smooth(&values, width, height, blur.0, true);
        let mut values = smooth(&values, width, height, blur.1, false);
        // One dense spot must not leave everything else dark.
        let mut some: Vec<f64> = values.iter().copied().filter(|v| *v > 1e-9).collect();
        if !some.is_empty() {
            let at = (some.len() * 199 / 200).min(some.len() - 1);
            let peak = *some.select_nth_unstable_by(at, f64::total_cmp).1;
            for value in &mut values {
                *value /= peak;
            }
        }
        Self {
            width,
            height,
            values,
        }
    }

    pub fn at(&self, x: usize, y: usize) -> f64 {
        self.values.get(y * self.width + x).copied().unwrap_or(0.0)
    }

    pub fn near(&self, at: Point, window: Window) -> f64 {
        let (x, y) = window.part(at);
        if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) {
            return 0.0;
        }
        self.at(
            (x * self.width as f64) as usize,
            (y * self.height as f64) as usize,
        )
    }
}

/// Spread every value over its neighbors in one direction.
fn smooth(values: &[f64], width: usize, height: usize, reach: f64, across: bool) -> Vec<f64> {
    let radius = (reach * 3.0).ceil() as usize;
    let bell: Vec<f64> = (0..=radius)
        .map(|d| (-0.5 * (d as f64 / reach.max(1e-6)).powi(2)).exp())
        .collect();
    let sum: f64 = bell[0] + 2.0 * bell[1..].iter().sum::<f64>();
    let mut out = vec![0.0; values.len()];
    let (step, count) = if across { (1, width) } else { (width, height) };
    for (index, value) in values.iter().enumerate().filter(|(_, v)| **v > 0.0) {
        let place = if across { index % width } else { index / width };
        let first = index - place * step;
        for to in place.saturating_sub(radius)..(place + radius + 1).min(count) {
            out[first + to * step] += value * bell[to.abs_diff(place)] / sum;
        }
    }
    out
}
