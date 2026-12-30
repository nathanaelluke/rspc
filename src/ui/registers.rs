//! Copied and removed songs, by the letter of their register.
use base64::Engine;
use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
};

use super::client::{Entry, Song};

const LETTERS: std::ops::RangeInclusive<char> = 'a'..='z';

#[derive(Default)]
pub struct Registers {
    letters: BTreeMap<char, Vec<Entry>>,
    copied: Vec<Entry>,
    /// The newest one comes first.
    removed: VecDeque<Vec<Entry>>,
    /// Which register was used last.
    last: Option<char>,
}

/// Whether there is such a register.
pub fn exists(name: char) -> bool {
    name.is_ascii_alphanumeric() || matches!(name, '"' | '_' | '+' | '*' | '-')
}

impl Registers {
    /// Keep entries that were copied, or removed from a list.
    pub fn store(&mut self, name: Option<char>, entries: Vec<Entry>, removed: bool) {
        match name.unwrap_or('"') {
            '_' => return,
            name if name.is_ascii_alphabetic() => {
                let letter = self.letters.entry(name.to_ascii_lowercase()).or_default();
                if name.is_ascii_lowercase() {
                    letter.clear();
                }
                letter.extend(entries);
                self.last = Some(name.to_ascii_lowercase());
                return;
            }
            '+' | '*' => copy_to_clipboard(&entries),
            '"' if super::options::get().clipboard => copy_to_clipboard(&entries),
            _ => {}
        }
        if removed {
            self.removed.push_front(entries);
            self.removed.truncate(9);
        } else {
            self.copied = entries;
        }
        self.last = Some(if removed { '1' } else { '0' });
    }

    pub fn get(&self, name: Option<char>) -> &[Entry] {
        let name = match name.unwrap_or('"').to_ascii_lowercase() {
            '"' | '+' | '*' | '-' => self.last,
            name => Some(name),
        };
        let found = match name {
            Some('0') => Some(&self.copied),
            Some(name @ '1'..='9') => self.removed.get(name as usize - '1' as usize),
            Some(name) if LETTERS.contains(&name) => self.letters.get(&name),
            _ => None,
        };
        found.map_or(&[], Vec::as_slice)
    }

    /// What is in the registers, for `:registers`.
    pub fn list(&self) -> Vec<[String; 2]> {
        let names = std::iter::once('"').chain('0'..='9').chain(LETTERS);
        let rows = names.filter_map(|name| {
            let entries = self.get(Some(name));
            let texts = entries.iter().map(|entry| match entry {
                Entry::Song(song) => song.tag("title").unwrap_or_else(|| song.file.clone()),
                Entry::Folder(folder) => folder.name.clone(),
            });
            let text = texts.collect::<Vec<_>>().join(", ");
            (!entries.is_empty()).then(|| [format!("\"{name}"), text])
        });
        rows.collect()
    }
}

/// The page of a song in the browser.
pub fn link(song: &Song) -> Option<String> {
    let id = song.file.strip_prefix("spotify:track:")?;
    Some(format!("https://open.spotify.com/track/{id}"))
}

/// Terminals take texts for the clipboard with this sequence, also through SSH.
fn copy_to_clipboard(entries: &[Entry]) {
    let texts = entries.iter().flat_map(|entry| match entry {
        Entry::Song(song) => vec![link(song).unwrap_or_else(|| song.file.clone())],
        Entry::Folder(folder) => folder.paths.clone(),
    });
    let text = texts.collect::<Vec<_>>().join("\n");
    let text = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{text}\x07").and_then(|()| out.flush());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_keep_what_vim_would_keep() {
        let song = |file: &str| {
            Entry::Song(Song {
                file: file.into(),
                ..Song::default()
            })
        };
        let mut registers = Registers::default();
        let files = |registers: &Registers, name| -> String {
            let entries = registers.get(name).iter();
            entries.map(|entry| entry.paths().concat()).collect()
        };
        registers.store(None, vec![song("a")], false);
        registers.store(None, vec![song("b")], true);
        registers.store(None, vec![song("c")], true);
        registers.store(Some('_'), vec![song("lost")], true);
        assert_eq!(files(&registers, None), "c");
        assert_eq!(files(&registers, Some('0')), "a");
        assert_eq!(files(&registers, Some('2')), "b");
        assert_eq!(files(&registers, Some('3')), "");
        registers.store(Some('x'), vec![song("d")], false);
        registers.store(Some('X'), vec![song("e")], false);
        assert_eq!(files(&registers, Some('x')), "de");
        assert_eq!(files(&registers, None), "de");
        assert_eq!(files(&registers, Some('1')), "c");
        assert_eq!(registers.list().len(), 5);
    }
}
