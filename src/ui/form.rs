//! Rows of text boxes, choices and buttons, for the search and GX tabs.
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    text::Line,
    widgets::Widget,
};
use unicode_width::UnicodeWidthStr;

use super::{
    input::TextInput,
    keys::Action,
    widgets::{HIGHLIGHTED, SELECTED, TEXT, draw_rule, draw_text, fit_width},
};

#[derive(Debug)]
pub enum Kind {
    Field(TextInput),
    Choice,
    Button,
    Rule,
}

#[derive(Debug)]
pub struct Row {
    pub id: &'static str,
    label: &'static str,
    /// What an empty text box means, or the current choice.
    pub value: String,
    pub kind: Kind,
    /// The text cannot be used.
    pub problem: bool,
}

impl Row {
    fn new(id: &'static str, label: &'static str, value: &str, kind: Kind) -> Self {
        Self {
            id,
            label,
            value: value.to_owned(),
            kind,
            problem: false,
        }
    }
    pub fn field(id: &'static str, label: &'static str, empty: &str) -> Self {
        Self::new(id, label, empty, Kind::Field(TextInput::default()))
    }
    pub fn choice(id: &'static str, label: &'static str, value: &str) -> Self {
        Self::new(id, label, value, Kind::Choice)
    }
    pub fn button(id: &'static str, label: &'static str) -> Self {
        Self::new(id, label, "", Kind::Button)
    }
    pub fn rule() -> Self {
        Self::new("", "", "", Kind::Rule)
    }

    fn is_rule(&self) -> bool {
        matches!(self.kind, Kind::Rule)
    }
}

#[derive(Debug)]
pub struct Form {
    pub rows: Vec<Row>,
    pub focused: usize,
    offset: usize,
    area: Rect,
}

impl Form {
    pub fn new(rows: Vec<Row>) -> Self {
        Self {
            rows,
            focused: 0,
            offset: 0,
            area: Rect::default(),
        }
    }

    pub fn focused(&mut self) -> &mut Row {
        &mut self.rows[self.focused]
    }

    pub fn row(&mut self, id: &str) -> Option<&mut Row> {
        self.rows.iter_mut().find(|row| row.id == id)
    }

    /// The text boxes by ID.
    pub fn fields(&mut self) -> impl Iterator<Item = (&'static str, &mut TextInput)> {
        self.rows.iter_mut().filter_map(|row| match &mut row.kind {
            Kind::Field(input) => Some((row.id, input)),
            _ => None,
        })
    }

    /// What is in the text boxes and choices, to restore it later.
    pub fn texts(&self) -> Vec<String> {
        let text = |row: &Row| match &row.kind {
            Kind::Field(input) => input.text().to_owned(),
            _ => row.value.clone(),
        };
        self.rows.iter().map(text).collect()
    }

    pub fn set_texts(&mut self, texts: &[String]) {
        for (row, text) in self.rows.iter_mut().zip(texts) {
            match &mut row.kind {
                Kind::Field(input) => input.set(text),
                _ => row.value.clone_from(text),
            }
        }
    }

    /// The text box that is being edited.
    pub fn input(&mut self) -> Option<&mut TextInput> {
        self.fields()
            .map(|(_, input)| input)
            .find(|input| input.typing)
    }

    /// Start typing if a text box has the focus.
    pub fn edit(&mut self) -> bool {
        let Kind::Field(input) = &mut self.focused().kind else {
            return false;
        };
        input.typing = true;
        true
    }

    /// Returns whether the user was typing.
    pub fn stop_typing(&mut self) -> bool {
        self.input()
            .is_some_and(|input| std::mem::take(&mut input.typing))
    }

    pub fn focus_at(&mut self, at: Position) -> bool {
        let index = usize::from(at.y.saturating_sub(self.area.y)) + self.offset;
        let row = self.rows.get(index).filter(|_| self.area.contains(at));
        let found = row.is_some_and(|row| !row.is_rule());
        if found {
            self.focused = index;
        }
        found
    }

    pub fn scroll(&mut self, down: bool) {
        self.navigate(if down { Action::Down } else { Action::Up }, 1);
    }

    pub fn navigate(&mut self, action: Action, times: usize) -> bool {
        let others: Box<dyn Iterator<Item = usize>> = match action {
            Action::Down => Box::new(self.focused + 1..self.rows.len()),
            Action::Up => Box::new((0..self.focused).rev()),
            Action::Top => Box::new(0..self.rows.len()),
            Action::Bottom => Box::new((0..self.rows.len()).rev()),
            _ => return false,
        };
        let rows = others.filter(|index| !self.rows[*index].is_rule());
        if let Some(index) = rows.take(times).last() {
            self.focused = index;
        }
        true
    }

    pub fn render(&mut self, buf: &mut Buffer, area: Rect) {
        let height = usize::from(area.height).min(self.rows.len());
        self.area = Rect {
            height: height as u16,
            ..area
        };
        self.offset = (self.offset.min(self.focused))
            .min(self.rows.len() - height)
            .max((self.focused + 1).saturating_sub(height));
        let labels = self
            .rows
            .iter()
            .filter(|row| !matches!(row.kind, Kind::Button));
        let label_width = labels.map(|row| row.label.width()).max().unwrap_or(0);
        let label_width = label_width.min(area.width.saturating_sub(11).into());
        // After the label come a colon and two spaces.
        let start = (label_width as u16 + 3).min(area.width);
        for ((index, row), line) in self
            .rows
            .iter_mut()
            .enumerate()
            .skip(self.offset)
            .zip(self.area.rows())
        {
            let typing = matches!(&row.kind, Kind::Field(input) if input.typing);
            let selected = index == self.focused && !typing;
            let style = if selected { SELECTED } else { TEXT.into() };
            buf.set_style(line, style);
            let label = &row.label[..row.label.floor_char_boundary(label_width)];
            let label = format!("{label:label_width$}:");
            let label_area = Rect {
                width: start,
                ..line
            };
            let value_area = Rect {
                x: line.x + start,
                width: line.width - start,
                ..line
            };
            match &mut row.kind {
                Kind::Rule => draw_rule(buf, line, 0),
                Kind::Button => draw_text(buf, line, 0, row.label, style),
                Kind::Choice => {
                    draw_text(buf, label_area, 0, &label, style);
                    draw_text(buf, value_area, 0, &row.value, style);
                }
                Kind::Field(input) if input.typing => {
                    draw_text(buf, label_area, 0, &label, HIGHLIGHTED);
                    let text = Line::from(input.spans(value_area.width, TEXT.into()));
                    text.render(value_area, buf);
                }
                Kind::Field(input) => {
                    draw_text(buf, label_area, 0, &label, style);
                    let text = if input.text().is_empty() {
                        &row.value
                    } else {
                        input.text()
                    };
                    let text = fit_width(text, value_area.width.into());
                    draw_text(buf, value_area, 0, &text, style);
                    if row.problem && line.width > 1 {
                        draw_text(
                            buf,
                            Rect {
                                x: line.right() - 1,
                                width: 1,
                                ..line
                            },
                            0,
                            "!",
                            SELECTED,
                        );
                    }
                }
            }
        }
    }
}
