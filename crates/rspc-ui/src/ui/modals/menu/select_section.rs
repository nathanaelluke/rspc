use anyhow::Result;
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::Style,
};

use super::{Section, rows::Rows};
use crate::ctx::Ctx;

/// Rows that share one action, which receives the chosen row.
#[derive(derive_more::Debug)]
pub struct SelectSection {
    pub(super) items: Vec<String>,
    pub(super) rows: Rows,
    #[debug(skip)]
    on_confirm: Option<Box<dyn FnOnce(&Ctx, String) -> Result<()> + Send + Sync + 'static>>,
}

impl SelectSection {
    pub fn new(current_item_style: Style) -> Self {
        Self {
            items: Vec::new(),
            rows: Rows::new(current_item_style),
            on_confirm: None,
        }
    }

    pub fn action(
        &mut self,
        on_confirm: impl FnOnce(&Ctx, String) -> Result<()> + Send + Sync + 'static,
    ) -> &mut Self {
        self.on_confirm = Some(Box::new(on_confirm));
        self
    }

    pub fn add_item(&mut self, item: String) -> &mut Self {
        self.items.push(item);
        self
    }

    pub fn add_max_height(&mut self, height: usize) -> &mut Self {
        self.rows.max_height = Some(height);
        self
    }
}

impl Section for SelectSection {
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
        if let Some(selected_idx) = self.rows.state.get_selected()
            && let Some(cb) = self.on_confirm.take()
        {
            (cb)(ctx, self.items[selected_idx].clone())?;
            return Ok(true);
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
        let labels = self.items.iter().map(String::as_str);
        self.rows.render(labels, area, buf, filter, ctx);
    }

    fn left_click(&mut self, position: Position, _ctx: &Ctx) {
        self.rows.click(position);
    }

    fn double_click(&mut self, _pos: Position, ctx: &Ctx) -> Result<bool> {
        self.confirm(ctx)
    }

    fn item_labels_iter(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        Box::new(self.items.iter().map(String::as_str))
    }
}
