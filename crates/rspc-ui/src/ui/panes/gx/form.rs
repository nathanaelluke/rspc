//! The text boxes and buttons, in the style of the search tab.
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Position, Rect},
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

use super::{
    look::{Look, put, rule},
    map::View,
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

#[derive(Debug)]
pub struct Field {
    /// Its name in the protocol.
    pub name: &'static str,
    label: &'static str,
    /// What happens while the box is empty.
    empty: &'static str,
    pub buffer: BufferId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Start or stop.
    Toggle,
    Next,
    Reset,
}

#[derive(Debug)]
pub enum Row {
    Field(Field),
    View,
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
        let field = |name, label, empty| {
            let buffer = BufferId::new();
            ctx.input.create_buffer(buffer, None);
            Row::Field(Field {
                name,
                label,
                empty,
                buffer,
            })
        };
        let rows = vec![
            field("sound", "Genre or mood", "<Any>"),
            field("artists", "Artists", "<Any>"),
            field("avoid", "Avoid", "<Nothing>"),
            Row::Rule,
            field("heard", "Heard before", "<Half>"),
            field("known", "Known artists", "<Half>"),
            field("batch", "Batch size", "<5>"),
            Row::Rule,
            field("listened", "Listened", "<Any time>"),
            field("released", "Released", "<Any year>"),
            field("plays", "Song plays", "<Any>"),
            field("listeners", "Artist listeners", "<Any>"),
            Row::Rule,
            Row::View,
            Row::Rule,
            Row::Button(Action::Toggle),
            Row::Button(Action::Next),
            Row::Button(Action::Reset),
        ];
        Self {
            rows,
            focused: 0,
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

    pub fn focused(&self) -> &Row {
        &self.rows[self.focused]
    }

    pub fn focus(&mut self, name: &str) {
        if let Some(index) = self
            .rows
            .iter()
            .position(|row| matches!(row, Row::Field(field) if field.name == name))
        {
            self.focused = index;
        }
    }

    /// Focus the row at this place, if there is one.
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

    pub fn step(&mut self, down: bool, wrap: bool) {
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

    /// Show what the player knows, except where the user is typing.
    pub fn fill(&self, ctx: &Ctx, session: &GxSession) {
        for field in self.fields() {
            let value = session.inputs.get(field.name).map_or("", String::as_str);
            if !ctx.input.is_active(field.buffer) && ctx.input.value(field.buffer) != value {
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
        look: &Look,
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

        for (index, y) in (self.offset..self.rows.len()).zip(0..rows) {
            let focused = index == self.focused;
            let line = Rect::new(area.x, area.y + y, area.width, 1);
            let style = if focused { look.selected } else { look.text };
            match &self.rows[index] {
                Row::Rule => rule(buf, line, 0, look.line),
                Row::Field(field) => {
                    let label = aligned_label(field.label, label_width);
                    let typing = ctx.input.is_active(field.buffer);
                    Input::builder()
                        .ctx(ctx)
                        .buffer_id(field.buffer)
                        .borderless(true)
                        .label(&label)
                        .placeholder(field.empty)
                        .focused(typing)
                        .label_style(if typing { look.active } else { style })
                        .input_style(if typing { look.text } else { style })
                        .build()
                        .render(line, buf);
                    if session.problems.contains_key(field.name) && !typing && line.width > 1 {
                        let mark = Rect {
                            x: line.right() - 1,
                            width: 1,
                            ..line
                        };
                        put(buf, mark, 0, "!", look.selected);
                    }
                }
                Row::View => {
                    let label = aligned_label("View", label_width);
                    Input::new_static()
                        .ctx(ctx)
                        .text(&view.compared().row())
                        .borderless(true)
                        .label(&label)
                        .label_style(style)
                        .input_style(style)
                        .call()
                        .render(line, buf);
                }
                Row::Button(action) => Button::default()
                    .label(match action {
                        Action::Toggle if session.on => "Stop",
                        Action::Toggle => "Start",
                        Action::Next => "New batch",
                        Action::Reset => "Reset",
                    })
                    .label_alignment(Alignment::Left)
                    .style(style)
                    .render(line, buf),
            }
        }
    }
}
