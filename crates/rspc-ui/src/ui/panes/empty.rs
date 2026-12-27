use anyhow::Result;
use ratatui::{Frame, layout::Rect};

use crate::{ctx::Ctx, ui::panes::Pane};

#[derive(Debug)]
pub struct EmptyPane;

impl Pane for EmptyPane {
    fn render(&mut self, _frame: &mut Frame, _area: Rect, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }
}
