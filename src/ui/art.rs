//! The album cover, as an image in Kitty and Ghostty, and as half blocks elsewhere.
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use image::imageops::FilterType;
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{
    io::Write,
    sync::{Arc, LazyLock},
};

use super::{
    Ctx,
    client::{Pending, in_background},
    widgets::BACKGROUND,
};

static DEFAULT: &[u8] = include_bytes!("default.png");
/// Covers are not larger than this on the screen.
const MAX_PIXELS: f64 = 1200.0;
/// Text that the terminal replaces with a part of an image.
const PLACEHOLDER: char = '\u{10EEEE}';
/// The marks that number the rows and columns of an image: a first one, and how many
/// follow each other. From rowcolumn-diacritics.txt of Kitty.
#[rustfmt::skip]
const MARKS: [(u32, u32); 86] = [
    (0x305, 1), (0x30d, 2), (0x310, 1), (0x312, 1), (0x33d, 3), (0x346, 1), (0x34a, 3),
    (0x350, 3), (0x357, 1), (0x35b, 1), (0x363, 13), (0x483, 5), (0x592, 4), (0x597, 3),
    (0x59c, 6), (0x5a8, 2), (0x5ab, 2), (0x5af, 1), (0x5c4, 1), (0x610, 8), (0x657, 5),
    (0x65d, 2), (0x6d6, 7), (0x6df, 4), (0x6e4, 1), (0x6e7, 2), (0x6eb, 2), (0x730, 1),
    (0x732, 2), (0x735, 2), (0x73a, 1), (0x73d, 1), (0x73f, 3), (0x743, 1), (0x745, 1),
    (0x747, 1), (0x749, 2), (0x7eb, 7), (0x7f3, 1), (0x816, 4), (0x81b, 9), (0x825, 3),
    (0x829, 5), (0x951, 1), (0x953, 2), (0xf82, 2), (0xf86, 2), (0x135d, 3), (0x17dd, 1),
    (0x193a, 1), (0x1a17, 1), (0x1a75, 8), (0x1b6b, 1), (0x1b6d, 7), (0x1cd0, 3), (0x1cda, 2),
    (0x1ce0, 1), (0x1dc0, 2), (0x1dc3, 7), (0x1dcb, 2), (0x1dd1, 22), (0x1dfe, 1), (0x20d0, 2),
    (0x20d4, 4), (0x20db, 2), (0x20e1, 1), (0x20e7, 1), (0x20e9, 1), (0x20f0, 1), (0x2cef, 3),
    (0x2de0, 32), (0xa66f, 1), (0xa67c, 2), (0xa6f0, 2), (0xa8e0, 18), (0xaab0, 1),
    (0xaab2, 2), (0xaab7, 2), (0xaabe, 2), (0xaac1, 1), (0xfe20, 7), (0x10a0f, 1),
    (0x10a38, 1), (0x1d185, 5), (0x1d1aa, 4), (0x1d242, 3),
];

static KITTY: LazyLock<bool> = LazyLock::new(|| {
    let term = std::env::var("TERM").unwrap_or_default();
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    term.contains("kitty")
        || term.contains("ghostty")
        || set("KITTY_WINDOW_ID")
        || set("GHOSTTY_RESOURCES_DIR")
});

enum Drawing {
    /// What makes the terminal load the image, until it is sent.
    Image(String),
    /// The colors of the upper and lower half of each cell.
    Blocks(Vec<[Color; 2]>),
}

struct Picture {
    area: Rect,
    drawing: Drawing,
}

#[derive(Default)]
pub struct Art {
    /// Without a cover, there is a default image.
    cover: Option<Arc<Vec<u8>>>,
    loading: Option<Pending<Vec<u8>>>,
    picture: Option<Picture>,
    drawing: Option<Pending<Picture>>,
    /// The area of the last drawing.
    area: Rect,
}

impl Art {
    /// Get the cover of a song.
    pub fn load(&mut self, file: Option<String>, ctx: &Ctx) {
        let is_stream = |file: &str| {
            let file = file.strip_prefix("mpd:").unwrap_or(file);
            file.starts_with("http://") || file.starts_with("https://")
        };
        self.loading = file.filter(|file| !is_stream(file)).map(|file| {
            ctx.slow
                .request(Some("cover"), move |client| client.cover(&file))
        });
        if self.loading.is_none() {
            self.show(None);
        }
    }

    fn show(&mut self, cover: Option<Vec<u8>>) {
        self.cover = cover.map(Arc::new);
        self.area = Rect::default();
    }

    pub fn poll(&mut self) {
        if let Some(cover) = Pending::take(&mut self.loading) {
            self.show(cover.ok().filter(|cover| !cover.is_empty()));
        }
        match Pending::take(&mut self.drawing) {
            Some(Ok(picture)) => self.picture = Some(picture),
            Some(Err(_)) if self.cover.is_some() => self.show(None),
            _ => {}
        }
    }

