// This is a "fork" of ratatui's Tabs widget

// The MIT License (MIT)
//
// Copyright (c) 2016-2022 Florian Dehau
// Copyright (c) 2023 The Ratatui Developers
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    prelude::Alignment,
    style::Style,
    symbols,
    text::{Line, Span},
    widgets::Widget,
};

use super::get_line_offset;

/// A row of tabs that scrolls to the selected one when space runs out.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Tabs<'a> {
    /// One title for each tab
    titles: Vec<Line<'a>>,
    /// The index of the selected tab
    selected: usize,
    /// The style used to draw the text
    style: Style,
    /// Style to apply to the selected item
    highlight_style: Style,
    /// Tab divider
    divider: Span<'a>,
    /// Alignment of the tabs
    pub alignment: Alignment,
    /// Distribute unused space across tab cells, including their backgrounds.
    fill: bool,
    first_visible: usize,
    /// Vec of areas that tabs were last rendered in
    pub areas: Vec<Rect>,
}

impl<'a> Tabs<'a> {
    pub fn new<T>(titles: Vec<T>) -> Tabs<'a>
    where
        T: Into<Line<'a>>,
    {
        let titles: Vec<_> = titles.into_iter().map(Into::into).collect();
        Tabs {
            selected: 0,
            style: Style::default(),
            highlight_style: Style::default(),
            divider: Span::raw(symbols::line::VERTICAL),
            alignment: Alignment::Left,
            fill: false,
            first_visible: 0,
            areas: vec![Rect::default(); titles.len()],
            titles,
        }
    }

    pub fn select(&mut self, selected: usize) -> &mut Self {
        self.selected = selected;
        self
    }

    pub fn style(mut self, style: Style) -> Tabs<'a> {
        self.style = style;
        self
    }

    pub fn highlight_style(mut self, style: Style) -> Tabs<'a> {
        self.highlight_style = style;
        self
    }

    pub fn divider<T>(mut self, divider: T) -> Tabs<'a>
    where
        T: Into<Span<'a>>,
    {
        self.divider = divider.into();
        self
    }

    pub fn alignment(mut self, alignment: Alignment) -> Tabs<'a> {
        self.alignment = alignment;
        self
    }

    pub fn fill(mut self, fill: bool) -> Self {
        self.fill = fill;
        self
    }

    fn render_filled(&mut self, first: usize, area: Rect, buf: &mut Buffer) {
        let available = usize::from(area.width);
        let mut used = 0;
        let mut end = first;
        for title in &self.titles[first..] {
            let width = title.width();
            if end != first && used + width > available {
                break;
            }
            used += width.min(available);
            end += 1;
        }
        let count = end - first;
        if count == 0 {
            return;
        }
        let extra = available.saturating_sub(used);
        let mut widths: Vec<_> = (first..end)
            .enumerate()
            .map(|(offset, index)| {
                self.titles[index].width().min(available)
                    + extra / count
                    + usize::from(offset < extra % count)
            })
            .collect();
        if count > 2 {
            // Give both ends equal, symmetric padding. Interior tabs absorb
            // the odd columns that cannot be split across two sides.
            let edge_extra = extra / count / 2 * 2;
            let mut spare = 0;
            for offset in [0, count - 1] {
                let width = self.titles[first + offset].width() + edge_extra;
                spare += widths[offset] - width;
                widths[offset] = width;
            }
            for offset in 0..spare {
                widths[1 + offset % (count - 2)] += 1;
            }
        }
        let mut x = area.x;
        for (offset, index) in (first..end).enumerate() {
            let title = &self.titles[index];
            let width = widths[offset] as u16;
            let cell = Rect::new(x, area.y, width, 1);
            let offset = width.saturating_sub(title.width() as u16) / 2;
            buf.set_line(x + offset, area.y, title, width);
            if index == self.selected {
                buf.set_style(cell, self.highlight_style);
            }
            self.areas[index] = cell;
            x += width;
        }
    }
}

