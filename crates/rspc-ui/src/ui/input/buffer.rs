use ratatui::{
    style::{Style, Stylize},
    text::Span,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::ui::input::{InputEvent, InputResultEvent};

#[derive(Debug, Default, Clone)]
pub(super) struct InputBuffer {
    value: String,
    /// Byte offset, always on a grapheme boundary.
    cursor: usize,
    /// Byte offset of the first grapheme shown when the value is too wide.
    view_start: usize,
}

#[derive(Default)]
struct Grapheme {
    offset: usize,
    len: usize,
}

impl InputBuffer {
    pub(super) fn new(initial_value: &str) -> Self {
        Self {
            value: initial_value.to_owned(),
            cursor: initial_value.len(),
            view_start: 0,
        }
    }

    pub(super) fn value(&self) -> &str {
        &self.value
    }

    pub(super) fn set_value(&mut self, new_value: String) {
        self.cursor = new_value.len();
        self.value = new_value;
        self.view_start = 0;
    }

    pub(super) fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
        self.view_start = 0;
    }

    pub(super) fn as_spans(
        &mut self,
        prefix: Option<&'static str>,
        available_width: impl Into<usize>,
        style: Style,
        is_active: bool,
    ) -> Vec<Span<'static>> {
        let value = &self.value;
        let cursor = self.cursor;
        let cursor_at_end = cursor == value.len();

        let columns = available_width
            .into()
            .saturating_sub(prefix.map_or(0, |p| p.width() + 1 /* the space after it */));
        if columns == 0 {
            return Vec::new();
        }
        let columns = columns.saturating_sub(usize::from(is_active && cursor_at_end));

        // At the end, scroll back as far as possible so that deleting text brings the
        // hidden beginning back into view.
        let earliest_start = if cursor_at_end {
            0
        } else {
            grapheme_start(value, self.view_start).min(cursor)
        };
        let start = start_of_fitting_tail(
            value,
            earliest_start,
            next_grapheme_boundary(value, cursor + 1),
            columns,
        );
        let end = end_of_fitting_head(value, start, columns);
        self.view_start = start;

        let mut result = Vec::new();
        if let Some(p) = prefix {
            result.push(Span::styled(p, style));
            result.push(Span::styled(" ", style));
        }

        let mut buf = String::new();
        for (idx, g) in value[start..end].grapheme_indices(true) {
            if is_active && start + idx == cursor {
                if !buf.is_empty() {
                    result.push(Span::styled(std::mem::take(&mut buf), style));
                }
                result.push(Span::styled(g.to_owned(), style).reversed());
            } else {
                buf.push_str(g);
            }
        }
        if !buf.is_empty() {
            result.push(Span::styled(buf, style));
        }

        if is_active && cursor_at_end {
            result.push(Span::styled("█", style));
        }

        result
    }

    pub(super) fn handle_input(&mut self, ev: Option<InputEvent>) -> InputResultEvent {
        let result = match ev {
            Some(InputEvent::Push(c)) => {
                self.value.insert(self.cursor, c);
                self.cursor += c.len_utf8();

                InputResultEvent::Push
            }
            // Delete
            Some(InputEvent::PopLeft) => {
                if self.cursor == 0 {
                    return InputResultEvent::NoChange;
                }

                let grapheme = self.current_grapheme();
                self.value
                    .drain(grapheme.offset..grapheme.offset + grapheme.len);
                self.cursor = grapheme.offset;

                InputResultEvent::Pop
            }
            Some(InputEvent::PopRight) => {
                if self.cursor == self.value.len() {
                    return InputResultEvent::NoChange;
                }

                let grapheme = self.next_grapheme();
                self.value
                    .drain(grapheme.offset..grapheme.offset + grapheme.len);

                InputResultEvent::Pop
            }
            Some(InputEvent::PopWordLeft) => {
                if self.cursor == 0 {
                    return InputResultEvent::NoChange;
                }

                let deletion_start = self
                    .value
                    .unicode_word_indices()
                    .find(|(idx, w)| {
                        // -1 so that the if cursor is at the start of a word, the word itself is
                        // not counted and instead the word before is considered
                        (*idx..*idx + w.len()).contains(&self.cursor.saturating_sub(1))
                    })
                    .map(|(idx, _)| idx)
                    .or_else(|| {
                        self.value
                            .unicode_word_indices()
                            .take_while(|(idx, _)| *idx < self.cursor)
                            .last()
                            .map(|(idx, _)| idx)
                    })
                    .unwrap_or(0);

                if deletion_start >= self.cursor {
                    return InputResultEvent::NoChange;
                }

                self.value.drain(deletion_start..self.cursor);
                self.cursor = deletion_start;

                InputResultEvent::Pop
            }
            Some(InputEvent::PopWordRight) => {
                if self.cursor >= self.value.len() {
                    return InputResultEvent::NoChange;
                }

                let bytes_to_drain = self
                    .value
                    .unicode_word_indices()
                    .find(|(idx, w)| (*idx..*idx + w.len()).contains(&self.cursor))
                    .map(|(idx, w)| w.len().saturating_sub(self.cursor.saturating_sub(idx)))
                    .or_else(|| {
                        self.value
                            .unicode_word_indices()
                            .find(|(idx, _)| idx > &self.cursor)
                            .map(|(idx, w)| idx.saturating_sub(self.cursor) + w.len())
                    })
                    .unwrap_or_else(|| self.value.len().saturating_sub(self.cursor));

                self.value.drain(self.cursor..self.cursor + bytes_to_drain);

                InputResultEvent::Pop
            }
            Some(InputEvent::DeleteToStart) => {
                if self.cursor == 0 {
                    return InputResultEvent::NoChange;
                }
                self.value.drain(0..self.cursor);
                self.cursor = 0;

                InputResultEvent::Pop
            }
            Some(InputEvent::DeleteToEnd) => {
                if self.cursor == self.value.len() {
                    return InputResultEvent::NoChange;
                }
                let grapheme = self.next_grapheme();
                self.value.drain(grapheme.offset..);
                self.cursor = self.value.len();

                InputResultEvent::Pop
            }

            // Movement
            Some(InputEvent::Back) => {
                self.cursor = self.current_grapheme().offset;
                InputResultEvent::NoChange
            }
            Some(InputEvent::Forward) => {
                let g = self.next_grapheme();
                self.cursor = (g.offset + g.len).min(self.value.len());
                InputResultEvent::NoChange
            }
            Some(InputEvent::Start) => {
                self.cursor = 0;
                InputResultEvent::NoChange
            }
            Some(InputEvent::End) => {
                self.cursor = self.value.len();
                InputResultEvent::NoChange
            }
            Some(InputEvent::BackWord) => {
                let prev = self.prev_word_boundary();
                self.cursor = prev;
                InputResultEvent::NoChange
            }
            Some(InputEvent::ForwardWord) => {
                let next = self.next_word_boundary();
                self.cursor = next.min(self.value.len());
                InputResultEvent::NoChange
            }
            None => InputResultEvent::NoChange,
        };

        // An edit can join the text on both sides of the cursor into one grapheme.
        self.cursor = next_grapheme_boundary(&self.value, self.cursor);

        result
    }

    fn next_word_boundary(&self) -> usize {
        self.value
            .unicode_word_indices()
            .find(|(idx, _)| idx > &self.cursor)
            .map_or(self.value.len(), |(idx, _)| idx)
    }

    fn prev_word_boundary(&self) -> usize {
        self.value
            .unicode_word_indices()
            .take_while(|(idx, _)| idx < &self.cursor)
            .last()
            .map_or(0, |(idx, _)| idx)
    }

    fn current_grapheme(&self) -> Grapheme {
        self.value
            .grapheme_indices(true)
            .take_while(|(idx, _)| idx < &self.cursor)
            .last()
            .map_or(Grapheme::default(), |(idx, g)| Grapheme {
                offset: idx,
                len: g.len(),
            })
    }

    fn next_grapheme(&self) -> Grapheme {
        self.value
            .grapheme_indices(true)
            .take_while(|(idx, _)| idx <= &self.cursor)
            .last()
            .map_or(Grapheme::default(), |(idx, g)| Grapheme {
                offset: idx,
                len: g.len(),
            })
    }
}