    pub fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &Ctx) {
        if self.loading.is_none() && self.area != area && !area.is_empty() {
            self.area = area;
            let cover = self.cover.clone();
            self.drawing = Some(in_background(&ctx.events, move || {
                draw(cover.as_ref().map_or(DEFAULT, |cover| cover), area)
            }));
        }
        let Some(picture) = &mut self.picture else {
            return;
        };
        if area.intersection(picture.area) != picture.area {
            return;
        }
        match &mut picture.drawing {
            Drawing::Image(content) => {
                if !content.is_empty() {
                    let _ = std::io::stdout().write_all(std::mem::take(content).as_bytes());
                }
                for at in picture.area.positions() {
                    let mark = |index: u16| marks().nth(index.into()).unwrap_or_default();
                    let (row, column) = (at.y - picture.area.y, at.x - picture.area.x);
                    let text = String::from_iter([PLACEHOLDER, mark(row), mark(column)]);
                    buf[at].reset();
                    // The color is the number of the image.
                    buf[at]
                        .set_symbol(&text)
                        .set_fg(Color::Indexed(1))
                        .set_bg(BACKGROUND);
                }
            }
            Drawing::Blocks(cells) => {
                for (at, [top, bottom]) in picture.area.positions().zip(cells) {
                    buf[at].set_symbol("▄").set_fg(*bottom).set_bg(*top);
                }
            }
        }
    }
}

fn marks() -> impl Iterator<Item = char> {
    MARKS
        .iter()
        .flat_map(|(first, count)| *first..first + count)
        .filter_map(char::from_u32)
}

/// Fit the image into the area, at the top and centered.
fn draw(cover: &[u8], area: Rect) -> Result<Picture> {
    let image = image::load_from_memory(cover)?;
    let window = crossterm::terminal::window_size().ok();
    let window = window.filter(|size| size.width > 0 && size.columns > 0 && size.rows > 0);
    // Some terminals do not say how large a cell is.
    let (cell_width, cell_height) = window.map_or((10.0, 20.0), |size| {
        let pixels = |all: u16, cells: u16| f64::from(all) / f64::from(cells);
        (
            pixels(size.width, size.columns),
            pixels(size.height, size.rows),
        )
    });
    let fit = |cells: u16, cell: f64, image: u32| {
        (f64::from(cells) * cell).min(MAX_PIXELS) / f64::from(image)
    };
    let scale = fit(area.width, cell_width, image.width()).min(fit(
        area.height,
        cell_height,
        image.height(),
    ));
    let width = f64::from(image.width()) * scale;
    let height = f64::from(image.height()) * scale;
    let columns = ((width / cell_width).ceil() as u16).clamp(1, area.width);
    let rows = ((height / cell_height).ceil() as u16).clamp(1, area.height);
    let place = Rect::new(area.x + (area.width - columns) / 2, area.y, columns, rows);
    let drawing = if *KITTY {
        let image = image.resize_exact(
            (width as u32).max(1),
            (height as u32).max(1),
            FilterType::Lanczos3,
        );
        let mut data = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        data.write_all(image.to_rgba8().as_raw())?;
        let content = STANDARD.encode(data.finish()?);
        let size = format!(
            "c={columns},r={rows},s={},v={}",
            image.width(),
            image.height()
        );
        let mut control = format!("i=1,f=32,U=1,a=T,t=d,o=z,q=2,{size}");
        let mut text = String::new();
        let mut rest = content.as_str();
        while !rest.is_empty() {
            let (chunk, next) = rest.split_at(rest.len().min(4096));
            let more = u8::from(!next.is_empty());
            text += &escape(&format!("{control},m={more};{chunk}"));
            control = "q=2".into();
            rest = next;
        }
        Drawing::Image(text)
    } else {
        let (columns, rows) = (u32::from(columns), u32::from(rows));
        let image = image
            .resize_exact(columns, 2 * rows, FilterType::Triangle)
            .into_rgb8();
        let color = |x, y| {
            let [r, g, b] = image.get_pixel(x, y).0;
            Color::Rgb(r, g, b)
        };
        let cells = place.positions().map(|at| {
            let (x, y) = (u32::from(at.x - place.x), 2 * u32::from(at.y - place.y));
            [color(x, y), color(x, y + 1)]
        });
        Drawing::Blocks(cells.collect())
    };
    Ok(Picture {
        area: place,
        drawing,
    })
}

/// Write a graphics command, which tmux only lets through in an envelope.
fn escape(command: &str) -> String {
    if std::env::var_os("TMUX").is_some_and(|tmux| !tmux.is_empty()) {
        format!("\x1bPtmux;\x1b\x1b_G{command}\x1b\x1b\\\x1b\\")
    } else {
        format!("\x1b_G{command}\x1b\\")
    }
}

pub fn delete_image() {
    if *KITTY {
        print!("{}", escape("a=d,d=I,i=1,q=2"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_keep_their_shape() {
        assert_eq!(marks().count(), 297);
        assert_eq!(marks().nth(3), Some('\u{310}'));
        let area = Rect::new(2, 1, 40, 10);
        let place = draw(DEFAULT, area).unwrap().area;
        assert_eq!((place.y, place.x - 2), (1, (40 - place.width) / 2));
        assert_eq!(area.intersection(place), place);
        assert!(draw(b"no image", area).is_err());
    }
}