impl Widget for &mut Tabs<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        buf.set_style(area, self.style);
        if area.height < 1 {
            return;
        }

        self.areas.fill(Rect::default());
        let gap = if self.fill { 0 } else { self.divider.width() };
        let total_width = self.titles.iter().map(Line::width).sum::<usize>()
            + gap * self.titles.len().saturating_sub(1);
        let mut first = 0;
        if total_width > usize::from(area.width) {
            let selected = self.selected.min(self.titles.len().saturating_sub(1));
            first = self.first_visible.min(selected);
            let mut width = self.titles[first..=selected]
                .iter()
                .map(Line::width)
                .sum::<usize>()
                + gap * (selected - first);
            while first < selected && width > usize::from(area.width) {
                width -= self.titles[first].width() + gap;
                first += 1;
            }
        }
        self.first_visible = first;

        if self.fill {
            self.render_filled(first, area, buf);
            return;
        }

        let visible_width = self.titles[first..].iter().map(Line::width).sum::<usize>()
            + gap * self.titles[first..].len().saturating_sub(1);
        let mut x = area.x + get_line_offset(visible_width as u16, area.width, self.alignment);

        for (i, title) in self.titles.iter().enumerate().skip(first) {
            if i > first {
                let remaining_width = area.right().saturating_sub(x);
                (x, _) = buf.set_span(x, area.top(), &self.divider, remaining_width);
            }
            let remaining_width = area.right().saturating_sub(x);
            if remaining_width == 0 {
                break;
            }
            let (end, _) = buf.set_line(x, area.top(), title, remaining_width);
            let cell = Rect::new(x, area.top(), end - x, 1);
            if i == self.selected {
                buf.set_style(cell, self.highlight_style);
            }
            self.areas[i] = cell;
            x = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;

    #[test]
    fn selected_tab_stays_visible_when_the_bar_is_narrow() {
        let mut tabs = Tabs::new(vec!["Queue", "Directories", "Artists"]).divider("");
        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = Buffer::empty(area);
        tabs.render(area, &mut buffer);
        tabs.select(2);
        tabs.render(area, &mut buffer);
        assert_eq!(tabs.areas[0], Rect::default());
        assert_eq!(tabs.areas[1], Rect::default());
        assert_eq!(tabs.areas[2].width, 7);
        let text = (0..7).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert_eq!(text, "Artists");
    }

    #[test]
    fn filled_tabs_cover_the_strip_and_have_matching_mouse_areas() {
        let area = Rect::new(2, 1, 33, 1);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 3));
        let mut tabs = Tabs::new(vec![" Queue ", " Search "])
            .divider("")
            .fill(true)
            .style(Style::default().bg(Color::DarkGray))
            .highlight_style(Style::default().bg(Color::Gray));
        tabs.select(1).render(area, &mut buffer);
        assert_eq!(tabs.areas[0].left(), area.left());
        assert_eq!(tabs.areas[0].right(), tabs.areas[1].left());
        assert_eq!(tabs.areas[1].right(), area.right());
        for x in tabs.areas[1].left()..area.right() {
            assert_eq!(buffer[(x, area.y)].bg, Color::Gray);
        }
    }

    #[test]
    fn filled_tabs_keep_the_selected_tab_visible_at_small_widths() {
        let area = Rect::new(0, 0, 10, 1);
        let mut buffer = Buffer::empty(area);
        let mut tabs = Tabs::new(vec![" Queue ", " Directories ", " Search "])
            .divider("")
            .fill(true);
        tabs.select(2).render(area, &mut buffer);
        assert_eq!(tabs.areas[..2], [Rect::default(); 2]);
        assert_eq!(tabs.areas[2], area);
    }

    #[test]
    fn end_tabs_have_equal_padding_on_both_sides() {
        let area = Rect::new(0, 0, 58, 1);
        let mut buffer = Buffer::empty(area);
        let mut tabs = Tabs::new(vec![
            "  Queue  ",
            "  Directories  ",
            "  Artists  ",
            "  Search  ",
        ])
        .divider("")
        .fill(true);
        tabs.render(area, &mut buffer);
        let padding = |index: usize| {
            let cell = tabs.areas[index];
            let text = (cell.left()..cell.right())
                .map(|x| buffer[(x, 0)].symbol())
                .collect::<String>();
            let left = text.len() - text.trim_start().len();
            let right = text.len() - text.trim_end().len();
            assert_eq!(left, right, "{text:?}");
            left
        };
        assert_eq!(padding(0), padding(3));
        assert_eq!(tabs.areas[0].left(), area.left());
        assert_eq!(tabs.areas[3].right(), area.right());
        for pair in tabs.areas.windows(2) {
            assert_eq!(pair[0].right(), pair[1].left());
        }
    }

    #[test]
    fn selected_labels_are_centered_at_every_filled_width() {
        let names = [
            "Queue",
            "Directories",
            "Artists",
            "Album Artists",
            "Albums",
            "Playlists",
            "Search",
        ];
        for width in 100..190 {
            for selected in 0..names.len() {
                let area = Rect::new(0, 0, width, 1);
                let mut buffer = Buffer::empty(area);
                let mut tabs = Tabs::new(names.iter().map(|name| format!("  {name}  ")).collect())
                    .divider("")
                    .fill(true);
                tabs.select(selected).render(area, &mut buffer);
                let cell = tabs.areas[selected];
                let text = (cell.left()..cell.right())
                    .map(|x| buffer[(x, 0)].symbol())
                    .collect::<String>();
                assert_eq!(text.trim(), names[selected]);
                let left = text.len() - text.trim_start().len();
                let right = text.len() - text.trim_end().len();
                assert!(left.abs_diff(right) <= 1, "width {width}, {text:?}");
                let visible = tabs
                    .areas
                    .iter()
                    .filter(|area| area.width > 0)
                    .collect::<Vec<_>>();
                assert_eq!(visible[0].left(), area.left());
                assert_eq!(visible.last().expect("visible tabs").right(), area.right());
                assert!(
                    visible
                        .windows(2)
                        .all(|pair| pair[0].right() == pair[1].left())
                );
            }
        }
    }

    #[test]
    fn selecting_tabs_only_changes_the_highlight_when_they_fit() {
        let names = [
            "Queue",
            "Directories",
            "Artists",
            "Album Artists",
            "Albums",
            "Playlists",
            "Search",
        ];
        for width in 100..190 {
            let area = Rect::new(0, 0, width, 1);
            let mut tabs = Tabs::new(names.iter().map(|name| format!("  {name}  ")).collect())
                .divider("")
                .fill(true);
            let mut buffer = Buffer::empty(area);
            tabs.render(area, &mut buffer);
            let positions = tabs.areas.clone();
            let text: Vec<_> = buffer
                .content
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect();
            for selected in 0..names.len() {
                let mut next = Buffer::empty(area);
                tabs.select(selected).render(area, &mut next);
                assert_eq!(tabs.areas, positions, "width {width}, selected {selected}");
                assert_eq!(
                    next.content
                        .iter()
                        .map(|cell| cell.symbol().to_owned())
                        .collect::<Vec<_>>(),
                    text
                );
            }
        }
    }

    #[test]
    fn narrow_bars_scroll_only_when_the_selection_leaves_the_visible_tabs() {
        let area = Rect::new(0, 0, 23, 1);
        let mut tabs = Tabs::new(vec![" Queue ", " Directories ", " Artists ", " Albums "])
            .divider("")
            .fill(true);
        let mut buffer = Buffer::empty(area);
        tabs.select(2).render(area, &mut buffer);
        let positions = tabs.areas.clone();
        tabs.select(1).render(area, &mut buffer);
        assert_eq!(tabs.areas, positions);
        tabs.select(0).render(area, &mut buffer);
        assert!(tabs.areas[0].width > 0);
    }

    #[test]
    fn tabs_that_fit_exactly_are_all_drawn_and_centred_with_their_dividers() {
        let mut tabs = Tabs::new(vec!["ab", "cd", "ef"])
            .divider("|")
            .alignment(Alignment::Center);
        tabs.select(2);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 8, 1));
        tabs.render(buffer.area, &mut buffer);
        assert_eq!(buffer, Buffer::with_lines(["ab|cd|ef"]));

        let mut buffer = Buffer::empty(Rect::new(0, 0, 12, 1));
        tabs.render(buffer.area, &mut buffer);
        assert_eq!(buffer, Buffer::with_lines(["  ab|cd|ef  "]));
        assert_eq!(tabs.areas[2], Rect::new(8, 0, 2, 1));
    }
}
