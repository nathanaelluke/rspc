use std::io::Write;

use anyhow::{Context, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use ratatui::layout::Rect;

use super::terminal_position;
use crate::{
    config::{
        Size,
        album_art::{HorizontalAlign, VerticalAlign},
    },
    shared::{
        image::{create_aligned_area, get_gif_frames, jpg_encode, resize_image},
        tmux::tmux_write,
    },
};

#[derive(derive_more::Debug)]
pub struct Data {
    /// The image file in base64.
    #[debug(skip)]
    content: String,
    area: Rect,
    size: usize,
    width_px: u32,
    height_px: u32,
}

impl Data {
    pub fn new(
        image_data: &[u8],
        area: Rect,
        max_size: Size,
        halign: HorizontalAlign,
        valign: VerticalAlign,
    ) -> Result<Self> {
        let start = std::time::Instant::now();

        let data = if let Some(gif) = get_gif_frames(image_data)? {
            let aligned = create_aligned_area(area, gif.dimensions, max_size, halign, valign);
            Self {
                content: STANDARD.encode(image_data),
                area: aligned.area,
                size: image_data.len(),
                width_px: aligned.size_px.width.into(),
                height_px: aligned.size_px.height.into(),
            }
        } else {
            let (image, aligned) = resize_image(image_data, area, max_size, halign, valign)
                .context("Failed to resize image")?;
            let jpg = jpg_encode(&image).context("Failed to encode image as jpg")?;
            Self {
                content: STANDARD.encode(&jpg),
                area: aligned.area,
                size: jpg.len(),
                width_px: image.width(),
                height_px: image.height(),
            }
        };

        log::debug!(data:?, elapsed:? = start.elapsed(); "encoded data");
        Ok(data)
    }

    pub fn display(&self, w: &mut impl Write) -> Result<()> {
        tmux_write!(w, "{}", self.sequence(terminal_position(self.area)))?;
        w.flush()?;
        Ok(())
    }

    fn sequence(&self, (x, y): (u16, u16)) -> String {
        let Self {
            content,
            size,
            width_px,
            height_px,
            ..
        } = self;
        format!(
            "\x1b7\x1b[{y};{x}H\x1b]1337;File=inline=1;size={size};width={width_px}px;height={height_px}px;preserveAspectRatio=1;doNotMoveCursor=1:{content}\x07\x1b8"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sequence_ends_without_moving_the_cursor_or_scrolling() {
        let data = Data {
            content: "aW1hZ2U=".into(),
            area: Rect::new(2, 3, 4, 4),
            size: 5,
            width_px: 40,
            height_px: 30,
        };
        let sequence = data.sequence((3, 4));
        assert!(sequence.starts_with("\x1b7\x1b[4;3H\x1b]1337;File="));
        assert!(sequence.ends_with(":aW1hZ2U=\x07\x1b8"));
        assert!(!sequence.contains('\n'));
    }

    #[test]
    fn a_wide_animation_keeps_its_width() {
        use image::{Delay, Frame, RgbaImage, codecs::gif::GifEncoder};

        let mut gif = Vec::new();
        GifEncoder::new(&mut gif)
            .encode_frames((0..2).map(|_| {
                Frame::from_parts(
                    RgbaImage::new(8, 2),
                    0,
                    0,
                    Delay::from_numer_denom_ms(100, 1),
                )
            }))
            .expect("animated gif");
        let data = Data::new(
            &gif,
            Rect::new(0, 0, 10, 10),
            Size {
                width: 80,
                height: 20,
            },
            HorizontalAlign::Left,
            VerticalAlign::Top,
        )
        .expect("encoded gif");
        assert!(data.width_px > data.height_px, "{data:?}");
    }
}
