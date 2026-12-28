//! The text boxes and buttons, in the style of the search tab.
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Position, Rect},
    style::Style,
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

use super::{
    map::View,
    styles::{GxStyles, draw_rule, draw_text, fit_width},
};
use crate::{
    ctx::Ctx,
    mpd::commands::gx::GxSession,
    ui::{
        input::BufferId,
        widgets::{
            button::Button,
            input::{Input, aligned_label},
        },
    },
};

/// The player adds at most this many songs at once.
const MAX_SONGS: usize = 500;
/// The row that is focused at first.
const FIRST_FIELD: usize = 2;

#[derive(Debug)]
pub struct Field {
    /// The name in the protocol.
    pub name: &'static str,
    label: &'static str,
    buffer: BufferId,
    /// Shows the default while the field is empty. The number of songs comes
    /// from the config instead.
    placeholder: &'static str,
}

impl Field {
    /// The text as the player receives it.
    pub fn value(&self, ctx: &Ctx) -> String {
        ctx.input.value(self.buffer).trim().to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Add songs to the queue.
    Add,
    /// Turn endless mode on or off.
    Endless,
    Reset,
}

#[derive(Debug)]
pub enum Row {
    /// The view of the map.
    View,
    Field(Field),
    Button(Action),
    Rule,
}

#[derive(Debug)]
pub struct Form {
    rows: Vec<Row>,
    focused: usize,
    offset: usize,
    area: Rect,
}

impl Form {
    pub fn new(ctx: &Ctx) -> Self {
        let field = |name, label, placeholder| {
            let buffer = BufferId::new();
            ctx.input.create_buffer(buffer, "");
            Row::Field(Field {
                name,
                label,
                buffer,
                placeholder,
            })
        };
        let rows = vec![
            Row::View,
            Row::Rule,
            field("sound", "Vibe", "<Any>"),
            field("released", "Released", "<Any>"),
            field("plays", "Song plays", "<Any>"),
            field("listeners", "Artist listeners", "<Any>"),
            Row::Rule,
            field("heard", "Song heard", "<Half>"),
            field("known", "Artist heard", "<Most>"),
            Row::Rule,
            field("songs", "Songs", ""),
            Row::Button(Action::Add),
            Row::Rule,
            Row::Button(Action::Endless),
            Row::Button(Action::Reset),
        ];
        Self {
            rows,
            focused: FIRST_FIELD,
            offset: 0,
            area: Rect::default(),
        }
    }

    pub fn fields(&self) -> impl Iterator<Item = &Field> {
        self.rows.iter().filter_map(|row| match row {
            Row::Field(field) => Some(field),
            _ => None,
        })
    }

    pub fn owns(&self, id: BufferId) -> bool {
        self.fields().any(|field| field.buffer == id)
    }

    pub fn focused(&self) -> &Row {
        &self.rows[self.focused]
    }

    /// The input buffer of the focused field.
    pub fn buffer(&self) -> Option<BufferId> {
        match self.focused() {
            Row::Field(field) => Some(field.buffer),
            _ => None,
        }
    }

    /// Focus the row at this position. Returns false if there is none.
    pub fn focus_at(&mut self, at: Position) -> bool {
        if !self.area.contains(at) {
            return false;
        }
        let index = usize::from(at.y - self.area.y) + self.offset;
        let found = self
            .rows
            .get(index)
            .is_some_and(|row| !matches!(row, Row::Rule));
        if found {
            self.focused = index;
        }
        found
    }

    pub fn first(&mut self) {
        self.focused = 0;
    }

    pub fn last(&mut self) {
        self.focused = self.rows.len() - 1;
    }

    pub fn move_focus(&mut self, down: bool, wrap: bool) {
        let count = self.rows.len();
        let mut at = self.focused;
        loop {
            at = match (down, wrap) {
                (true, true) => (at + 1) % count,
                (false, true) => (at + count - 1) % count,
                (true, false) => (at + 1).min(count - 1),
                (false, false) => at.saturating_sub(1),
            };
            if !matches!(self.rows[at], Row::Rule) {
                break;
            }
        }
        self.focused = at;
    }

