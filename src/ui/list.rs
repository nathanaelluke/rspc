//! A list with a cursor, marks and a filter.
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use std::{collections::BTreeSet, ops::RangeInclusive};

use super::{
    input::{TextInput, Typed},
    keys::Action,
    widgets::LINE,
};

pub trait Row {
    /// What the filter looks at.
    fn text(&self) -> String;
}

#[derive(Debug)]
pub struct List<T> {
    pub items: Vec<T>,
    pub cursor: usize,
    pub offset: usize,
    height: usize,
    pub marked: BTreeSet<usize>,
    /// Where a range began that still follows the cursor.
    anchor: Option<usize>,
    pub filter: Option<TextInput>,
}

impl<T> Default for List<T> {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl<T> List<T> {
    pub fn new(items: Vec<T>) -> Self {
        Self {
            items,
            cursor: 0,
            offset: 0,
            height: 0,
            marked: BTreeSet::new(),
            anchor: None,
            filter: None,
        }
    }

    pub fn selected(&self) -> Option<&T> {
        self.items.get(self.cursor)
    }

    fn max_offset(&self) -> usize {
        self.items.len().saturating_sub(self.height)
    }

    /// Scroll as little as possible to show the cursor.
    fn show_cursor(&mut self) {
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
        let first = (self.cursor + 1).saturating_sub(self.height.max(1));
        self.offset = (self.offset.max(first).min(self.cursor)).min(self.max_offset());
    }

    pub fn set_height(&mut self, height: u16) {
        self.height = height.into();
        self.show_cursor();
    }

    pub fn select(&mut self, index: usize) {
        self.cursor = index;
        self.show_cursor();
        if let Some(anchor) = self.anchor
            && !self.items.is_empty()
        {
            self.marked = (anchor.min(self.cursor)..=anchor.max(self.cursor)).collect();
        }
    }

    pub fn center(&mut self) {
        self.offset = (self.cursor.saturating_sub(self.height / 2)).min(self.max_offset());
    }

    /// Scroll with the mouse. The cursor stays inside of the visible part.
    pub fn scroll(&mut self, down: bool) {
        let offset = if down {
            (self.offset + 1).min(self.max_offset())
        } else {
            self.offset.saturating_sub(1)
        };
        if offset != self.offset {
            self.offset = offset;
            let last = (offset + self.height).saturating_sub(1);
            self.select(self.cursor.clamp(offset, last.max(offset)));
        }
    }

    pub fn row_at(&self, area: Rect, y: u16) -> Option<usize> {
        let index = usize::from(y.checked_sub(area.y)?) + self.offset;
        (index < self.items.len()).then_some(index)
    }

    pub fn visible(&self) -> std::ops::Range<usize> {
        self.offset..(self.offset + self.height).min(self.items.len())
    }

    /// Stop extending a range. Returns whether there was one.
    pub fn finish_range(&mut self) -> bool {
        self.anchor.take().is_some()
    }

    pub fn unmark(&mut self) {
        self.anchor = None;
        self.marked.clear();
    }

    /// Everything, or what is marked, or else what is under the cursor.
    pub fn chosen(&self, all: bool) -> Vec<(usize, &T)> {
        let indices: Vec<_> = if all {
            (0..self.items.len()).collect()
        } else if self.marked.is_empty() {
            vec![self.cursor]
        } else {
            self.marked.iter().copied().collect()
        };
        let items = indices.into_iter();
        items
            .filter_map(|index| Some((index, self.items.get(index)?)))
            .collect()
    }

    /// Marked items that follow each other.
    pub fn ranges(&self) -> Vec<RangeInclusive<usize>> {
        let mut ranges: Vec<RangeInclusive<usize>> = Vec::new();
        for &index in &self.marked {
            match ranges.last_mut() {
                Some(range) if range.end() + 1 == index => *range = *range.start()..=index,
                _ => ranges.push(index..=index),
            }
        }
        ranges
    }

