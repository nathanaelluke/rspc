use anyhow::Result;
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Position, Rect},
    style::Style,
    text::Text,
    widgets::{StatefulWidget, Widget},
};

use super::Section;
use crate::{
    ctx::Ctx,
    ui::widgets::button::{Button, ButtonGroup, ButtonGroupState},
};

#[derive(derive_more::Debug, Default)]
pub struct MultiActionSection<'a> {
    items: Vec<MultiActionItem<'a>>,
    area: Rect,
    selected_idx: Option<usize>,
    current_item_style: Style,
    #[debug(skip)]
    actions: Vec<(
        &'a str,
        Option<Box<dyn FnOnce(&Ctx, String) + Send + Sync + 'static>>,
    )>,
}

#[derive(derive_more::Debug)]
struct MultiActionItem<'a> {
    label: String,
    buttons: ButtonGroup<'a>,
    buttons_state: ButtonGroupState,
}

impl<'a> MultiActionSection<'a> {
    pub fn new(current_item_style: Style) -> Self {
        Self {
            items: Vec::new(),
            area: Rect::default(),
            selected_idx: None,
            current_item_style,
            actions: Vec::new(),
        }
    }

    pub fn add_item(mut self, label: impl Into<String>) -> Self {
        self.items.push(MultiActionItem {
            label: label.into(),
            buttons: ButtonGroup::default().spacing(1),
            buttons_state: ButtonGroupState::default(),
        });
        self
    }

    pub fn add_action(
        mut self,
        label: &'a str,
        action: impl FnOnce(&Ctx, String) + Send + Sync + 'static,
    ) -> Self {
        self.actions.push((label, Some(Box::new(action))));
        self
    }

    pub fn build(&mut self) {
        for item in &mut self.items {
            for (label, _) in &self.actions {
                item.buttons.add_button(Button::default().label(label));
            }
        }
    }

    fn select_at(&mut self, position: Position) -> bool {
        if !self.area.contains(position) {
            return false;
        }
        let idx = usize::from(position.y - self.area.y);
        if idx >= self.items.len() {
            return false;
        }
        self.selected_idx = Some(idx);
        if let Some(item) = self.items.get_mut(idx)
            && let Some(button) = item.buttons.get_button_idx_at(position)
        {
            item.buttons_state.select(button);
        }
        true
    }
}

impl Section for MultiActionSection<'_> {
    fn down(&mut self) -> bool {
        self.selected_idx = match self.selected_idx {
            Some(idx) if idx + 1 == self.items.len() => None,
            Some(idx) => Some(idx + 1),
            None => Some(0),
        };

        self.selected_idx.is_some()
    }

    fn up(&mut self) -> bool {
        self.selected_idx = match self.selected_idx {
            Some(0) => None,
            Some(idx) => Some(idx.saturating_sub(1)),
            None => Some(self.items.len().saturating_sub(1)),
        };

        self.selected_idx.is_some()
    }

    fn right(&mut self) {
        if let Some(idx) = self.selected_idx {
            self.items[idx].buttons_state.next();
        }
    }

    fn left(&mut self) {
        if let Some(idx) = self.selected_idx {
            self.items[idx].buttons_state.prev();
        }
    }

    fn selected(&self) -> Option<usize> {
        self.selected_idx
    }

    fn select(&mut self, idx: usize) {
        self.selected_idx = Some(idx);
    }

    fn unselect(&mut self, _ctx: &Ctx) {
        self.selected_idx = None;
    }

    fn confirm(&mut self, ctx: &Ctx) -> Result<bool> {
        if let Some(selected_idx) = self.selected_idx {
            let item = &self.items[selected_idx];
            if let Some(cb) = self.actions[item.buttons_state.selected].1.take() {
                (cb)(ctx, item.label.clone());
                return Ok(true);
            }
        }

        Ok(false)
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn preferred_height(&self) -> u16 {
        self.items.len() as u16
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, filter: Option<&str>, ctx: &Ctx) {
        self.area = area;

        for ((idx, item), row) in self.items.iter_mut().enumerate().zip(area.rows()) {
            let mut text = Text::raw(&item.label);

            if self.selected_idx == Some(idx) {
                text = text.style(self.current_item_style);
            } else if let Some(f) = filter
                && item.label.to_lowercase().contains(f)
            {
                text = text.style(ctx.config.theme.highlighted_item_style);
            }

            let [label_area, buttons_area] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .spacing(1)
                    .areas(row);

            text.render(label_area, buf);

            if self.selected_idx == Some(idx) {
                item.buttons.set_active_style(self.current_item_style);
            } else {
                item.buttons.set_active_style(Style::default());
            }

            item.buttons
                .render(buttons_area, buf, &mut item.buttons_state);
        }
    }

    fn left_click(&mut self, position: Position, _ctx: &Ctx) {
        self.select_at(position);
    }

    fn double_click(&mut self, pos: Position, ctx: &Ctx) -> Result<bool> {
        if self.select_at(pos) {
            self.confirm(ctx)
        } else {
            Ok(false)
        }
    }

    fn item_labels_iter(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        Box::new(self.items.iter().map(|i| i.label.as_str()))
    }
}
