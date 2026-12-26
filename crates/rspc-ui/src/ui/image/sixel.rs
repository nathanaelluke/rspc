use std::{io::Write, time::Instant};

use anyhow::{Context, Result, bail};
use color_quant::NeuQuant;
use image::RgbaImage;
use itertools::Itertools;
use ratatui::layout::Rect;

use super::terminal_position;
use crate::{
    config::{
        Size,
        album_art::{HorizontalAlign, VerticalAlign},
    },
    shared::{
        image::resize_image,
        tmux::{self, tmux_write_bytes},
    },
};

/// Tmux drops passed through sequences that are longer than this.
const TMUX_MAX_BYTES: usize = 1_048_576;

#[derive(derive_more::Debug)]
pub struct Data {
    #[debug(skip)]
    content: Vec<u8>,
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
        let start = Instant::now();
        let (image, aligned) = resize_image(image_data, area, max_size, halign, valign)
            .context("Failed to resize image")?;
        let content = encode(&image.into_rgba8())?;
        // Leaves room for the cursor movement and the passthrough itself.
        if tmux::is_inside_tmux() && content.len() > TMUX_MAX_BYTES - 64 {
            bail!(
                "Tmux supports a maximum of 1MB of data. Sixel image will not be displayed. Try decreasing max album art size."
            )
        }

        log::debug!(bytes = content.len(), elapsed:? = start.elapsed(); "encoded data");
        Ok(Self {
            content,
            area: aligned.area,
        })
    }

    pub fn display(&self, w: &mut impl Write) -> Result<()> {
        log::debug!(bytes = self.content.len(); "transmitting data");

        let (x, y) = terminal_position(self.area);
        let mut content = Vec::with_capacity(self.content.len() + 32);
        write!(content, "\x1b7\x1b[{y};{x}H")?;
        content.extend_from_slice(&self.content);
        content.extend_from_slice(b"\x1b8");
        tmux_write_bytes!(w, &content);
        w.flush()?;

        Ok(())
    }
}

fn encode(image: &RgbaImage) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    write!(buf, "\x1bP0;1;7q\"1;1;{};{}", image.width(), image.height())?;

    let quantized = NeuQuant::new(10, 256, image.as_raw());
    for (i, rgb) in quantized.color_map_rgb().as_chunks().0.iter().enumerate() {
        let [r, g, b] = rgb.map(|channel| u16::from(channel) * 100 / 255);
        write!(buf, "#{i};2;{r};{g};{b}")?;
    }

    for (y, row) in image.rows().enumerate() {
        let sixel = char::from(63 + (1u8 << (y % 6)));
        let colors = row.map(|pixel| quantized.index_of(&pixel.0));
        for (color, run) in &colors.chunk_by(|color| *color) {
            write!(buf, "#{color}!{}{sixel}", run.count())?;
        }
        buf.push(if y % 6 == 5 { b'-' } else { b'$' });
    }

    buf.extend_from_slice(b"\x1b\\");
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    #[test]
    fn encodes_runs_in_one_plain_sixel_sequence() {
        let image = RgbaImage::from_fn(5, 7, |x, _| {
            if x < 3 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let encoded = String::from_utf8(encode(&image).expect("sixel")).expect("ascii");

        // Tmux passthrough belongs to `display`. Doing it twice breaks the image.
        assert_eq!(encoded.matches('\x1b').count(), 2);
        assert!(encoded.starts_with("\x1bP0;1;7q\"1;1;5;7#0;2;"));
        assert!(encoded.ends_with("$\x1b\\"));
        assert_eq!(encoded.matches("!3").count(), 7);
        assert_eq!(encoded.matches("!2").count(), 7);
        assert_eq!(encoded.matches('-').count(), 1);
    }
}
