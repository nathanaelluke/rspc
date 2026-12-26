use either::Either;
use ratatui::{
    layout::{Alignment, Constraint, Layout},
    style::Style,
    text::Line,
    widgets::{Block, Widget},
};

use crate::{
    config::{
        Config,
        theme::properties::{Property, PropertyKind},
    },
    ctx::Ctx,
    mpd::commands::Song,
};

pub struct Header<'a> {
    ctx: &'a Ctx,
}

impl Widget for Header<'_> {
    fn render(self, area: ratatui::prelude::Rect, buf: &mut ratatui::prelude::Buffer) {
        let config = &self.ctx.config;

        if let Some(header_bg_color) = config.theme.header_background_color {
            Block::default()
                .style(Style::default().bg(header_bg_color))
                .render(area, buf);
        }

        let row_count = config.theme.header.rows.len();

        let layouts = Layout::vertical((0..row_count).map(|_| Constraint::Length(1))).split(area);
        let song = self.ctx.find_current_song_in_queue().map(|(_, song)| song);
        for (row, area) in config.theme.header.rows.iter().zip(layouts.iter()) {
            let [left, center, right] = Layout::horizontal(
                config
                    .theme
                    .header_column_widths
                    .map(Constraint::Percentage),
            )
            .areas(*area);
            for (templates, area, alignment) in [
                (&row.left, left, Alignment::Left),
                (&row.center, center, Alignment::Center),
                (&row.right, right, Alignment::Right),
            ] {
                PropertyTemplates(templates)
                    .format(song, self.ctx, config)
                    .alignment(alignment)
                    .render(area, buf);
            }
        }
    }
}

pub struct PropertyTemplates<'a>(&'a [Property<PropertyKind>]);
impl<'a> PropertyTemplates<'a> {
    pub fn new(templates: &'a [Property<PropertyKind>]) -> Self {
        Self(templates)
    }

    pub fn format<'song: 'a>(
        &'a self,
        song: Option<&'song Song>,
        ctx: &'song Ctx,
        config: &Config,
    ) -> Line<'a> {
        let mut line = Line::default();
        for property in self.0 {
            match property.as_span(
                song,
                ctx,
                &config.theme.format_tag_separator,
                config.theme.multiple_tag_resolution_strategy,
            ) {
                Some(Either::Left(span)) => line.push_span(span),
                Some(Either::Right(spans)) => line.extend(spans),
                None => {}
            }
        }
        line
    }
}

impl<'a> Header<'a> {
    pub fn new(ctx: &'a Ctx) -> Self {
        Self { ctx }
    }
}