/// Start of the grapheme that contains `pos`.
fn grapheme_start(value: &str, pos: usize) -> usize {
    value
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .take_while(|i| *i <= pos)
        .last()
        .unwrap_or(0)
}

/// First grapheme boundary at or after `pos`.
fn next_grapheme_boundary(value: &str, pos: usize) -> usize {
    value
        .grapheme_indices(true)
        .map(|(i, _)| i)
        .find(|i| *i >= pos)
        .unwrap_or(value.len())
}

/// Earliest start, not before `earliest`, from which the text up to `end` fits.
fn start_of_fitting_tail(value: &str, earliest: usize, end: usize, columns: usize) -> usize {
    let mut used = 0;
    value[earliest..end]
        .grapheme_indices(true)
        .rev()
        .take_while(|(_, g)| {
            used += g.width();
            used <= columns
        })
        .last()
        .map_or(end, |(i, _)| earliest + i)
}

/// End of the text from `start` that fits.
fn end_of_fitting_head(value: &str, start: usize, columns: usize) -> usize {
    let mut used = 0;
    value[start..]
        .grapheme_indices(true)
        .take_while(|(_, g)| {
            used += g.width();
            used <= columns
        })
        .last()
        .map_or(start, |(i, g)| start + i + g.len())
}

#[cfg(test)]
mod test {
    use rstest::rstest;

