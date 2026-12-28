use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Position, Rect},
    style::Style,
    text::Text,
    widgets::{ListState, StatefulWidget, Widget},
};

use crate::{ctx::Ctx, ui::dirstack::DirState};

/// Selection, scrolling and drawing shared by the sections that are plain lists.
#[derive(Debug, Default)]
pub struct Rows {
    pub state: DirState<ListState>,
    pub max_height: Option<usize>,
    area: Rect,
    current_item_style: Style,
}

impl Rows {
    pub fn new(current_item_style: Style) -> Self {
        Self {
            current_item_style,
            ..Self::default()
        }
    }

    /// Selects the next row. Returns false after leaving the last one.
    pub fn down(&mut self) -> bool {
        let last = self.state.content_len().unwrap_or(0).saturating_sub(1);
        if self.state.get_selected() == Some(last) {
            self.unselect();
            return false;
        }
        self.state.next(0, false);
        true
    }

    /// Selects the previous row. Returns false after leaving the first one.
    pub fn up(&mut self) -> bool {
        if self.state.get_selected() == Some(0) {
            self.unselect();
            return false;
        }
        self.state.prev(0, true);
        true
    }

    pub fn unselect(&mut self) {
        let offset = self.state.offset();
        self.state.inner.select(None);
        self.state.set_offset(offset);
    }

    pub fn click(&mut self, position: Position) -> bool {
        if self.area.contains(position) {
            let row = usize::from(position.y - self.area.y);
            if let Some(idx) = self.state.get_at_rendered_row(row) {
                self.state.select(Some(idx), 0);
                return true;
            }
        }
        false
    }

    pub fn preferred_height(&self, len: usize) -> u16 {
        self.max_height.map_or(len, |max| len.min(max)) as u16
    }

    pub fn render<'a>(
        &mut self,
        labels: impl ExactSizeIterator<Item = &'a str>,
        area: Rect,
        buf: &mut Buffer,
        filter: Option<&str>,
        ctx: &Ctx,
    ) {
        let len = labels.len();
        let scrollbar = ctx
            .config
            .as_styled_scrollbar()
            .filter(|_| self.max_height.is_some_and(|max| max < len));
        let [list_area, scrollbar_area] = if scrollbar.is_some() {
            Layout::horizontal([Constraint::Percentage(100), Constraint::Min(1)]).areas(area)
        } else {
            [area, Rect::default()]
        };
        self.area = list_area;

        self.state
            .set_content_and_viewport_len(len, list_area.height.into());
        let selected = self.state.get_selected();
        for ((idx, label), row) in labels
            .enumerate()
            .skip(self.state.offset())
            .zip(list_area.rows())
        {
            let mut text = Text::raw(label);
            if selected == Some(idx) {
                text = text.style(self.current_item_style);
            } else if filter.is_some_and(|filter| label.to_lowercase().contains(filter)) {
                text = text.style(ctx.config.theme.highlighted_item_style);
            }
            text.render(row, buf);
        }

        if let Some(scrollbar) = scrollbar {
            scrollbar.render(scrollbar_area, buf, self.state.as_scrollbar_state_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn rows_stay_inside_an_area_that_is_too_short(ctx: Ctx) {
        let mut rows = Rows::new(Style::default());
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 4));
        let labels = ["one", "two", "three", "four"];
        rows.state.set_content_len(Some(labels.len()));
        rows.state.select(Some(3), 0);

        rows.render(
            labels.into_iter(),
            Rect::new(0, 1, 5, 2),
            &mut buf,
            None,
            &ctx,
        );

        assert_eq!(
            buf,
            Buffer::with_lines(["     ", "three", "four ", "     "])
        );
        rows.click(Position::new(0, 1));
        assert_eq!(rows.state.get_selected(), Some(2));
        rows.click(Position::new(0, 3));
        assert_eq!(rows.state.get_selected(), Some(2));
    }
}
