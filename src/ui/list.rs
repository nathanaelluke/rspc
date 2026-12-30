//! A list with a cursor, marks and a filter.
use ratatui::{buffer::Buffer, layout::Rect, style::Style, text::Line, widgets::Widget};
use std::{collections::BTreeSet, ops::RangeInclusive};

use super::{
    input::{TextInput, Typed},
    keys::Action,
    options,
    widgets::{DIM, LINE},
};

pub trait Row {
    /// What the filter looks at.
    fn text(&self) -> String;
    fn album(&self) -> Option<String> {
        None
    }
    fn artist(&self) -> Option<String> {
        None
    }
}

/// What commands do with any list.
pub trait Rows {
    fn cursor(&self) -> usize;
    fn count(&self) -> usize;
    fn text(&self, index: usize) -> Option<String>;
    /// The artist under the cursor, or the name of the folder.
    fn artist(&self) -> Option<String>;
    fn select(&mut self, index: usize);
    /// The rows between the cursor and where this motion goes. In front of the target
    /// of some motions, the range ends already.
    fn span(&mut self, action: Action, count: Option<usize>) -> Option<RangeInclusive<usize>>;
    fn mark(&mut self, range: RangeInclusive<usize>);
    fn unmark(&mut self);
    fn marked(&self) -> usize;
    fn is_selecting(&self) -> bool;
    /// The range that is being marked, or else the last one.
    fn selection(&self) -> Option<RangeInclusive<usize>>;
    /// Mark all rows that contain a text, or all others. Returns how many there are.
    fn mark_matching(&mut self, text: &str, others: bool) -> usize;
    /// Search for a text from outside of the list.
    fn search(&mut self, text: &str, forward: bool);
    fn forget_search(&mut self);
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
    /// The ends of the last range. The cursor was on the second one.
    last_range: Option<(usize, usize)>,
    /// Where the cursor was before a search.
    origin: usize,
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
            last_range: None,
            origin: 0,
            filter: None,
        }
    }

    pub fn selected(&self) -> Option<&T> {
        self.items.get(self.cursor)
    }

    fn max_offset(&self) -> usize {
        self.items.len().saturating_sub(self.height)
    }

    /// How many rows stay visible above and below the cursor.
    fn margin(&self) -> usize {
        (options::get().scroll_off).min(self.height.saturating_sub(1) / 2)
    }

    /// Scroll as little as possible to show the cursor.
    fn show_cursor(&mut self) {
        self.cursor = self.cursor.min(self.items.len().saturating_sub(1));
        let margin = self.margin();
        let first = (self.cursor + 1 + margin).saturating_sub(self.height.max(1));
        let last = self.cursor.saturating_sub(margin);
        self.offset = (self.offset.max(first).min(last)).min(self.max_offset());
    }

    /// The visible rows without those that the cursor scrolls away from.
    fn inner_rows(&self) -> RangeInclusive<usize> {
        let margin = self.margin();
        let last = (self.offset + self.height).min(self.items.len());
        let first = self.offset + if self.offset > 0 { margin } else { 0 };
        let below = if last < self.items.len() { margin } else { 0 };
        first..=last.saturating_sub(1 + below).max(first)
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

    /// The cursor stays inside of the visible part.
    pub fn scroll(&mut self, down: bool) {
        self.scroll_by(down, 1);
    }

    fn scroll_by(&mut self, down: bool, rows: usize) {
        let offset = if down {
            (self.offset + rows).min(self.max_offset())
        } else {
            self.offset.saturating_sub(rows)
        };
        if offset != self.offset {
            self.offset = offset;
            let rows = self.inner_rows();
            self.select(self.cursor.clamp(*rows.start(), *rows.end()));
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
        let anchor = self.anchor.take();
        self.last_range = anchor
            .map(|anchor| (anchor, self.cursor))
            .or(self.last_range);
        anchor.is_some()
    }

    pub fn unmark(&mut self) {
        self.finish_range();
        self.marked.clear();
    }

    /// How wide the numbers of the rows are, with the space after them.
    pub fn number_width(&self) -> u16 {
        let options = options::get();
        if options.number || options.relative_number {
            self.items.len().to_string().len().max(2) as u16 + 1
        } else {
            0
        }
    }

    /// Draw the number of a row. Returns the area next to it.
    pub fn render_number(&self, buf: &mut Buffer, row: Rect, index: usize) -> Rect {
        let options = options::get();
        let width = self.number_width().min(row.width);
        if width > 0 {
            let distance = index.abs_diff(self.cursor);
            let number = match distance {
                0 if options.number => index + 1,
                _ if options.relative_number => distance,
                _ => index + 1,
            };
            let digits = usize::from(width - 1);
            buf.set_stringn(row.x, row.y, format!("{number:>digits$}"), digits, DIM);
        }
        Rect {
            x: row.x + width,
            width: row.width - width,
            ..row
        }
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

    /// How to move the marked items, or the one under the cursor, in front of what is
    /// at this place now. It has the same form as in [`List::move_chosen`], and the
    /// items are moved here as well.
    pub fn move_to(&mut self, to: usize) -> Vec<(RangeInclusive<usize>, usize)> {
        let mut ranges = self.ranges();
        if ranges.is_empty() {
            ranges.push(self.cursor..=self.cursor);
        }
        let (before, after): (Vec<_>, Vec<_>) =
            ranges.into_iter().partition(|range| *range.start() < to);
        let mut moves = Vec::new();
        let mut end = to;
        for range in before.into_iter().rev() {
            // The end can be inside of the range, which stays where it is then.
            end = end.max(range.end() + 1) - range.clone().count();
            moves.push((range, end));
        }
        let first = end;
        let mut start = to;
        for range in after {
            let length = range.clone().count();
            moves.push((range, start));
            start += length;
        }
        moves.retain(|(range, to)| range.start() != to);
        for (range, to) in &moves {
            let moved: Vec<_> = self.items.drain(range.clone()).collect();
            self.items.splice(to..to, moved);
        }
        self.unmark();
        self.select(first);
        moves
    }

    /// The row of the cursor once all marked items are gone.
    pub fn row_after_removal(&self) -> usize {
        self.cursor - self.marked.range(..self.cursor).count()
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
        self.finish_range();
        self.items = items;
        self.cursor = cursor;
        self.show_cursor();
    }
}

impl<T: Row> List<T> {
    /// Where a group of rows with the same album or artist ends or begins.
    fn group_edge(&self, from: usize, forward: bool, key: fn(&T) -> Option<String>) -> usize {
        let Some(item) = self.items.get(from) else {
            return from;
        };
        let wanted = key(item);
        let same = |item: &&T| key(item) == wanted;
        if forward {
            from + self.items[from..].iter().take_while(same).count()
        } else {
            from - self.items[..from].iter().rev().take_while(same).count()
        }
    }

    /// Where this action moves the cursor, and whether a range ends in front of it.
    fn target(&mut self, action: Action, count: Option<usize>) -> Option<(usize, bool)> {
        let times = count.unwrap_or(1).max(1);
        let last = self.items.len().saturating_sub(1);
        let down = |by: usize| (self.cursor + by).min(last);
        let up = |by: usize| self.cursor.saturating_sub(by);
        let half = count.unwrap_or(self.height / 2);
        let rows = self.inner_rows();
        let target = match action {
            Action::Down => down(times),
            Action::Up => up(times),
            Action::DownHalf => down(half),
            Action::UpHalf => up(half),
            Action::PageDown => down(self.height.saturating_mul(times)),
            Action::PageUp => up(self.height.saturating_mul(times)),
            Action::Top => times - 1,
            Action::Bottom => count.map_or(last, |row| row.saturating_sub(1)),
            Action::Percent => {
                let part = count?.clamp(1, 100) * self.items.len();
                part.div_ceil(100).saturating_sub(1)
            }
            Action::ScreenTop => (rows.start() + times - 1).min(*rows.end()),
            Action::ScreenMiddle => {
                let last = (self.offset + self.height).min(self.items.len());
                (self.offset + last.saturating_sub(1)) / 2
            }
            Action::ScreenBottom => (rows.end() + 1).saturating_sub(times).max(*rows.start()),
            Action::NextAlbum | Action::NextArtist => {
                let key = if action == Action::NextAlbum {
                    T::album
                } else {
                    T::artist
                };
                let edge = |from, _| self.group_edge(from, true, key);
                return Some(((0..times).fold(self.cursor, edge), true));
            }
            Action::PreviousAlbum | Action::PreviousArtist => {
                let key = if action == Action::PreviousAlbum {
                    T::album
                } else {
                    T::artist
                };
                // At the start of a group, it is about the one before.
                let edge = |from: usize, _| self.group_edge(from.saturating_sub(1), false, key);
                return Some(((0..times).fold(self.cursor, edge), true));
            }
            Action::NextResult | Action::PreviousResult => {
                if self.filter.is_none() {
                    let last = options::last_search();
                    self.filter = (!last.is_empty()).then(|| TextInput::new(&last));
                }
                let start = self.cursor;
                let mut found = None;
                for _ in 0..times {
                    let next = self.next_match(action == Action::NextResult);
                    found = next.or(found);
                    self.cursor = found.unwrap_or(start);
                }
                self.cursor = start;
                return Some((found?, true));
            }
            _ => return None,
        };
        Some((target.min(last), false))
    }

    /// The rows around the cursor with the same album or artist.
    fn object(&self, action: Action) -> Option<RangeInclusive<usize>> {
        let key = match action {
            Action::WholeAlbum => T::album,
            Action::WholeArtist => T::artist,
            _ => return None,
        };
        let end = self.group_edge(self.cursor, true, key);
        let first = self.group_edge(self.cursor, false, key);
        (first < end).then(|| first..=end - 1)
    }

    /// Mark a range that follows the cursor to its end.
    fn select_range(&mut self, from: usize, to: usize) {
        if !self.items.is_empty() {
            self.anchor = Some(from.min(self.items.len() - 1));
            self.select(to);
        }
    }

    /// Do what most lists do for this key. Returns false if it is something else.
    pub fn navigate(&mut self, action: Action, count: Option<usize>) -> bool {
        match action {
            Action::Search => {
                self.origin = self.cursor;
                self.filter = Some(TextInput::typing());
            }
            Action::Select => {
                if !self.finish_range()
                    && !self.marked.remove(&self.cursor)
                    && !self.items.is_empty()
                {
                    self.marked.insert(self.cursor);
                }
            }
            Action::SelectRange => {
                if !self.finish_range() {
                    let more = count.unwrap_or(1).saturating_sub(1);
                    self.select_range(self.cursor, self.cursor + more);
                }
            }
            Action::SelectAgain => {
                if let Some((from, to)) = self.last_range {
                    self.select_range(from, to);
                }
            }
            Action::OtherEnd => {
                if let Some(anchor) = self.anchor.replace(self.cursor) {
                    self.select(anchor);
                }
            }
            Action::WholeAlbum | Action::WholeArtist => {
                if let Some(range) = self.object(action) {
                    self.select_range(*range.start(), *range.end());
                }
            }
            Action::InvertSelection => {
                self.finish_range();
                let marked = &self.marked;
                let all = 0..self.items.len();
                self.marked = all.filter(|index| !marked.contains(index)).collect();
            }
            Action::ScrollDown | Action::ScrollUp => {
                self.scroll_by(action == Action::ScrollDown, count.unwrap_or(1));
            }
            Action::CursorToTop | Action::CursorToMiddle | Action::CursorToBottom => {
                if let Some(row) = count {
                    self.select(row.saturating_sub(1));
                }
                match action {
                    Action::CursorToTop => self.offset = self.cursor,
                    Action::CursorToMiddle => self.center(),
                    _ => self.offset = (self.cursor + 1).saturating_sub(self.height),
                }
                self.show_cursor();
            }
            Action::Close if !self.marked.is_empty() => self.unmark(),
            _ => match self.target(action, count) {
                Some((target, _)) => self.select(target),
                // There is no match, or no percentage.
                None => {
                    return matches!(
                        action,
                        Action::NextResult | Action::PreviousResult | Action::Percent
                    );
                }
            },
        }
        true
    }

    pub fn typed(&mut self, typed: Typed) {
        match typed {
            Typed::Added | Typed::Removed if options::get().incremental_search => {
                self.first_match();
            }
            Typed::Confirm => {
                let text = self.filter.take().map(|filter| filter.text().to_owned());
                let text = text.filter(|text| !text.is_empty());
                let text = text.unwrap_or_else(options::last_search);
                options::remember_search(&text);
                if !text.is_empty() {
                    self.filter = Some(TextInput::new(&text));
                    self.first_match();
                }
            }
            Typed::Cancel => {
                self.filter = None;
                self.select(self.origin);
            }
            _ => {}
        }
    }

    /// Go to the first match from where the search began.
    fn first_match(&mut self) {
        let matches = self.matches();
        let (before, after) = matches.split_at(self.origin.min(matches.len()));
        let before = before.iter().filter(|_| options::get().wrap_scan);
        let found = after.iter().chain(before).find(|(_, found)| *found);
        let index = found.map_or(self.origin, |(index, _)| *index);
        self.select(index);
    }

    fn matches(&self) -> Vec<(usize, bool)> {
        let filter = self.filter.as_ref().map_or("", TextInput::text);
        let found = finder(filter);
        let found = |item: &T| !filter.is_empty() && found(&item.text());
        self.items.iter().map(found).enumerate().collect()
    }

    fn next_match(&mut self, forward: bool) -> Option<usize> {
        let matches = self.matches();
        let (before, after) = matches.split_at(self.cursor.min(matches.len()));
        let mut after = after.iter().skip(1);
        let mut before = before.iter();
        let around = options::get().wrap_scan;
        let is_match = |item: &&(usize, bool)| item.1;
        let next = if forward {
            let next = after.find(is_match);
            next.or_else(|| before.find(is_match).filter(|_| around))
        } else {
            let next = before.rfind(is_match);
            next.or_else(|| after.rfind(is_match).filter(|_| around))
        };
        next.map(|(index, _)| *index)
    }

    /// Which visible items match the filter. The one under the cursor comes with its
    /// number among all matches.
    pub fn visible_matches(&self) -> Vec<(bool, Option<String>)> {
        if self.filter.is_none() {
            return vec![(false, None); self.visible().len()];
        }
        let matches = self.matches();
        let highlighted = options::get().highlight_search;
        let count = |matches: &[(usize, bool)]| matches.iter().filter(|(_, found)| *found).count();
        let number = |index: usize| format!(" [{}/{}]", count(&matches[..=index]), count(&matches));
        let visible = matches[self.visible()].iter();
        visible
            .map(|&(index, found)| {
                (
                    found && highlighted,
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
        const PREFIX: &str = "/";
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

/// What tells whether a text contains another one, with the options for searching.
fn finder(wanted: &str) -> impl Fn(&str) -> bool {
    let options = options::get();
    let uppercase = wanted.chars().any(char::is_uppercase);
    let ignore_case = options.ignore_case && !(options.smart_case && uppercase);
    let prepare = move |text: &str| {
        if ignore_case {
            text.to_lowercase()
        } else {
            text.to_owned()
        }
    };
    let wanted = prepare(wanted);
    move |text| prepare(text).contains(&wanted)
}

impl<T: Row> Rows for List<T> {
    fn cursor(&self) -> usize {
        self.cursor
    }
    fn count(&self) -> usize {
        self.items.len()
    }
    fn text(&self, index: usize) -> Option<String> {
        self.items.get(index).map(Row::text)
    }
    fn artist(&self) -> Option<String> {
        let row = self.selected()?;
        row.artist().or_else(|| Some(row.text()))
    }
    fn select(&mut self, index: usize) {
        List::select(self, index);
    }
    fn span(&mut self, action: Action, count: Option<usize>) -> Option<RangeInclusive<usize>> {
        if let Some(range) = self.object(action) {
            return Some(range);
        }
        let (target, exclusive) = self.target(action, count)?;
        let (first, end) = (self.cursor.min(target), self.cursor.max(target));
        let last = if exclusive { end.checked_sub(1)? } else { end };
        (first <= last && last < self.items.len()).then_some(first..=last)
    }
    fn mark(&mut self, range: RangeInclusive<usize>) {
        self.unmark();
        let end = self.items.len();
        self.marked = range.filter(|index| *index < end).collect();
    }
    fn unmark(&mut self) {
        List::unmark(self);
    }
    fn marked(&self) -> usize {
        self.marked.len()
    }
    fn is_selecting(&self) -> bool {
        self.anchor.is_some()
    }
    fn selection(&self) -> Option<RangeInclusive<usize>> {
        let now = self.anchor.map(|anchor| (anchor, self.cursor));
        let (from, to) = now.or(self.last_range)?;
        Some(from.min(to)..=from.max(to))
    }
    fn mark_matching(&mut self, text: &str, others: bool) -> usize {
        self.unmark();
        let found = finder(text);
        let items = self.items.iter().enumerate();
        let items = items.filter(|(_, item)| found(&item.text()) != others);
        self.marked = items.map(|(index, _)| index).collect();
        self.marked.len()
    }
    fn search(&mut self, text: &str, forward: bool) {
        options::remember_search(text);
        self.filter = Some(TextInput::new(text));
        let action = if forward {
            Action::NextResult
        } else {
            Action::PreviousResult
        };
        self.navigate(action, None);
    }
    fn forget_search(&mut self) {
        self.filter = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Row for &str {
        fn text(&self) -> String {
            (*self).to_owned()
        }
        fn album(&self) -> Option<String> {
            self.get(..1).map(str::to_owned)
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
        list.navigate(Action::PageDown, None);
        assert_eq!((list.cursor, list.offset), (3, 1));
        list.navigate(Action::Bottom, None);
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
            Action::NextAlbum,
            Action::PreviousAlbum,
            Action::ScreenBottom,
            Action::CursorToTop,
            Action::Percent,
        ] {
            empty.navigate(action, Some(3));
            assert_eq!(empty.span(action, Some(3)), None);
        }
        assert!(empty.selected().is_none() && empty.marked.is_empty());
    }

    #[test]
    fn motions_go_where_they_go_in_vim() {
        let mut list = list(8);
        for (action, count, cursor, offset) in [
            (Action::Down, Some(4), 4, 2),
            (Action::ScreenTop, None, 2, 2),
            (Action::ScreenBottom, None, 4, 2),
            (Action::ScreenMiddle, None, 3, 2),
            (Action::CursorToTop, None, 3, 3),
            (Action::CursorToBottom, None, 3, 1),
            (Action::CursorToMiddle, Some(5), 4, 3),
            (Action::ScrollDown, Some(2), 5, 5),
            (Action::Percent, Some(50), 3, 3),
            (Action::Bottom, Some(2), 1, 1),
            (Action::Top, Some(99), 7, 5),
        ] {
            assert!(list.navigate(action, count));
            assert_eq!((list.cursor, list.offset), (cursor, offset), "{action:?}");
        }
        options::change(crate::config::VimSettings {
            scroll_off: 1,
            ..options::get()
        });
        for (action, cursor, offset) in [
            (Action::Top, 0, 0),
            (Action::Down, 1, 0),
            (Action::Down, 2, 1),
            (Action::ScreenTop, 2, 1),
            (Action::Bottom, 7, 5),
            (Action::ScreenBottom, 7, 5),
        ] {
            list.navigate(action, None);
            assert_eq!((list.cursor, list.offset), (cursor, offset), "{action:?}");
        }
    }

    #[test]
    fn ranges_end_where_motions_go() {
        let mut list = List::new(vec!["a1", "a2", "b1", "b2", "b3", "c1"]);
        list.set_height(6);
        list.select(3);
        for (action, count, range) in [
            (Action::Down, None, Some(3..=4)),
            (Action::Up, Some(9), Some(0..=3)),
            (Action::Bottom, None, Some(3..=5)),
            (Action::NextAlbum, None, Some(3..=4)),
            (Action::NextAlbum, Some(2), Some(3..=5)),
            (Action::NextAlbum, Some(9), Some(3..=5)),
            (Action::PreviousAlbum, None, Some(2..=2)),
            (Action::PreviousAlbum, Some(2), Some(0..=2)),
            (Action::WholeAlbum, None, Some(2..=4)),
            (Action::Search, None, None),
        ] {
            assert_eq!(list.span(action, count), range, "{action:?}");
        }
        list.navigate(Action::NextAlbum, None);
        assert_eq!(list.cursor, 5);
        list.navigate(Action::NextAlbum, None);
        assert_eq!(list.cursor, 5);
        list.navigate(Action::PreviousAlbum, None);
        assert_eq!(list.cursor, 2);
    }

    #[test]
    fn marks_and_ranges() {
        let mut list = list(8);
        list.select(2);
        list.navigate(Action::SelectRange, None);
        list.navigate(Action::Down, None);
        list.navigate(Action::SelectRange, None);
        list.navigate(Action::Bottom, None);
        list.navigate(Action::Select, None);
        assert_eq!(list.ranges(), [2..=3, 7..=7]);
        assert!(list.move_chosen(true).is_empty());
        assert_eq!(list.move_chosen(false), [(2..=3, 1), (7..=7, 6)]);
        assert_eq!(list.items, ["a", "c", "d", "b", "e", "f", "h", "g"]);
        assert_eq!(list.ranges(), [1..=2, 6..=6]);
        list.replace(vec!["h", "c", "x"], |a, b| a == b);
        assert_eq!(list.marked, [0, 1].into());
        assert_eq!(list.cursor, 1);
        assert!(list.navigate(Action::Close, None) && !list.navigate(Action::Close, None));
    }

    #[test]
    fn marked_items_move_to_any_place() {
        for (marked, to, expected, cursor) in [
            (vec![1, 2], 0, "bcadefgh", 0),
            (vec![1, 2], 8, "adefghbc", 6),
            (vec![0, 3, 6], 5, "bceadgfh", 3),
            (vec![2, 3], 3, "abcdefgh", 2),
            (vec![], 3, "bcadefgh", 2),
        ] {
            let mut list = list(8);
            list.marked = marked.into_iter().collect();
            list.move_to(to);
            assert_eq!(
                (list.items.concat(), list.cursor),
                (expected.into(), cursor)
            );
        }
    }

    #[test]
    fn a_range_can_be_marked_again_from_both_ends() {
        let mut list = list(8);
        list.navigate(Action::SelectRange, Some(3));
        assert_eq!(list.selection(), Some(0..=2));
        list.navigate(Action::OtherEnd, None);
        assert_eq!((list.cursor, list.marked.len()), (0, 3));
        list.navigate(Action::Close, None);
        list.navigate(Action::Bottom, None);
        list.navigate(Action::SelectAgain, None);
        assert_eq!((list.cursor, list.marked.len()), (0, 3));
        assert_eq!(list.mark_matching("c", true), 7);
    }

    #[test]
    fn filter_jumps_between_matches() {
        options::change(crate::config::VimSettings::default());
        let mut list = List::new(vec!["one", "two", "three", "TWO"]);
        list.set_height(4);
        list.navigate(Action::Search, None);
        list.filter.as_mut().unwrap().insert("tw");
        list.typed(Typed::Added);
        assert_eq!(list.cursor, 1);
        list.typed(Typed::Confirm);
        list.navigate(Action::NextResult, None);
        assert_eq!(list.visible_matches()[3], (true, Some(" [2/2]".into())));
        list.navigate(Action::NextResult, None);
        assert_eq!(list.cursor, 1);
        list.navigate(Action::PreviousResult, None);
        assert_eq!(list.cursor, 3);
        assert_eq!(list.span(Action::PreviousResult, None), Some(1..=2));
        // Leaving a search goes back to where it began.
        list.navigate(Action::Search, None);
        list.filter.as_mut().unwrap().insert("one");
        list.typed(Typed::Added);
        assert_eq!(list.cursor, 0);
        list.typed(Typed::Cancel);
        assert_eq!(list.cursor, 3);
        assert_eq!(list.visible_matches()[3], (false, None));
        // The last search still works, also with other options.
        list.navigate(Action::PreviousResult, Some(2));
        assert_eq!(list.cursor, 3);
        options::set("noic").unwrap();
        options::set("nows").unwrap();
        list.navigate(Action::PreviousResult, None);
        assert_eq!(list.cursor, 1);
        list.navigate(Action::NextResult, None);
        assert_eq!(list.cursor, 1);
    }
}
