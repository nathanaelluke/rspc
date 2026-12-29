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
    widgets::{HIGHLIGHTED, SELECTED, STRONG, WHITE, clock},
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

    /// Draw the list next to a border on its right. Returns where the rows are.
    pub fn render(&mut self, buf: &mut Buffer, mut area: Rect) -> Rect {
        if let Some(line) = self.filter_line(area.width) {
            line.render(
                Rect {
                    height: area.height.min(1),
                    ..area
                },
                buf,
            );
            area.y += 1;
            area.height = area.height.saturating_sub(1);
        }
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
            line.render(row, buf);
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
pub fn preview_song(buf: &mut Buffer, area: Rect, song: &Song) {
    let row = |name: &str, value: &str| {
        Line::from(vec![
            Span::styled(format!(" {name}"), WHITE),
            format!(": {value}").into(),
        ])
    };
    let mut lines = vec![Line::styled(" --- [Info]", STRONG), row("File", &song.file)];
    lines.push(row("Filename", song.file_name()));
    let tags = |tag: &str| song.tags.get(tag).into_iter().flatten();
    for (tag, name) in Song::MAIN_TAGS {
        lines.extend(tags(tag).map(|value| row(name, value)));
    }
    lines.extend(
        song.duration
            .map(|duration| row("Duration", &clock(duration))),
    );
    lines.extend(
        song.modified
            .map(|time| row("Last Modified", &time.to_string())),
    );
    lines.extend(song.added.map(|time| row("Added", &time.to_string())));
    lines.extend([Line::default(), Line::styled(" --- [Tags]", STRONG)]);
    for tag in song.other_tags() {
        lines.extend(tags(tag).map(|value| row(tag, value)));
    }
    for (line, row) in lines.into_iter().zip(area.rows()) {
        line.render(row, buf);
    }
}
