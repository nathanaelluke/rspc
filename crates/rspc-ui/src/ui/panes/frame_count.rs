use anyhow::Result;
use ratatui::{Frame, prelude::Rect, style::Stylize, text::Text};

use super::Pane;
use crate::ctx::Ctx;

#[derive(Debug)]
pub struct FrameCountPane;

impl Pane for FrameCountPane {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        let text = format!("{} frames", ctx.rendered_frames);
        frame.render_widget(
            Text::from(text)
                .fg(ctx.config.theme.text_color.unwrap_or_default())
                .bg(ctx.config.theme.background_color.unwrap_or_default()),
            area,
        );

        Ok(())
    }
}
