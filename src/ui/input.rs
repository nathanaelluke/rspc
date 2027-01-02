//! A single line of text that can be edited.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Style, text::Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Typed {
    Nothing,
    Added,
    Removed,
    Confirm,
    Cancel,
}

#[derive(Clone, Debug, Default)]
pub struct TextInput {
    text: String,
    /// A byte position between two graphemes.
    cursor: usize,
    /// Where the visible part started in the last frame.
    start: usize,
    pub typing: bool,
}

impl TextInput {
    pub fn new(text: &str) -> Self {
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        let cursor = text.len();
        Self {
            text,
            cursor,
            ..Self::default()
        }
    }

    pub fn typing() -> Self {
        Self {
            typing: true,
            ..Self::default()
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn set(&mut self, text: &str) {
        *self = Self {
            typing: self.typing,
            ..Self::new(text)
        };
    }

    /// The last boundary before the cursor and the first after it.
    fn around(&self, boundaries: impl Iterator<Item = usize>) -> (usize, usize) {
        let mut before = 0;
        for index in boundaries {
            if index > self.cursor {
                return (before, index);
            }
            if index < self.cursor {
                before = index;
            }
        }
        (before, self.text.len())
    }

    pub fn insert(&mut self, text: &str) -> Typed {
        let text: String = text.chars().filter(|ch| !ch.is_control()).collect();
        self.text.insert_str(self.cursor, &text);
        self.cursor += text.len();
        // The new text can join the next one into one grapheme.
        let mut boundaries = self.text.grapheme_indices(true).map(|(index, _)| index);
        let next = boundaries.find(|index| *index >= self.cursor);
        self.cursor = next.unwrap_or(self.text.len());
        if text.is_empty() {
            Typed::Nothing
        } else {
            Typed::Added
        }
    }

    pub fn press(&mut self, key: KeyEvent) -> Typed {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let graphemes = || self.around(self.text.grapheme_indices(true).map(|(index, _)| index));
        let words = || self.around(self.text.unicode_word_indices().map(|(index, _)| index));
        let end = self.text.len();
        let deleted = match key.code {
            KeyCode::Enter => {
                self.typing = false;
                return Typed::Confirm;
            }
            KeyCode::Esc => {
                self.typing = false;
                return Typed::Cancel;
            }
            KeyCode::Char('c' | '[') if control => {
                self.typing = false;
                return Typed::Cancel;
            }
            KeyCode::Char('w') if control => words().0..self.cursor,
            KeyCode::Backspace if alt => words().0..self.cursor,
            KeyCode::Char('d') if alt => self.cursor..words().1,
            KeyCode::Char('h') if control => graphemes().0..self.cursor,
            KeyCode::Backspace => graphemes().0..self.cursor,
            KeyCode::Char('d') if control => self.cursor..graphemes().1,
            KeyCode::Delete => self.cursor..graphemes().1,
            KeyCode::Char('u') if control => 0..self.cursor,
            KeyCode::Char('k') if control => self.cursor..end,
            // AltGr counts as both.
            KeyCode::Char(ch) if control == alt => return self.insert(ch.encode_utf8(&mut [0; 4])),
            code => {
                self.cursor = match code {
                    KeyCode::Left if control => words().0,
                    KeyCode::Right if control => words().1,
                    KeyCode::Char('b') if alt => words().0,
                    KeyCode::Char('f') if alt => words().1,
                    KeyCode::Left | KeyCode::Char('b') => graphemes().0,
                    KeyCode::Right | KeyCode::Char('f') => graphemes().1,
                    KeyCode::Home | KeyCode::Char('a') => 0,
                    KeyCode::End | KeyCode::Char('e') => end,
                    _ => self.cursor,
                };
                return Typed::Nothing;
            }
        };
        if deleted.is_empty() {
            return Typed::Nothing;
        }
        self.cursor = deleted.start;
        self.text.drain(deleted);
        Typed::Removed
    }

    /// The part of the text around the cursor that fits, and the cursor.
    pub fn spans(&mut self, width: u16, style: Style) -> Vec<Span<'static>> {
        let at_end = self.cursor == self.text.len();
        let block = usize::from(self.typing && at_end);
        let width = usize::from(width).saturating_sub(block);
        let under = self
            .around(self.text.grapheme_indices(true).map(|(index, _)| index))
            .1;
        // At the end, deleting text brings the hidden beginning back into view.
        let earliest = if at_end {
            0
        } else {
            self.start.min(self.cursor)
        };
        let mut used = 0;
        let mut fits = |text: &str| {
            used += text.width();
            used <= width
        };
        let tail = self.text[earliest..under].grapheme_indices(true).rev();
        let first = tail.take_while(|(_, text)| fits(text)).last();
        self.start = first.map_or(under, |(index, _)| earliest + index);
        used = 0;
        let mut fits = |text: &str| {
            used += text.width();
            used <= width
        };
        let head = self.text[self.start..].graphemes(true);
        let shown: usize = head.take_while(|text| fits(text)).map(str::len).sum();
        let end = self.start + shown;
        let part = |range: std::ops::Range<usize>| Span::styled(self.text[range].to_owned(), style);
        if !self.typing {
            return vec![part(self.start..end)];
        }
        if at_end {
            return vec![part(self.start..end), Span::styled("█", style)];
        }
        let under = under.min(end);
        let cursor = self.cursor.min(under);
        vec![
            part(self.start..cursor),
            part(cursor..under).patch_style(Style::new().reversed()),
            part(under..end),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(input: &mut TextInput, code: KeyCode, modifiers: KeyModifiers) -> Typed {
        input.press(KeyEvent::new(code, modifiers))
    }

    #[test]
    fn edits_whole_graphemes_and_words() {
        let mut input = TextInput::new("one two👩‍💻");
        assert_eq!(
            press(&mut input, KeyCode::Backspace, KeyModifiers::NONE),
            Typed::Removed
        );
        assert_eq!(input.text(), "one two");
        press(&mut input, KeyCode::Left, KeyModifiers::NONE);
        press(&mut input, KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(input.text(), "one o");
        press(&mut input, KeyCode::Home, KeyModifiers::NONE);
        press(&mut input, KeyCode::Char('x'), KeyModifiers::NONE);
        press(&mut input, KeyCode::Char('d'), KeyModifiers::ALT);
        assert_eq!(input.text(), "xo");
        assert_eq!(
            press(&mut input, KeyCode::Char('c'), KeyModifiers::CONTROL),
            Typed::Cancel
        );
    }

    #[test]
    fn shows_the_text_around_the_cursor() {
        let text = |input: &mut TextInput| -> String {
            let spans = input.spans(4, Style::new());
            spans.iter().map(|span| span.content.as_ref()).collect()
        };
        let mut input = TextInput::new("音楽 abc");
        assert_eq!(text(&mut input), " abc");
        input.typing = true;
        assert_eq!(text(&mut input), "abc█");
        for _ in 0..5 {
            press(&mut input, KeyCode::Left, KeyModifiers::NONE);
        }
        assert_eq!(text(&mut input), "楽 a");
        press(&mut input, KeyCode::Home, KeyModifiers::NONE);
        assert_eq!(text(&mut input), "音楽");
    }
}