    use super::*;

    mod view {
        use super::*;

        fn draw(
            input: &mut InputBuffer,
            width: usize,
            is_active: bool,
        ) -> (String, Option<String>) {
            let spans = input.as_spans(None, width, Style::default(), is_active);
            let cursor = spans
                .iter()
                .find(|span| **span == (*span).clone().reversed())
                .map(|span| span.content.to_string());
            (
                spans.iter().map(|span| span.content.as_ref()).collect(),
                cursor,
            )
        }

        #[rstest]
        #[case("hello world")]
        #[case("日本語のテキスト")]
        #[case("y̆es 👍🏽 no 👩‍👩‍👧 end")]
        fn the_cursor_is_always_visible(#[case] value: &str) {
            for width in 2..12 {
                let mut input = InputBuffer::new(value);
                for movement in [InputEvent::Back, InputEvent::Forward] {
                    for _ in 0..value.len() {
                        input.handle_input(Some(movement));
                        let (text, cursor) = draw(&mut input, width, true);
                        assert!(text.width() <= width, "{text:?} is wider than {width}");
                        if input.cursor == value.len() {
                            assert!(text.ends_with('█'), "{text:?}");
                        } else {
                            let expected = value[input.cursor..].graphemes(true).next();
                            assert_eq!(cursor.as_deref(), expected, "{text:?} at {width}");
                        }
                    }
                }
            }
        }

        #[test]
        fn an_inactive_input_has_no_cursor() {
            assert_eq!(
                draw(&mut make_input("hello", 2), 10, false),
                ("hello".into(), None)
            );
        }

        #[test]
        fn one_column_still_shows_the_cursor_at_the_end() {
            assert_eq!(draw(&mut make_input("hello", 5), 1, true).0, "█");
        }

        #[test]
        fn deleting_at_the_end_scrolls_the_beginning_back() {
            let mut input = InputBuffer::new("hello world");
            assert_eq!(draw(&mut input, 6, true).0, "world█");
            input.handle_input(Some(InputEvent::PopWordLeft));
            assert_eq!(draw(&mut input, 6, true).0, "ello █");
        }
    }

    #[test]
    fn an_edit_never_leaves_the_cursor_inside_a_grapheme() {
        // Without the zero width space, the accent belongs to the e.
        let mut input = make_input("e\u{200b}\u{301}z", 1);
        input.handle_input(Some(InputEvent::PopRight));
        assert_eq!(
            input.cursor,
            next_grapheme_boundary(&input.value, input.cursor)
        );

        // The two halves of a flag become one grapheme.
        let mut input = make_input("🇪", 0);
        input.handle_input(Some(InputEvent::Push('🇩')));
        assert_eq!(input.cursor, "🇩🇪".len());
        input.handle_input(Some(InputEvent::PopLeft));
        assert_eq!(input.value, "");
    }

