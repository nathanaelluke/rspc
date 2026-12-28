use anyhow::Result;
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Style,
};

use super::{Section, library::LibraryRequest, rows::Rows};
use crate::ctx::Ctx;

/// Rows that each have their own action, or share one action receiving the
/// chosen row's label.
#[derive(Default, derive_more::Debug)]
pub struct ListSection {
    pub(super) items: Vec<MenuItem>,
    pub(super) rows: Rows,
    pub(super) library: Option<LibraryRequest>,
    #[debug(skip)]
    on_select: Option<Box<dyn FnOnce(&Ctx, String) -> Result<()> + Send + Sync + 'static>>,
}

#[derive(derive_more::Debug)]
pub struct MenuItem {
    pub label: String,
    #[debug(skip)]
    pub on_confirm: Option<Box<dyn FnOnce(&Ctx) -> Result<()> + Send + Sync + 'static>>,
}

impl ListSection {
    pub fn new(current_item_style: Style) -> Self {
        Self {
            rows: Rows::new(current_item_style),
            ..Self::default()
        }
    }

    pub fn item(
        mut self,
        label: impl Into<String>,
        on_confirm: impl FnOnce(&Ctx) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.add_item(label, on_confirm);
        self
    }

    pub fn add_item(
        &mut self,
        label: impl Into<String>,
        on_confirm: impl FnOnce(&Ctx) -> Result<()> + Send + Sync + 'static,
    ) -> &mut Self {
        self.items.push(MenuItem {
            label: label.into(),
            on_confirm: Some(Box::new(on_confirm)),
        });
        self
    }

    pub fn add_choice(&mut self, label: impl Into<String>) -> &mut Self {
        self.items.push(MenuItem {
            label: label.into(),
            on_confirm: None,
        });
        self
    }

    pub fn action(
        &mut self,
        on_confirm: impl FnOnce(&Ctx, String) -> Result<()> + Send + Sync + 'static,
    ) -> &mut Self {
        self.on_select = Some(Box::new(on_confirm));
        self
    }

    pub fn add_max_height(&mut self, height: usize) -> &mut Self {
        self.rows.max_height = Some(height);
        self
    }
}

impl Section for ListSection {
    fn down(&mut self) -> bool {
        self.rows.down()
    }

    fn up(&mut self) -> bool {
        self.rows.up()
    }

    fn selected(&self) -> Option<usize> {
        self.rows.state.get_selected()
    }

    fn select(&mut self, idx: usize) {
        self.rows.state.select(Some(idx), 0);
    }

    fn unselect(&mut self, _ctx: &Ctx) {
        self.rows.unselect();
    }

    fn confirm(&mut self, ctx: &Ctx) -> Result<bool> {
        if let Some(selected_idx) = self.rows.state.get_selected() {
            if let Some(cb) = self.items[selected_idx].on_confirm.take() {
                (cb)(ctx)?;
                return Ok(true);
            }
            if let Some(cb) = self.on_select.take() {
                (cb)(ctx, self.items[selected_idx].label.clone())?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn preferred_height(&self) -> u16 {
        self.rows.preferred_height(self.items.len())
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, filter: Option<&str>, ctx: &Ctx) {
        let labels = self.items.iter().map(|item| item.label.as_str());
        self.rows.render(labels, area, buf, filter, ctx);
    }

    fn left_click(&mut self, position: Position, _ctx: &Ctx) {
        self.rows.click(position);
    }

    fn double_click(&mut self, pos: Position, ctx: &Ctx) -> Result<bool> {
        if self.rows.click(pos) {
            self.confirm(ctx)
        } else {
            Ok(false)
        }
    }

    fn item_labels_iter(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        Box::new(self.items.iter().map(|i| i.label.as_str()))
    }
}
