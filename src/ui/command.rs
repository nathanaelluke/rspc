//! The line at the bottom for commands.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Widget,
};

use super::{
    TABS, ex,
    input::{TextInput, Typed},
    options,
    widgets::{BAR, SOFT, TEXT},
};

pub struct CommandLine {
    input: TextInput,
    /// Which line of the history is shown, and what was typed before that.
    older: Option<(usize, String)>,
    /// What Tab goes through, and where it is.
    completions: Option<(Vec<String>, usize)>,
}

pub enum Entered {
    Nothing,
    Cancel,
    Run(String),
}

impl CommandLine {
    pub fn new(text: &str) -> Self {
        let mut input = TextInput::new(text);
        input.typing = true;
        Self {
            input,
            older: None,
            completions: None,
        }
    }

    pub fn press(&mut self, key: KeyEvent, history: &[String]) -> Entered {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Up => self.recall(history, true),
            KeyCode::Down => self.recall(history, false),
            KeyCode::Char('p') if control => self.recall(history, true),
            KeyCode::Char('n') if control => self.recall(history, false),
            KeyCode::Tab => self.complete(true),
            KeyCode::BackTab => self.complete(false),
            KeyCode::Backspace if self.input.text().is_empty() => return Entered::Cancel,
            _ => {
                self.completions = None;
                match self.input.press(key) {
                    Typed::Confirm => {
                        let line = self.input.text();
                        let line = if line.trim().is_empty() {
                            String::new()
                        } else {
                            line.to_owned()
                        };
                        return Entered::Run(line);
                    }
                    Typed::Cancel => return Entered::Cancel,
                    Typed::Added | Typed::Removed => self.older = None,
                    Typed::Nothing => {}
                }
            }
        }
        Entered::Nothing
    }

    /// Show another line of the history that begins with what was typed.
    fn recall(&mut self, history: &[String], back: bool) {
        self.completions = None;
        let (at, typed) = match &self.older {
            Some((at, typed)) => (*at, typed.clone()),
            None => (history.len(), self.input.text().to_owned()),
        };
        let fits = |index: &usize| history[*index].starts_with(&typed);
        let found = if back {
            (0..at).rev().find(fits)
        } else {
            (at + 1..history.len()).find(fits)
        };
        match found {
            Some(index) => {
                self.input.set(&history[index]);
                self.older = Some((index, typed));
            }
            None if !back => {
                self.input.set(&typed);
                self.older = None;
            }
            None => {}
        }
    }

    fn complete(&mut self, forward: bool) {
        let (lines, at) = match self.completions.take() {
            Some((lines, at)) => {
                let step = if forward { 1 } else { lines.len() - 1 };
                let at = (at + step) % lines.len();
                (lines, at)
            }
            None => (completions(self.input.text()), 0),
        };
        if let Some(line) = lines.get(at) {
            self.input.set(line);
            self.completions = Some((lines, at));
        }
    }

    pub fn render(&mut self, buf: &mut Buffer, area: Rect) {
        buf.set_style(area, Style::new().bg(BAR));
        let mut line = Line::from(Span::styled(" :", SOFT));
        line.extend(self.input.spans(area.width.saturating_sub(3), TEXT.into()));
        line.render(area, buf);
    }
}

/// Whole lines that begin like this one.
fn completions(text: &str) -> Vec<String> {
    let first_end = text.find(' ').unwrap_or(text.len());
    let (command, rest) = text.split_at(first_end);
    if rest.is_empty() {
        let word = command.to_lowercase();
        return ex::names()
            .filter(|name| name.to_lowercase().starts_with(&word))
            .map(str::to_owned)
            .collect();
    }
    match command {
        "b" | "buffer" => {
            let prefix_len = rest.len() - rest.trim_start().len();
            let (before, arg) = text.split_at(first_end + prefix_len);
            let word = arg.to_lowercase();
            TABS.into_iter()
                .filter(|name| name.to_lowercase().starts_with(&word))
                .map(|name| format!("{before}{name}"))
                .collect()
        }
        "se" | "set" => {
            let start = text.rfind(' ').map_or(0, |space| space + 1);
            let (before, word) = text.split_at(start);
            let word = word.to_lowercase();
            match word.strip_prefix("no") {
                Some(name) if !name.is_empty() => options::switch_names()
                    .filter(|option| option.starts_with(name))
                    .map(|name| format!("{before}no{name}"))
                    .collect(),
                _ => options::names()
                    .filter(|name| name.starts_with(&word))
                    .map(|name| format!("{before}{name}"))
                    .collect(),
            }
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_recalled_and_completed() {
        let history = ["set nu", "q", "set rnu"].map(str::to_owned);
        let mut line = CommandLine::new("set");
        let mut press = |code| {
            line.press(KeyEvent::new(code, KeyModifiers::NONE), &history);
            line.input.text().to_owned()
        };
        assert_eq!(press(KeyCode::Up), "set rnu");
        assert_eq!(press(KeyCode::Up), "set nu");
        assert_eq!(press(KeyCode::Up), "set nu");
        assert_eq!(press(KeyCode::Down), "set rnu");
        assert_eq!(press(KeyCode::Down), "set");
        press(KeyCode::Char(' '));
        press(KeyCode::Char('n'));
        press(KeyCode::Char('o'));
        press(KeyCode::Char('r'));
        assert_eq!(press(KeyCode::Tab), "set norelativenumber");
        assert_eq!(press(KeyCode::Tab), "set noruler");
        assert_eq!(press(KeyCode::BackTab), "set norelativenumber");
        assert_eq!(completions("b li"), ["b Liked Songs"]);
        assert_eq!(completions("b liked s"), ["b Liked Songs"]);
        assert_eq!(completions("set nu rel"), ["set nu relativenumber"]);
        assert!(!completions("set nos").contains(&"set noscrolloff".to_owned()));
        assert!(!completions("set not").contains(&"set notimeoutlen".to_owned()));
        assert!(completions("vol").contains(&"volume".to_owned()));
        assert!(completions("add").contains(&"addyt".to_owned()));
        let empty = CommandLine::new("").press(KeyCode::Backspace.into(), &[]);
        assert!(matches!(empty, Entered::Cancel));
    }
}
