//! Lists of songs and folders.
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::Widget,
};

use super::{
    client::{Entry, Song},
    list::{List, Row},
    plays::{PlayCounts, around},
    widgets::{HIGHLIGHTED, SELECTED, STRONG, WHITE},
};

#[derive(Clone)]
pub struct Placed {
    pub entry: Entry,
    /// Where it is when the list is not sorted.
    pub place: usize,
}

pub fn placed(entries: impl IntoIterator<Item = Entry>) -> Vec<Placed> {
    let entries = entries.into_iter().enumerate();
    entries
        .map(|(place, entry)| Placed { entry, place })
        .collect()
}

impl Row for Placed {
    fn text(&self) -> String {
        match &self.entry {
            Entry::Folder(folder) if folder.name.is_empty() => "Untitled".into(),
            Entry::Folder(folder) => folder.name.clone(),
            Entry::Song(song) => {
                let track = song.tags.get("track").and_then(|tracks| tracks.last());
                let track = track
                    .map(|track| format!("{track:0>2} "))
                    .unwrap_or_default();
                match (song.tag("artist"), song.tag("title")) {
                    (Some(artist), Some(title)) => format!("{track}{artist} - {title}"),
                    _ => format!("{track}{}", song.file_name()),
                }
            }
        }
    }
    fn album(&self) -> Option<String> {
        self.entry.song()?.tag("album")
    }
    fn artist(&self) -> Option<String> {
        self.entry.song()?.tag("artist")
    }
}

impl Placed {
    fn line(&self) -> Line<'static> {
        let symbol = match &self.entry {
            Entry::Song(_) => "S ",
            Entry::Folder(folder) if folder.playlist => "P ",
            Entry::Folder(_) => "D ",
        };
        Line::from(vec![Span::from(symbol), Span::from(self.text())])
    }
}

impl List<Placed> {
    /// The chosen entries, see [`List::chosen`].
    pub fn entries(&self, all: bool) -> Vec<Entry> {
        self.chosen(all)
            .into_iter()
            .map(|(_, item)| item.entry.clone())
            .collect()
    }

    pub fn songs_around_cursor(&self) -> impl Iterator<Item = &Song> {
        around(&self.items, self.cursor).filter_map(|item| item.entry.song())
    }

    /// Draw the list next to a border on its right. Returns where the rows are. Only the
    /// open list has numbers.
    pub fn render(&mut self, buf: &mut Buffer, area: Rect, open: bool) -> Rect {
        let area = self.render_filter(buf, area);
        let area = Rect {
            x: area.x + 1,
            width: area.width.saturating_sub(2),
            ..area
        };
        self.set_height(area.height);
        let matches = self.visible_matches();
        for ((index, (matches, number)), row) in self.visible().zip(matches).zip(area.rows()) {
            let mut line = self.items[index].line();
            if self.marked.contains(&index) {
                line.spans.insert(0, Span::styled("M ", HIGHLIGHTED));
            }
            line.extend(number.map(Span::from));
            let text = if open {
                self.render_number(buf, row, index)
            } else {
                row
            };
            line.render(text, buf);
            if index == self.cursor {
                buf.set_style(row, SELECTED);
            } else if matches {
                buf.set_style(row, HIGHLIGHTED);
            }
        }
        area
    }
}

/// Draw the first rows of a list without a cursor.
pub fn preview_list(buf: &mut Buffer, area: Rect, items: &[Placed]) {
    for (item, row) in items.iter().zip(area.rows()) {
        item.line().render(row, buf);
    }
}

/// Draw everything about a song.
pub fn preview_song(buf: &mut Buffer, area: Rect, song: &Song, plays: &PlayCounts) {
    let row = |[name, value]: [String; 2]| {
        let name = Span::styled(format!(" {name}"), WHITE);
        Line::from(vec![name, format!(": {value}").into()])
    };
    let heading = |text| Line::styled(text, STRONG);
    let [main, others] = song.details(plays.rows(song));
    let times = [("Last Modified", song.modified), ("Added", song.added)];
    let times = times
        .into_iter()
        .filter_map(|(name, time)| Some([name.into(), time?.to_string()]));
    let lines = std::iter::once(heading(" --- [Info]"))
        .chain(main.into_iter().chain(times).map(row))
        .chain([Line::default(), heading(" --- [Tags]")])
        .chain(others.into_iter().map(row));
    for (line, row) in lines.zip(area.rows()) {
        line.render(row, buf);
    }
}