    /// Move the marked items, or the one under the cursor, by one. Returns what
    /// moved and to which position, in the order in which to do it.
    pub fn move_chosen(&mut self, down: bool) -> Vec<(RangeInclusive<usize>, usize)> {
        self.finish_range();
        let single = self.marked.is_empty();
        let mut ranges = self.ranges();
        if single {
            ranges.push(self.cursor..=self.cursor);
        }
        let last = ranges
            .last()
            .is_none_or(|range| range.end() + 1 >= self.items.len());
        if if down { last } else { *ranges[0].start() == 0 } {
            return Vec::new();
        }
        let shift = |index: usize| if down { index + 1 } else { index - 1 };
        for range in &ranges {
            let (first, last) = (*range.start(), *range.end());
            if down {
                self.items[first..=last + 1].rotate_right(1);
            } else {
                self.items[first - 1..=last].rotate_left(1);
            }
        }
        if down {
            ranges.reverse();
        }
        self.marked = self.marked.iter().copied().map(shift).collect();
        let cursor = if single {
            shift(self.cursor)
        } else {
            let edge = if down {
                self.marked.last()
            } else {
                self.marked.first()
            };
            edge.copied().unwrap_or(self.cursor)
        };
        self.select(cursor);
        let moves = ranges.into_iter().map(|range| {
            let to = shift(*range.start());
            (range, to)
        });
        moves.collect()
    }

    /// Exchange the items, and keep the cursor and marks on the same ones.
    pub fn replace(&mut self, items: Vec<T>, same: impl Fn(&T, &T) -> bool) {
        let find = |index: usize| {
            let old = self.items.get(index)?;
            // The same song can be in a list more than once.
            let before = self.items[..index]
                .iter()
                .filter(|item| same(item, old))
                .count();
            let mut found = items.iter().enumerate().filter(|(_, item)| same(item, old));
            found.nth(before).map(|(index, _)| index)
        };
        let cursor = find(self.cursor).unwrap_or(self.cursor);
        self.marked = self
            .marked
            .iter()
            .filter_map(|index| find(*index))
            .collect();
        self.anchor = None;
        self.items = items;
        self.cursor = cursor;
        self.show_cursor();
    }
}

impl<T: Row> List<T> {
    /// Do what most lists do for this key. Returns false if it is something else.
    pub fn navigate(&mut self, action: Action) -> bool {
        let last = self.items.len().saturating_sub(1);
        let down = |by: usize| (self.cursor + by).min(last);
        let up = |by: usize| self.cursor.saturating_sub(by);
        let target = match action {
            Action::Down => down(1),
            Action::Up => up(1),
            Action::DownHalf => down(self.height / 2),
            Action::UpHalf => up(self.height / 2),
            Action::PageDown => down(self.height),
            Action::PageUp => up(self.height),
            Action::Top => 0,
            Action::Bottom => last,
            Action::NextResult | Action::PreviousResult => {
                self.next_match(action == Action::NextResult);
                return true;
            }
            Action::Search => {
                self.filter = Some(TextInput::typing());
                return true;
            }
            Action::Select => {
                if !self.finish_range()
                    && !self.marked.remove(&self.cursor)
                    && !self.items.is_empty()
                {
                    self.marked.insert(self.cursor);
                }
                return true;
            }
            Action::SelectRange => {
                if !self.finish_range() && !self.items.is_empty() {
                    self.anchor = Some(self.cursor);
                    self.select(self.cursor);
                }
                return true;
            }
            Action::InvertSelection => {
                self.finish_range();
                let marked = &self.marked;
                let all = 0..self.items.len();
                self.marked = all.filter(|index| !marked.contains(index)).collect();
                return true;
            }
            Action::Close if !self.marked.is_empty() => {
                self.unmark();
                return true;
            }
            _ => return false,
        };
        self.select(target);
        true
    }

    pub fn typed(&mut self, typed: Typed) {
        match typed {
            Typed::Added => {
                if let Some((index, _)) = self.matches().into_iter().find(|(_, found)| *found) {
                    self.select(index);
                }
            }
            Typed::Cancel => self.filter = None,
            _ => {}
        }
    }

    fn matches(&self) -> Vec<(usize, bool)> {
        let filter = self
            .filter
            .as_ref()
            .map(|filter| filter.text().to_lowercase());
        let found = |item: &T| {
            let filter = filter.as_ref();
            filter.is_some_and(|filter| item.text().to_lowercase().contains(filter))
        };
        self.items.iter().map(found).enumerate().collect()
    }

    fn next_match(&mut self, forward: bool) {
        let matches = self.matches();
        let (before, after) = matches.split_at(self.cursor.min(matches.len()));
        let mut others = after.iter().skip(1).chain(before);
        let next = if forward {
            others.find(|(_, found)| *found)
        } else {
            others.rfind(|(_, found)| *found)
        };
        if let Some((index, _)) = next {
            self.select(*index);
        }
    }

