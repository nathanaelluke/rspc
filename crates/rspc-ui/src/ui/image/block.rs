use anyhow::Result;
use image::{Rgba, RgbaImage};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};

use crate::{
    config::{
        Size,
        album_art::{HorizontalAlign, VerticalAlign},
    },
    shared::image::{AlignedArea, resize_image},
};

#[derive(derive_more::Debug)]
pub struct Data {
    #[debug(skip)]
    cells: Vec<[Rgba<u8>; 2]>,
    area: Rect,
}

impl Data {
    pub fn new(
        image_data: &[u8],
        area: Rect,
        max_size: Size,
        halign: HorizontalAlign,
        valign: VerticalAlign,
    ) -> Result<Self> {
        let (image, aligned_area) = resize_image(image_data, area, max_size, halign, valign)?;
        Ok(Self::sample(&image.into_rgba8(), aligned_area))
    }

    fn sample(image: &RgbaImage, aligned_area: AlignedArea) -> Self {
        let area = aligned_area.area;
        // Terminals without pixel dimensions still need the image mapped to cells.
        let cell_width = if aligned_area.cell_width_px > 0.0 {
            aligned_area.cell_width_px
        } else {
            f64::from(image.width()) / f64::from(area.width.max(1))
        };
        let cell_height = if aligned_area.cell_height_px > 0.0 {
            aligned_area.cell_height_px / 2.0
        } else {
            f64::from(image.height()) / (2.0 * f64::from(area.height.max(1)))
        };
        let cells = area
            .positions()
            .map(|position| {
                let x = (f64::from(position.x - area.x) * cell_width) as u32;
                let y = f64::from(position.y - area.y) * 2.0 * cell_height;
                let sample = |y| {
                    average_region_pixel(
                        image,
                        x,
                        y,
                        (cell_width as u32).max(1),
                        (cell_height as u32).max(1),
                    )
                };
                [sample(y as u32), sample((y + cell_height) as u32)]
            })
            .collect();
        Self { cells, area }
    }

    /// Render prepared cells into the frame so popups can cover individual cells.
    pub fn render(&self, buffer: &mut Buffer) {
        let area = self.area;
        let truecolor = truecolor_available();
        for position in area.intersection(*buffer.area()).positions() {
            let index = usize::from(position.y - area.y) * usize::from(area.width)
                + usize::from(position.x - area.x);
            let [top, bottom] = self.cells[index];
            let color = |pixel: Rgba<u8>| {
                if truecolor {
                    Color::Rgb(pixel[0], pixel[1], pixel[2])
                } else {
                    Color::Indexed(nearest_indexed_color([pixel[0], pixel[1], pixel[2]]))
                }
            };
            buffer[position]
                .set_symbol(LOWER_HALF_BLOCK)
                .set_fg(color(bottom))
                .set_bg(color(top));
        }
    }
}

/// The closest colour of the 256 colour palette, from its 6x6x6 cube or its 24 greys.
/// The first 16 colours are left out because every terminal theme changes them.
fn nearest_indexed_color(rgb: [u8; 3]) -> u8 {
    const CUBE_LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let distance = |color: [u8; 3]| -> u32 {
        rgb.iter()
            .zip(color)
            .map(|(a, b)| u32::from(a.abs_diff(b)).pow(2))
            .sum()
    };

    let steps = rgb.map(|channel| {
        (0u8..6)
            .min_by_key(|&step| CUBE_LEVELS[usize::from(step)].abs_diff(channel))
            .unwrap_or_default()
    });
    let cube = steps.map(|step| CUBE_LEVELS[usize::from(step)]);

    let average = rgb.iter().map(|&channel| u16::from(channel)).sum::<u16>() / 3;
    let step = (average.saturating_sub(3) / 10).min(23) as u8;
    let grey = [8 + 10 * step; 3];

    if distance(grey) < distance(cube) {
        232 + step
    } else {
        16 + 36 * steps[0] + 6 * steps[1] + steps[2]
    }
}

pub const LOWER_HALF_BLOCK: &str = "\u{2584}";

fn average_region_pixel(img: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> Rgba<u8> {
    let x_end = x.saturating_add(w).min(img.width());
    let y_end = y.saturating_add(h).min(img.height());

    if x_end <= x || y_end <= y {
        return Rgba([0, 0, 0, 255]);
    }

    let mut sums = [0u64; 4];
    for yy in y..y_end {
        for xx in x..x_end {
            for (sum, channel) in sums.iter_mut().zip(img.get_pixel(xx, yy).0) {
                *sum += u64::from(channel);
            }
        }
    }
    let count = u64::from(x_end - x) * u64::from(y_end - y);
    Rgba(sums.map(|sum| (sum / count) as u8))
}

fn truecolor_available() -> bool {
    std::env::var("COLORTERM")
        .is_ok_and(|value| value.contains("truecolor") || value.contains("24bit"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend, widgets::Clear};

    #[test]
    fn popup_covers_only_overlapping_art_and_closing_restores_it() {
        let data = Data::sample(
            &image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 100, 20, 255])),
            AlignedArea {
                area: Rect::new(0, 0, 4, 2),
                size_px: Size {
                    width: 4,
                    height: 4,
                },
                cell_width_px: 1.0,
                cell_height_px: 2.0,
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(4, 2)).expect("terminal");
        let render = |frame: &mut ratatui::Frame, popup| {
            data.render(frame.buffer_mut());
            if popup {
                frame.render_widget(Clear, Rect::new(2, 0, 2, 2));
            }
        };
        terminal.draw(|frame| render(frame, false)).expect("cover");
        let original = terminal.backend().buffer().clone();
        terminal.draw(|frame| render(frame, true)).expect("popup");
        assert_eq!(terminal.backend().buffer()[(0, 0)], original[(0, 0)]);
        assert_eq!(terminal.backend().buffer()[(2, 0)].symbol(), " ");
        terminal.draw(|frame| render(frame, false)).expect("close");
        assert_eq!(terminal.backend().buffer(), &original);
    }

    #[test]
    fn renders_when_terminal_pixel_dimensions_are_unavailable() {
        let data = Data::sample(
            &image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 255, 255, 255])),
            AlignedArea {
                area: Rect::new(0, 0, 4, 2),
                size_px: Size {
                    width: 4,
                    height: 4,
                },
                cell_width_px: 0.0,
                cell_height_px: 0.0,
            },
        );
        let mut buffer = Buffer::empty(data.area);
        data.render(&mut buffer);
        assert_ne!(buffer[(0, 0)].fg, Color::Indexed(16));
        assert_eq!(buffer[(0, 0)].fg, buffer[(3, 1)].fg);
    }

    #[test]
    fn indexed_colors_come_from_the_cube_or_the_greys() {
        assert_eq!(nearest_indexed_color([0, 0, 0]), 16);
        assert_eq!(nearest_indexed_color([255, 255, 255]), 231);
        assert_eq!(nearest_indexed_color([250, 5, 3]), 196);
        assert_eq!(nearest_indexed_color([128, 128, 128]), 244);
        assert_eq!(nearest_indexed_color([239, 239, 239]), 255);
        assert_eq!(nearest_indexed_color([96, 134, 176]), 67);
    }
}