    /// Show the texts of the session, except in the field that is being edited.
    pub fn update(&self, ctx: &Ctx, session: &GxSession) {
        for field in self.fields() {
            if ctx.input.is_active(field.buffer) {
                continue;
            }
            let value = session.inputs.get(field.name).map_or("", String::as_str);
            if ctx.input.value(field.buffer) != value {
                ctx.input.set_buffer(value.to_owned(), field.buffer);
            }
        }
    }

    pub fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        ctx: &Ctx,
        session: &GxSession,
        view: View,
        styles: &GxStyles,
    ) {
        let rows = area.height.min(self.rows.len() as u16);
        self.area = Rect {
            height: rows,
            ..area
        };
        let count = usize::from(rows);
        self.offset = self
            .offset
            .min(self.focused)
            // A taller window shows the first rows again.
            .min(self.rows.len() - count)
            .max((self.focused + 1).saturating_sub(count));
        let label_width = self
            .fields()
            .map(|field| field.label.width())
            .max()
            .unwrap_or(0)
            .min(usize::from(area.width.saturating_sub(11)));
        // After the label come a colon and two spaces.
        let start = (area.x + label_width as u16 + 3).min(area.right());
        let values = area.right() - start;

        for (index, y) in (self.offset..self.rows.len()).zip(0..rows) {
            let focused = index == self.focused;
            let line = Rect::new(area.x, area.y + y, area.width, 1);
            let style = if focused {
                styles.selected
            } else {
                styles.text
            };
            let place = |x: u16, width: u16| Rect {
                x: x.min(area.right()),
                width: width.min(area.right().saturating_sub(x)),
                ..line
            };
            match &self.rows[index] {
                Row::Rule => draw_rule(buf, line, 0, styles.line),
                Row::View => {
                    let label = aligned_label("Map", label_width);
                    button(&format!("{label}  {}", view.name()), line, buf, style);
                }
                Row::Field(field) => {
                    let label = aligned_label(field.label, label_width);
                    let typing = ctx.input.is_active(field.buffer);
                    let head = if typing { styles.active } else { style };
                    let head_area = place(line.x, start - line.x);
                    buf.set_style(head_area, head);
                    draw_text(buf, head_area, 0, &label, head);
                    render_field(field, place(start, values), buf, ctx, style, styles);
                    if session.problems.contains_key(field.name) && !typing && line.width > 1 {
                        draw_text(buf, place(line.right() - 1, 1), 0, "!", styles.selected);
                    }
                }
                Row::Button(Action::Endless) => {
                    let label = aligned_label("Endless", label_width);
                    let state = if session.endless { "On" } else { "Off" };
                    let text = format!("{label}  {state}");
                    button(&text, line, buf, style);
                }
                Row::Button(Action::Add) => button("Add to queue", line, buf, style),
                Row::Button(Action::Reset) => button("Reset", line, buf, style),
            }
        }
    }
}

fn button(label: &str, area: Rect, buf: &mut Buffer, style: Style) {
    Button::default()
        .label(label)
        .label_alignment(Alignment::Left)
        .style(style)
        .render(area, buf);
}

fn render_field(
    field: &Field,
    area: Rect,
    buf: &mut Buffer,
    ctx: &Ctx,
    style: Style,
    styles: &GxStyles,
) {
    let typing = ctx.input.is_active(field.buffer);
    let style = if typing { styles.text } else { style };
    if area.is_empty() {
        return;
    }
    buf.set_style(area, style);
    let text = ctx.input.value(field.buffer);
    if !typing && !text.is_empty() {
        // Show the beginning. The input widget would scroll to the cursor.
        draw_text(buf, area, 0, &fit_width(&text, area.width.into()), style);
        return;
    }
    let songs;
    let placeholder = if field.name == "songs" {
        songs = format!("<{}>", ctx.config.gx.songs.clamp(1, MAX_SONGS));
        &songs
    } else {
        field.placeholder
    };
    Input::builder()
        .ctx(ctx)
        .buffer_id(field.buffer)
        .borderless(true)
        .label("")
        .placeholder(placeholder)
        .focused(typing)
        .input_style(style)
        .build()
        .render(area, buf);
}