    /// Which visible items match the filter. The one under the cursor comes with its
    /// number among all matches.
    pub fn visible_matches(&self) -> Vec<(bool, Option<String>)> {
        if self.filter.is_none() {
            return vec![(false, None); self.visible().len()];
        }
        let matches = self.matches();
        let count = |matches: &[(usize, bool)]| matches.iter().filter(|(_, found)| *found).count();
        let number = |index: usize| format!(" [{}/{}]", count(&matches[..=index]), count(&matches));
        let visible = matches[self.visible()].iter();
        visible
            .map(|&(index, found)| {
                (
                    found,
                    (found && index == self.cursor).then(|| number(index)),
                )
            })
            .collect()
    }

    /// The filter while the user types it.
    pub fn input(&mut self) -> Option<&mut TextInput> {
        self.filter.as_mut().filter(|filter| filter.typing)
    }

    /// Draw the filter in the first row, if there is one. Returns the area below.
    pub fn render_filter(&mut self, buf: &mut Buffer, area: Rect) -> Rect {
        const PREFIX: &str = "[FILTER]: ";
        let (Some(filter), Some(row)) = (&mut self.filter, area.rows().next()) else {
            return area;
        };
        let style = Style::new().fg(LINE);
        let mut line = Line::styled(PREFIX, style);
        line.extend(filter.spans(area.width.saturating_sub(PREFIX.len() as u16), style));
        line.render(row, buf);
        Rect {
            y: area.y + 1,
            height: area.height - 1,
            ..area
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Row for &str {
        fn text(&self) -> String {
            (*self).to_owned()
        }
    }

    fn list(count: usize) -> List<&'static str> {
        let mut list = List::new(vec!["a", "b", "c", "d", "e", "f", "g", "h"][..count].to_vec());
        list.set_height(3);
        list
    }

    #[test]
    fn cursor_scrolls_the_list() {
        let mut list = list(8);
        list.navigate(Action::PageDown);
        assert_eq!((list.cursor, list.offset), (3, 1));
        list.navigate(Action::Bottom);
        assert_eq!((list.cursor, list.offset), (7, 5));
        list.scroll(false);
        assert_eq!((list.cursor, list.offset), (6, 4));
        list.items.truncate(2);
        list.set_height(3);
        assert_eq!((list.cursor, list.offset), (1, 0));
        assert_eq!(list.row_at(Rect::new(0, 5, 9, 3), 7), None);
        let mut empty = List::<&str>::default();
        for action in [
            Action::Down,
            Action::PageUp,
            Action::Bottom,
            Action::SelectRange,
        ] {
            empty.navigate(action);
        }
        assert!(empty.selected().is_none() && empty.marked.is_empty());
    }

    #[test]
    fn marks_and_ranges() {
        let mut list = list(8);
        list.select(2);
        list.navigate(Action::SelectRange);
        list.navigate(Action::Down);
        list.navigate(Action::SelectRange);
        list.navigate(Action::Bottom);
        list.navigate(Action::Select);
        assert_eq!(list.ranges(), [2..=3, 7..=7]);
        assert!(list.move_chosen(true).is_empty());
        assert_eq!(list.move_chosen(false), [(2..=3, 1), (7..=7, 6)]);
        assert_eq!(list.items, ["a", "c", "d", "b", "e", "f", "h", "g"]);
        assert_eq!(list.ranges(), [1..=2, 6..=6]);
        list.replace(vec!["h", "c", "x"], |a, b| a == b);
        assert_eq!(list.marked, [0, 1].into());
        assert_eq!(list.cursor, 1);
        assert!(list.navigate(Action::Close) && !list.navigate(Action::Close));
    }

    #[test]
    fn filter_jumps_between_matches() {
        let mut list = List::new(vec!["one", "two", "three", "TWO"]);
        list.set_height(4);
        list.navigate(Action::Search);
        list.filter.as_mut().unwrap().insert("tw");
        list.typed(Typed::Added);
        assert_eq!(list.cursor, 1);
        list.navigate(Action::NextResult);
        assert_eq!(list.visible_matches()[3], (true, Some(" [2/2]".into())));
        list.navigate(Action::NextResult);
        assert_eq!(list.cursor, 1);
        list.navigate(Action::PreviousResult);
        assert_eq!(list.cursor, 3);
        list.typed(Typed::Cancel);
        assert_eq!(list.visible_matches()[3], (false, None));
    }
}
