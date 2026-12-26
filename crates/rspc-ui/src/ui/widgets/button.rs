use ratatui::{
    layout::{Position, Rect},
    prelude::{Alignment, Constraint, Layout},
    style::Style,
    widgets::{Block, StatefulWidget, Widget},
};
use unicode_width::UnicodeWidthStr;

use super::get_line_offset;

#[derive(Debug)]
pub struct Button<'a> {
    label: &'a str,
    block: Option<Block<'a>>,
    style: Style,
    label_alignment: Alignment,
}

impl Default for Button<'_> {
    fn default() -> Self {
        Self {
            label_alignment: Alignment::Center,
            label: "",
            block: None,
            style: Style::default(),
        }
    }
}

impl<'a> Button<'a> {
    pub fn label(mut self, label: &'a str) -> Self {
        self.label = label;
        self
    }

    pub fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }

    pub fn style(mut self, style: Style) -> Self {
        self.style = style;
        self
    }

    pub fn label_alignment(mut self, alignment: Alignment) -> Self {
        self.label_alignment = alignment;
        self
    }
}

impl Widget for Button<'_> {
    fn render(mut self, area: ratatui::prelude::Rect, buf: &mut ratatui::prelude::Buffer) {
        (&mut self).render(area, buf);
    }
}

impl Widget for &mut Button<'_> {
    fn render(self, area: ratatui::prelude::Rect, buf: &mut ratatui::prelude::Buffer) {
        buf.set_style(area, self.style);
        let area = match &self.block {
            Some(b) => {
                let inner_area = b.inner(area);
                b.render(area, buf);
                inner_area
            }
            None => area,
        };

        if area.is_empty() {
            return;
        }

        let label_width = self.label.width() as u16;
        buf.set_stringn(
            area.left() + get_line_offset(label_width, area.width, self.label_alignment),
            area.top(),
            self.label,
            area.width.into(),
            self.style,
        );
    }
}

#[derive(Default, Debug)]
pub struct ButtonGroupState {
    pub selected: usize,
    button_count: usize,
}

#[derive(Debug)]
pub struct ButtonGroup<'a> {
    buttons: Vec<Button<'a>>,
    block: Option<Block<'a>>,
    active_style: Style,
    inactive_style: Style,
    areas: Vec<Rect>,
    spacing: u16,
}

impl Default for ButtonGroup<'_> {
    fn default() -> Self {
        Self {
            buttons: Vec::new(),
            block: None,
            active_style: Style::default().reversed(),
            inactive_style: Style::default(),
            areas: Vec::default(),
            spacing: 0,
        }
    }
}

impl StatefulWidget for &mut ButtonGroup<'_> {
    type State = ButtonGroupState;

    fn render(
        self,
        area: ratatui::prelude::Rect,
        buf: &mut ratatui::prelude::Buffer,
        state: &mut Self::State,
    ) {
        let area = match &self.block {
            Some(b) => {
                let inner_area = b.inner(area);
                b.render(area, buf);
                inner_area
            }
            None => area,
        };

        let button_count = self.buttons.len();
        let chunks = Layout::horizontal((0..button_count).map(|_| Constraint::Fill(1)))
            .spacing(self.spacing)
            .split(area);

        state.button_count = button_count;
        self.areas.clear();
        self.areas.extend_from_slice(&chunks);
        for (idx, (button, area)) in self.buttons.iter_mut().zip(chunks.iter()).enumerate() {
            button.style = if idx == state.selected {
                self.active_style
            } else {
                self.inactive_style
            };
            button.render(*area, buf);
        }
    }
}

impl<'a> ButtonGroup<'a> {
    pub fn buttons(mut self, buttons: Vec<Button<'a>>) -> Self {
        self.buttons = buttons;
        self
    }

    pub fn add_button(&mut self, button: Button<'a>) {
        self.buttons.push(button);
    }

    pub fn spacing(mut self, spacing: u16) -> Self {
        self.spacing = spacing;
        self
    }

    pub fn block(mut self, block: Block<'a>) -> Self {
        self.block = Some(block);
        self
    }

    pub fn active_style(mut self, style: Style) -> Self {
        self.active_style = style;
        self
    }

    pub fn inactive_style(mut self, style: Style) -> Self {
        self.inactive_style = style;
        self
    }

    pub fn set_active_style(&mut self, style: Style) {
        self.active_style = style;
    }

    pub fn get_button_idx_at(&self, position: Position) -> Option<usize> {
        self.areas.iter().position(|area| area.contains(position))
    }
}

impl ButtonGroupState {
    pub fn button_count(&self) -> usize {
        self.button_count
    }

    pub fn set_button_count(&mut self, count: usize) {
        self.button_count = count;
    }

    pub fn select(&mut self, value: usize) {
        self.selected = value.min(self.button_count.saturating_sub(1));
    }

    pub fn next(&mut self) {
        self.selected += 1;
        if self.selected >= self.button_count {
            self.selected = 0;
        }
    }

    pub fn prev(&mut self) {
        self.selected = self
            .selected
            .checked_sub(1)
            .unwrap_or(self.button_count.saturating_sub(1));
    }

    pub fn first(&mut self) {
        self.selected = 0;
    }

    pub fn last(&mut self) {
        self.selected = self.button_count.saturating_sub(1);
    }
}

#[cfg(test)]
mod tests {
    use ratatui::buffer::Buffer;

    use super::*;

    #[test]
    fn labels_are_centred_by_width_and_stay_inside_their_button() {
        let mut group = ButtonGroup::default().buttons(vec![
            Button::default().label("Größe"),
            Button::default().label("too long"),
        ]);
        let area = Rect::new(0, 0, 14, 1);
        let mut buf = Buffer::empty(Rect::new(0, 0, 16, 1));
        group.render(area, &mut buf, &mut ButtonGroupState::default());

        let text: String = buf.content().iter().map(|cell| cell.symbol()).collect();
        assert_eq!(text, " Größe too lon  ");
        assert_eq!(group.get_button_idx_at(Position::new(6, 0)), Some(0));
        assert_eq!(group.get_button_idx_at(Position::new(7, 0)), Some(1));
        assert_eq!(group.get_button_idx_at(Position::new(14, 0)), None);
    }
}
