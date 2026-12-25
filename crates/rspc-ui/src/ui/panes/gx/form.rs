//! The text boxes and buttons, in the style of the search tab.
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Position, Rect},
    style::Style,
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

use super::{
    look::{Look, fit, put, rule},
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

/// The row to begin with.
const FIRST_BOX: usize = 2;
/// Between the two boxes of a range.
const BETWEEN: &str = " – ";

#[derive(Debug, Clone, Copy)]
struct TextBox {
    buffer: BufferId,
    /// What happens while it is empty.
    empty: &'static str,
}

#[derive(Debug)]
pub struct Field {
    /// Its name in the protocol.
    pub name: &'static str,
    label: &'static str,
    first: TextBox,
    /// The other end of a range.
    last: Option<TextBox>,
}

impl Field {
    fn boxes(&self) -> impl Iterator<Item = TextBox> {
        std::iter::once(self.first).chain(self.last)
    }

    /// What the player gets to know: "1990 to 2005", "1990 to" or "to 2005".
    pub fn value(&self, ctx: &Ctx) -> String {
        let text = |text_box: TextBox| ctx.input.value(text_box.buffer).trim().to_owned();
        let first = text(self.first);
        let last = self.last.map(text).unwrap_or_default();
        // Both ends may be typed into one box.
        let whole = first.contains(" to ") || first.starts_with("to ") || first.ends_with(" to");
        match (first.is_empty(), last.is_empty()) {
            (_, true) if self.last.is_none() || first.is_empty() || whole => first,
            (_, true) => format!("{first} to"),
            (true, false) => format!("to {last}"),
            (false, false) => format!("{first} to {last}"),
        }
    }

    fn split<'a>(&self, value: &'a str) -> (&'a str, &'a str) {
        if self.last.is_none() {
            return (value, "");
        }
        if let Some(first) = value.strip_suffix(" to") {
            return (first, "");
        }
        if let Some(last) = value.strip_prefix("to ") {
            return ("", last);
        }
        value.split_once(" to ").unwrap_or((value, ""))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Add songs to the queue.
    Add,
    /// Never let the queue end, or let it.
    Endless,
    Reset,
}

#[derive(Debug)]
pub enum Row {
    /// What the galaxy shows.
    View,
    Field(Field),
    Button(Action),
    Rule,
}

#[derive(Debug)]
pub struct Form {
    rows: Vec<Row>,
    focused: usize,
    /// The second box of a range is focused.
    at_last: bool,
    offset: usize,
    area: Rect,
    /// Where the second boxes begin.
    middle: u16,
}

impl Form {
    pub fn new(ctx: &Ctx) -> Self {
        let text_box = |empty| {
            let buffer = BufferId::new();
            ctx.input.create_buffer(buffer, None);
            TextBox { buffer, empty }
        };
        let field = |name, label, empty| {
            Row::Field(Field {
                name,
                label,
                first: text_box(empty),
                last: None,
            })
        };
        let range = |name, label| {
            Row::Field(Field {
                name,
                label,
                first: text_box("<Any>"),
                last: Some(text_box("<Any>")),
            })
        };
        let rows = vec![
            Row::View,
            Row::Rule,
            field("sound", "Vibe", "<Any>"),
            range("released", "Released"),
            range("plays", "Song plays"),
            range("listeners", "Artist listeners"),
            Row::Rule,
            field("heard", "Song heard", "<Half>"),
            field("known", "Artist heard", "<Half>"),
            Row::Rule,
            field("songs", "Songs", "<5>"),
            Row::Button(Action::Add),
            Row::Rule,
            Row::Button(Action::Endless),
            Row::Button(Action::Reset),
        ];
        Self {
            rows,
            focused: FIRST_BOX,
            at_last: false,
            offset: 0,
            area: Rect::default(),
            middle: 0,
        }
    }

    pub fn fields(&self) -> impl Iterator<Item = &Field> {
        self.rows.iter().filter_map(|row| match row {
            Row::Field(field) => Some(field),
            _ => None,
        })
    }

    pub fn owns(&self, id: BufferId) -> bool {
        self.fields()
            .flat_map(Field::boxes)
            .any(|text_box| text_box.buffer == id)
    }

    pub fn focused(&self) -> &Row {
        &self.rows[self.focused]
    }

    /// The box that typing goes to.
    pub fn buffer(&self) -> Option<BufferId> {
        let Row::Field(field) = self.focused() else {
            return None;
        };
        let last = field.last.filter(|_| self.at_last);
        Some(last.unwrap_or(field.first).buffer)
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
            self.at_last = at.x >= self.middle;
        }
        found
    }

    /// Go to the other box of a range. False if there is none.
    pub fn side(&mut self, last: bool) -> bool {
        let range = matches!(self.focused(), Row::Field(field) if field.last.is_some());
        if range {
            self.at_last = last;
        }
        range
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
            if field.boxes().any(|b| ctx.input.is_active(b.buffer)) {
                continue;
            }
            let value = session.inputs.get(field.name).map_or("", String::as_str);
            let (first, last) = field.split(value);
            for (text_box, text) in field.boxes().zip([first, last]) {
                if ctx.input.value(text_box.buffer) != text {
                    ctx.input.set_buffer(text.to_owned(), text_box.buffer);
                }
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
        // The label, a colon and two spaces.
        let start = (area.x + label_width as u16 + 3).min(area.right());
        let values = area.right() - start;
        // Boxes far apart would not look like one range.
        let half = (values.saturating_sub(BETWEEN.width() as u16) / 2).min(12);
        self.middle = start + half + 2;

        for (index, y) in (self.offset..self.rows.len()).zip(0..rows) {
            let focused = index == self.focused;
            let line = Rect::new(area.x, area.y + y, area.width, 1);
            let style = if focused { look.selected } else { look.text };
            let place = |x: u16, width: u16| Rect {
                x: x.min(area.right()),
                width: width.min(area.right().saturating_sub(x)),
                ..line
            };
            match &self.rows[index] {
                Row::Rule => rule(buf, line, 0, look.line),
                Row::View => {
                    let label = aligned_label("Map", label_width);
                    button(&format!("{label}  {}", view.name()), line, buf, style);
                }
                Row::Field(field) => {
                    let label = aligned_label(field.label, label_width);
                    let typing = field.boxes().any(|b| ctx.input.is_active(b.buffer));
                    let head = if typing { look.active } else { style };
                    let head_area = place(line.x, start - line.x);
                    buf.set_style(head_area, head);
                    put(buf, head_area, 0, &label, head);
                    if let Some(last) = field.last {
                        // Only the box that typing would go to is lit.
                        let lit = |lit| if lit { style } else { look.text };
                        let [near, far] = [place(start, half), place(start + half + 3, half)];
                        render_box(field.first, near, buf, ctx, lit(!self.at_last), look);
                        put(buf, place(start + half, 3), 0, BETWEEN, look.dim);
                        render_box(last, far, buf, ctx, lit(self.at_last), look);
                    } else {
                        render_box(field.first, place(start, values), buf, ctx, style, look);
                    }
                    if session.problems.contains_key(field.name) && !typing && line.width > 1 {
                        put(buf, place(line.right() - 1, 1), 0, "!", look.selected);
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

fn render_box(
    text_box: TextBox,
    area: Rect,
    buf: &mut Buffer,
    ctx: &Ctx,
    style: Style,
    look: &Look,
) {
    let typing = ctx.input.is_active(text_box.buffer);
    let style = if typing { look.text } else { style };
    if area.is_empty() {
        return;
    }
    buf.set_style(area, style);
    let text = ctx.input.value(text_box.buffer);
    if !typing && !text.is_empty() {
        // The beginning says more than the end, where the cursor was.
        put(buf, area, 0, &fit(&text, area.width.into()), style);
        return;
    }
    Input::builder()
        .ctx(ctx)
        .buffer_id(text_box.buffer)
        .borderless(true)
        .label("")
        .placeholder(text_box.empty)
        .focused(typing)
        .input_style(style)
        .build()
        .render(area, buf);
}