    fn make_input(s: &str, pos: usize) -> InputBuffer {
        InputBuffer {
            value: s.to_owned(),
            cursor: pos,
            ..Default::default()
        }
    }

    mod pop_left {
        use super::*;

        #[test]
        fn pop_left_at_start_no_change() {
            let mut input = make_input("", 0);
            let res = input.handle_input(Some(InputEvent::PopLeft));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }

            let mut input = make_input("hello", 0);
            let res = input.handle_input(Some(InputEvent::PopLeft));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
        }

        #[test]
        fn pop_left_simple_ascii_deletes_prev_char() {
            let mut input = make_input("hello", 3); // hel|lo
            let res = input.handle_input(Some(InputEvent::PopLeft));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "helo");
                    assert_eq!(input.cursor, 2);
                }
                _ => panic!("Expected Pop"),
            }
        }

        #[test]
        fn pop_left_unicode_combining_cluster_is_atomic() {
            let s = "y̆es";
            let pos = "y̆".len();
            let mut input = make_input(s, pos);
            let res = input.handle_input(Some(InputEvent::PopLeft));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "es"); // whole cluster removed
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop"),
            }
        }
    }

    mod pop_right {
        use super::*;

        #[test]
        fn pop_right_at_end_no_change() {
            let s = "hello";
            let mut input = make_input(s, s.len());
            let res = input.handle_input(Some(InputEvent::PopRight));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
        }

        #[test]
        fn pop_right_inside_word_deletes_current_grapheme() {
            // Cursor inside 'c' grapheme position: after 'ab'
            let mut input = make_input("abcde", 2); // ab|cde
            let res = input.handle_input(Some(InputEvent::PopRight));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "abde");
                    assert_eq!(input.cursor, 2);
                }
                _ => panic!("Expected Pop"),
            }
        }

        #[test]
        fn pop_right_unicode_combining_cluster_is_atomic() {
            let s = "y̆es";
            let mut input = make_input(s, "y̆".len() - 1); // Inside the cluster bytes
            let res = input.handle_input(Some(InputEvent::PopRight));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "es");
                    assert_eq!(input.cursor, "y̆".len() - 1);
                }
                _ => panic!("Expected Pop"),
            }
        }
    }

    mod pop_word_right {
        use super::*;

        #[test]
        fn pop_word_right_inside_word_deletes_to_word_end() {
            let mut input = make_input("hello world", 2); // cursor inside "hello"
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "he world");
                    assert_eq!(input.cursor, 2);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_right_on_whitespace_deletes_next_word() {
            let mut input = make_input("hello   world", 6); // cursor on whitespace before "world"
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "hello ");
                    assert_eq!(input.cursor, 6);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_right_at_word_boundary_deletes_next_word() {
            let mut input = make_input("hello world test", 5); // cursor at end of "hello"
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "hello test");
                    assert_eq!(input.cursor, 5);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_right_at_end_no_change() {
            let s = "hello";
            let mut input = make_input(s, s.len()); // cursor at end
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
        }

        #[test]
        fn pop_word_right_only_whitespace_deletes_to_end() {
            let mut input = make_input("   ", 1); // cursor on whitespace
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, " ");
                    assert_eq!(input.cursor, 1);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_right_unicode_combining_and_emojis() {
            let mut input = make_input("y̆es 👍🏼 done", 0);
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert!(input.value.starts_with(" 👍🏼 done"));
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_right_between_words_deletes_next_word() {
            let mut input = make_input("foo, bar!", 4); // cursor after "foo" and comma (likely punctuation boundary)
            let ev = Some(InputEvent::PopWordRight);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "foo,!");
                    assert_eq!(input.cursor, 4);
                }
                _ => panic!("Expected Pop event"),
            }
        }
    }

    mod pop_word_left {
        use super::*;
        #[test]
        fn pop_word_left_inside_word_deletes_to_word_start() {
            let mut input = make_input("hello world", 3); // cursor inside "hello" after 'l'
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "lo world");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_left_on_whitespace_deletes_prev_word() {
            let mut input = make_input("hello   world", 6); // cursor on whitespace after "hello"
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "  world");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_left_at_word_boundary_deletes_prev_word() {
            let mut input = make_input("hello world test", 12); // cursor right after space following "hello"
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "hello test");
                    assert_eq!(input.cursor, 6);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_left_at_start_no_change() {
            let mut input = make_input("hello", 0); // cursor at start
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
        }

        #[test]
        fn pop_word_left_only_whitespace_deletes_to_start() {
            let mut input = make_input("   ", 2); // cursor on whitespace
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, " ");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_left_unicode_combining_and_emojis() {
            let s = "y̆es 👍🏼 done";
            let cursor = "y̆es ".len(); // position right after first word and space
            let mut input = make_input(s, cursor);
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert!(input.value.starts_with("👍🏼 done"));
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }

        #[test]
        fn pop_word_left_between_words_deletes_prev_word() {
            let mut input = make_input("foo, bar!", 4); // cursor after "foo,"
            let ev = Some(InputEvent::PopWordLeft);
            let res = input.handle_input(ev);

            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, " bar!");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop event"),
            }
        }
    }

    mod delete_to_start {
        use super::*;

        #[test]
        fn delete_to_start_on_empty_no_change() {
            let mut input = make_input("", 0);
            let res = input.handle_input(Some(InputEvent::DeleteToStart));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected Pop with empty string unchanged"),
            }
        }

        #[test]
        fn delete_to_start_at_start_no_change() {
            let mut input = make_input("hello", 0);
            let res = input.handle_input(Some(InputEvent::DeleteToStart));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected Pop"),
            }
        }

        #[test]
        fn delete_to_start_mid_ascii_deletes_prefix() {
            let mut input = make_input("hello world", 6); // "hello " | "world"
            let res = input.handle_input(Some(InputEvent::DeleteToStart));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "world");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop"),
            }
        }
    }

    mod delete_to_end {
        use super::*;

        #[test]
        fn delete_to_end_on_empty_no_change() {
            let mut input = make_input("", 0);
            let res = input.handle_input(Some(InputEvent::DeleteToEnd));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected Pop with empty string unchanged"),
            }
        }

        #[test]
        fn delete_to_end_mid_ascii_deletes_from_current_grapheme_start_to_end() {
            let mut input = make_input("hello world", 7); // "hello w|orld"
            let res = input.handle_input(Some(InputEvent::DeleteToEnd));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "hello w");
                    assert_eq!(input.cursor, "hello w".len());
                }
                _ => panic!("Expected Pop"),
            }
        }

        #[test]
        fn delete_to_end_inside_grapheme_deletes_from_cluster_start() {
            let s = "y̆es done";
            let mut input = make_input(s, 1);
            let res = input.handle_input(Some(InputEvent::DeleteToEnd));
            match res {
                InputResultEvent::Pop => {
                    assert_eq!(input.value, "");
                    assert_eq!(input.cursor, 0);
                }
                _ => panic!("Expected Pop"),
            }
        }

        #[test]
        fn delete_to_end_at_end_no_change() {
            let s = "hello";
            let mut input = make_input(s, s.len()); // cursor at end
            let res = input.handle_input(Some(InputEvent::DeleteToEnd));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected Pop"),
            }
        }
    }

    mod move_left_right {
        use super::*;

        #[test]
        fn left_at_start_no_change() {
            let mut input = make_input("hello", 0);
            let res = input.handle_input(Some(InputEvent::Back));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn right_at_end_no_change() {
            let s = "hello";
            let mut input = make_input(s, s.len());
            let res = input.handle_input(Some(InputEvent::Forward));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, s.len());
        }

        #[test]
        fn left_moves_one_grapheme_combining_cluster() {
            let s = "y̆es";
            let pos = s.len();
            let mut input = make_input(s, pos);
            let _ = input.handle_input(Some(InputEvent::Back));
            assert_eq!(input.cursor, "y̆e".len());
            let _ = input.handle_input(Some(InputEvent::Back));
            assert_eq!(input.cursor, "y̆".len());
            let _ = input.handle_input(Some(InputEvent::Back));
            assert_eq!(input.cursor, 0);
            let _ = input.handle_input(Some(InputEvent::Back));
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn right_moves_one_grapheme_combining_cluster() {
            let s = "y̆es";
            let mut input = make_input(s, 0);
            let _ = input.handle_input(Some(InputEvent::Forward));
            assert_eq!(input.cursor, "y̆".len());
            let _ = input.handle_input(Some(InputEvent::Forward));
            assert_eq!(input.cursor, "y̆e".len());
            let _ = input.handle_input(Some(InputEvent::Forward));
            assert_eq!(input.cursor, s.len());
            let _ = input.handle_input(Some(InputEvent::Forward));
            assert_eq!(input.cursor, s.len());
        }

        #[test]
        fn left_from_mid_grapheme_moves_by_left_grapheme_len() {
            let s = "y̆es";
            let pos_inside_cluster = "y̆".len() - 1;
            let mut input = make_input(s, pos_inside_cluster);
            let _ = input.handle_input(Some(InputEvent::Back));
            assert_eq!(input.cursor, 0);
        }
    }

    mod move_word_left_right {
        use super::*;

        #[test]
        fn right_word_from_start_moves_to_first_word_start_after_cursor() {
            let mut input = make_input("hello  world", 0);
            let res = input.handle_input(Some(InputEvent::ForwardWord));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, "hello  ".len());
        }

        #[test]
        fn right_word_skips_whitespace_and_punctuation() {
            let mut input = make_input("foo,  bar!", 0);
            let _ = input.handle_input(Some(InputEvent::ForwardWord));
            assert_eq!(input.cursor, "foo,  ".len());
            let _ = input.handle_input(Some(InputEvent::ForwardWord));
            assert_eq!(input.cursor, "foo,  bar!".len());
        }

        #[test]
        fn right_word_at_end_stays_at_end() {
            let s = "hello";
            let mut input = make_input(s, s.len());
            let res = input.handle_input(Some(InputEvent::ForwardWord));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, s.len());
        }

        #[test]
        fn left_word_from_middle_moves_to_prev_word_start() {
            let mut input = make_input("hello   world test", 14);
            let res = input.handle_input(Some(InputEvent::BackWord));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, "hello   ".len());
        }

        #[test]
        fn left_word_from_whitespace_moves_to_prev_word_start() {
            let mut input = make_input("hello   world", 6);
            let res = input.handle_input(Some(InputEvent::BackWord));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn left_word_at_start_stays() {
            let mut input = make_input("hello world", 0);
            let res = input.handle_input(Some(InputEvent::BackWord));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn left_word_handles_unicode_combining_and_emojis() {
            let s = "y̆es 👍🏼 done";
            let mut input = make_input(s, s.len());
            let _ = input.handle_input(Some(InputEvent::BackWord));
            assert_eq!(input.cursor, "y̆es 👍🏼 ".len());
            let _ = input.handle_input(Some(InputEvent::BackWord));
            assert_eq!(input.cursor, 0);
        }
    }

    mod move_start_end {
        use super::*;

        #[test]
        fn start_on_empty_stays_at_zero() {
            let mut input = make_input("", 0);
            let res = input.handle_input(Some(InputEvent::Start));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn start_moves_to_zero_from_middle_ascii() {
            let mut input = make_input("hello world", 6);
            let res = input.handle_input(Some(InputEvent::Start));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, 0);
        }

        #[test]
        fn end_moves_to_len_from_middle_ascii() {
            let s = "hello world";
            let mut input = make_input(s, 5);
            let res = input.handle_input(Some(InputEvent::End));
            match res {
                InputResultEvent::NoChange => {}
                _ => panic!("Expected NoChange"),
            }
            assert_eq!(input.cursor, s.len());
        }
    }
}
