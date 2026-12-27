//! Braille dots, eight to a cell. A cell has one color: that of its most
//! important dot.
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Color,
};

pub type Point = (f64, f64);

const BITS: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];

/// How far a place is from the left and from the top; 0 to 1 is inside.
fn part((x, y): Point) -> Point {
    (0.5 + x / 2.1, 0.5 - y / 2.1)
}

/// How many cells a place is from the middle of a cell, counted in rows.
pub fn rows_between(at: Point, cell: Position, area: Rect) -> f64 {
    let (x, y) = part(at);
    let x = x * f64::from(area.width) - f64::from(cell.x - area.x) - 0.5;
    let y = y * f64::from(area.height) - f64::from(cell.y - area.y) - 0.5;
    // A cell is twice as high as it is wide.
    (x / 2.0).hypot(y)
}

/// The cell of a place, or the nearest one.
pub fn nearest(at: Point, area: Rect) -> Position {
    let (x, y) = part(at);
    let place = |part: f64, size: u16| {
        let last = f64::from(size.saturating_sub(1));
        (part * f64::from(size)).clamp(0.0, last) as u16
    };
    Position {
        x: area.x + place(x, area.width),
        y: area.y + place(y, area.height),
    }
}

/// The cell of a place.
pub fn cell(at: Point, area: Rect) -> Option<Position> {
    let (x, y) = part(at);
    if !(0.0..1.0).contains(&x) || !(0.0..1.0).contains(&y) || area.is_empty() {
        return None;
    }
    Some(Position {
        x: area.x + (x * f64::from(area.width)) as u16,
        y: area.y + (y * f64::from(area.height)) as u16,
    })
}

#[derive(Clone, Copy)]
struct Cell {
    owner: usize,
    bits: u8,
    rank: f64,
    color: Color,
}

pub struct Dots {
    area: Rect,
    cells: Vec<Cell>,
}

impl Dots {
    pub fn new(area: Rect) -> Self {
        let empty = Cell {
            owner: 0,
            bits: 0,
            rank: f64::MIN,
            color: Color::Reset,
        };
        Self {
            area,
            cells: vec![empty; usize::from(area.width) * usize::from(area.height)],
        }
    }

    /// Dots from left to right and from top to bottom.
    fn size(&self) -> (usize, usize) {
        (
            usize::from(self.area.width) * 2,
            usize::from(self.area.height) * 4,
        )
    }

    /// Fill one dot. `rank` says which color wins in a cell.
    fn fill(&mut self, index: usize, x: usize, y: usize, color: Color, rank: f64) {
        let (width, height) = self.size();
        if x >= width || y >= height {
            return;
        }
        let cell = &mut self.cells[y / 4 * (width / 2) + x / 2];
        cell.bits |= BITS[y % 4][x % 2];
        if rank >= cell.rank {
            cell.owner = index;
            cell.rank = rank;
            cell.color = color;
        }
    }

    fn place(&self, at: Point) -> Point {
        let (x, y) = part(at);
        let (width, height) = self.size();
        (x * width as f64, y * height as f64)
    }

    /// The star that supplied each visible cell's color.
    pub fn visible(&self) -> impl Iterator<Item = usize> + '_ {
        self.cells
            .iter()
            .filter(|cell| cell.bits != 0)
            .map(|cell| cell.owner)
    }

    pub fn star(&mut self, index: usize, at: Point, color: Color, rank: f64) {
        let (x, y) = self.place(at);
        if x >= 0.0 && y >= 0.0 {
            self.fill(index, x as usize, y as usize, color, rank);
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
    width: usize,
    height: usize,
    values: Vec<f64>,
}

impl Crowd {
    /// `blur` is how far a star reaches, in fields of the grid.
    pub fn new(
        places: impl Iterator<Item = Point>,
        (width, height): (usize, usize),
        blur: (f64, f64),
    ) -> Self {
        let mut values = vec![0.0; width * height];
        for at in places {
            let (x, y) = part(at);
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

    pub fn near(&self, at: Point) -> f64 {
        let (x, y) = part(at);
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
