//! The queue next to the album cover.
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Position, Rect},
    text::Line,
    widgets::Widget,
};

use std::time::{Duration, Instant};

use super::{
    Change, Click, Ctx, View, actions,
    art::Art,
    client::{Entry, Pending, Song, command},
    input::{TextInput, Typed},
    keys::Action,
    list::{List, Row, Rows},
    modal::{Info, Item, Menu},
    plays::around,
    sort::{SongSort, SortKey},
    widgets::{HIGHLIGHTED, PICKED, SELECTED, clock, count, draw_column_line, shorten},
};

const COLUMNS: [(&str, u16); 4] = [("Artist", 24), ("Title", 36), ("Album", 32), ("Time", 8)];
const COLUMN_KEYS: [SortKey; 4] = [
    SortKey::Artist,
    SortKey::Title,
    SortKey::Album,
    SortKey::Duration,
];

fn cell(song: &Song, column: usize) -> String {
    match column {
        0 => song.tag("artist").unwrap_or_else(|| "Unknown".into()),
        1 => song.tag("title").unwrap_or_else(|| "Unknown".into()),
        2 => song.tag("album").unwrap_or_else(|| "Unknown Album".into()),
        _ => song.duration.map_or_else(|| "-".into(), clock),
    }
}

impl Row for Song {
    fn text(&self) -> String {
        [0, 1, 2, 3].map(|column| cell(self, column)).join("\n")
    }
    fn album(&self) -> Option<String> {
        self.tag("album")
    }
    fn artist(&self) -> Option<String> {
        self.tag("artist")
    }
}

/// Where the cursor goes with the next change of the queue.
enum Follow {
    Row(usize),
    /// To what an undone change was about.
    Change,
}

#[derive(Default)]
pub struct Queue {
    list: List<Song>,
    art: Art,
    header: [Rect; 4],
    rows: Rect,
    /// Show the current song in the middle as soon as there is a queue.
    started: bool,
    follow: Option<(Follow, Instant)>,
    /// What the songs were sorted by last.
    sorted: SongSort,
    /// Moves that are still on their way to the player.
    moves: Vec<Option<Pending<()>>>,
    /// Whether a queue update arrived while moves were in flight.
    stale: bool,
}

fn table_columns(area: Rect) -> [Rect; 4] {
    let widths = COLUMNS.map(|(_, width)| Constraint::Percentage(width));
    Layout::horizontal(widths).spacing(2).areas(area)
}

fn draw_cell(buf: &mut Buffer, area: Rect, column: usize, line: Line<'_>) {
    let line = if column == 3 {
        line.right_aligned()
    } else {
        line
    };
    line.render(area, buf);
}

impl Queue {
    fn entries(&self, all: bool) -> Vec<Entry> {
        let songs = self.list.chosen(all).into_iter();
        songs.map(|(_, song)| Entry::Song(song.clone())).collect()
    }

    /// Run a command for each group of chosen songs, from last to first.
    fn change_ranges(&self, name: &str, ctx: &mut Ctx) {
        let ranges = self.list.ranges().into_iter().rev();
        ctx.send_all(ranges.map(|range| format!("{name} {}:{}", range.start(), range.end() + 1)));
    }

    /// Remove the chosen songs. They can be put somewhere else.
    fn cut(&mut self, ctx: &mut Ctx) {
        let songs = self.entries(false);
        if songs.is_empty() {
            ctx.warn("No song selected");
            return;
        }
        let number = songs.len();
        ctx.removed(songs);
        if self.list.picked.is_empty() {
            self.list.picked.insert(self.list.cursor);
        }
        self.change_ranges("delete", ctx);
        self.follow = Some((Follow::Row(self.list.row_after_removal()), Instant::now()));
        ctx.info(format!("Removed {}", count(number, "song")));
    }

    fn clear(&self, ctx: &mut Ctx) {
        if self.list.items.is_empty() {
            return;
        }
        ctx.removed(self.entries(true));
        ctx.send("clear");
        ctx.info("Cleared the queue");
    }

    /// Put songs in front of what is in this row now.
    fn put(&mut self, entries: &[Entry], row: usize, replace: bool, ctx: &mut Ctx) {
        if entries.is_empty() {
            return;
        }
        let mut commands = Vec::new();
        if replace {
            let ranges = self.list.ranges().into_iter().rev();
            commands.extend(
                ranges.map(|range| format!("delete {}:{}", range.start(), range.end() + 1)),
            );
        }
        let paths = entries.iter().flat_map(Entry::paths).rev();
        commands.extend(paths.map(|path| command("add", [path, &row.to_string()])));
        ctx.send_all(commands);
        self.follow = Some((Follow::Row(row), Instant::now()));
        ctx.info(format!(
            "Put {} into the queue",
            count(entries.len(), "item")
        ));
    }

    fn show_current(&mut self, ctx: &Ctx) -> bool {
        let Some((index, _)) = ctx.song() else {
            return false;
        };
        let center = self.list.cursor == index;
        self.list.select(index);
        if center {
            self.list.center();
        }
        true
    }

    /// Sort by a column, or the other way around if it is sorted already.
    fn sort_by_column(&mut self, column: usize, ctx: &mut Ctx) {
        let mut sort = SongSort::new(COLUMN_KEYS[column]);
        let songs = &self.list.items;
        sort.reverse = songs.is_sorted_by(|a, b| sort.compare(a, b).is_le());
        self.sort(sort, ctx);
    }

    fn sort(&mut self, sort: SongSort, ctx: &mut Ctx) {
        self.sorted = sort;
        let mut songs: Vec<_> = self.list.items.iter().collect();
        songs.sort_by(|a, b| sort.compare(a, b));
        let songs = songs.into_iter().enumerate();
        ctx.send_all(songs.map(|(place, song)| format!("moveid {} {place}", song.id)));
    }

    fn move_songs(&mut self, action: Action, ctx: &mut Ctx) {
        let mut moves = Vec::new();
        match action {
            Action::MoveTo(row) => moves = self.list.move_to(row),
            _ => {
                for _ in 0..ctx.times().min(self.list.items.len()) {
                    moves.extend(self.list.move_chosen(action == Action::MoveDown));
                }
            }
        }
        let commands: Vec<_> = moves
            .into_iter()
            .map(|(range, to)| format!("move {}:{} {to}", range.start(), range.end() + 1))
            .collect();
        if !commands.is_empty() {
            let pending = ctx
                .changes
                .request(None, move |client| client.run_list(commands));
            self.moves.push(Some(pending));
        }
    }

    fn sync_queue(&mut self, ctx: &Ctx) {
        let follow = self
            .follow
            .take()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(2));
        let row = match follow.map(|(follow, _)| follow) {
            Some(Follow::Row(row)) => Some(row),
            Some(Follow::Change) => {
                let songs = self.list.items.iter().zip(&ctx.queue);
                let same = songs.take_while(|(a, b)| a.id == b.id).count();
                (ctx.queue.len() != self.list.items.len() || same < ctx.queue.len()).then_some(same)
            }
            None => None,
        };
        self.list.replace(ctx.queue.clone(), |a, b| a.id == b.id);
        if let Some(row) = row {
            self.list.select(row);
        }
    }

    fn open_menu(&self, ctx: &mut Ctx) {
        let entries = self.entries(false);
        let all = self.entries(true);
        let chosen = self.list.chosen(false).into_iter();
        let (ids, removed): (Vec<_>, Vec<_>) = chosen
            .map(|(_, song)| (song.id, Entry::Song(song.clone())))
            .unzip();
        let mut song = Vec::new();
        if let Some(selected) = self.list.selected().cloned() {
            let id = selected.id;
            song.push(Item::new("Play", move |ctx| {
                ctx.send(format!("playid {id}"))
            }));
            song.push(Item::new("Show info", move |ctx| {
                ctx.open(Info::song(&selected))
            }));
        }
        let cleared = all.clone();
        let save = vec![
            actions::save_item(entries.clone()),
            Item::new("Add queue to playlist", |ctx| actions::save(ctx, all, "")),
            Item::new("Save queue as playlist", |ctx| {
                ctx.open(actions::name_prompt("", |ctx, name| {
                    ctx.send(command("save", [name]))
                }));
            }),
        ];
        let edit = vec![
            Item::new("Remove", |ctx| {
                ctx.removed(removed);
                ctx.send_all(ids.into_iter().map(|id| format!("deleteid {id}")));
            }),
            Item::new("Clear queue", |ctx| {
                ctx.removed(cleared);
                ctx.send("clear");
            }),
        ];
        let library_at = song.len() + 1;
        let library = actions::Library::new(ctx, entries);
        let menu = Menu::new(vec![song, save, edit, vec![Item::cancel()]]);
        ctx.open(menu.library(library, library_at));
    }
}

impl View for Queue {
    fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &mut Ctx) {
        let [art, line, table] = Layout::horizontal([
            Constraint::Percentage(32),
            Constraint::Length(3),
            Constraint::Fill(1),
        ])
        .areas(area);
        self.art.render(buf, art, ctx);
        // For the info about a song, which opens with them.
        let current = ctx.song().map(|(_, song)| song.clone());
        ctx.load_plays(
            current
                .iter()
                .chain(around(&self.list.items, self.list.cursor)),
        );
        draw_column_line(buf, line.x + 1, line);
        let [header, rows] =
            Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(table);
        self.header = table_columns(Rect {
            x: header.x + self.list.number_width().min(header.width),
            width: header.width.saturating_sub(self.list.number_width()),
            ..header
        });
        for (column, (name, _)) in COLUMNS.iter().enumerate() {
            let name = shorten(name, self.header[column].width.into());
            draw_cell(buf, self.header[column], column, name.into());
        }
        self.rows = self.list.render_filter(buf, rows);
        let rows = self.rows;
        self.list.set_height(rows.height);
        if !self.started && rows.height > 0 && !self.list.items.is_empty() {
            self.started = true;
            self.show_current(ctx);
            self.list.center();
        }
        let matches = self.list.visible_matches();
        for ((index, (matches, _)), row) in self.list.visible().zip(matches).zip(rows.rows()) {
            let song = &self.list.items[index];
            let cells = self.list.render_number(buf, row, index);
            for (column, area) in table_columns(cells).into_iter().enumerate() {
                let text = shorten(&cell(song, column), area.width.into());
                draw_cell(buf, area, column, text.into());
            }
            if self.list.picked.contains(&index) {
                buf.set_style(row, PICKED);
            }
            if index == self.list.cursor {
                buf.set_style(row, SELECTED);
            } else if matches || ctx.status.song == Some(song.id) {
                buf.set_style(row, HIGHLIGHTED);
            }
        }
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        self.art.poll();
        for moved in &mut self.moves {
            if let Some(Err(error)) = Pending::take(moved) {
                self.stale = true;
                ctx.warn(format!("Cannot move songs: {error:#}"));
            }
        }
        self.moves.retain(Option::is_some);
        if self.moves.is_empty() && std::mem::take(&mut self.stale) {
            self.sync_queue(ctx);
        }
    }

    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        match change {
            Change::Queue => {
                if !self.moves.is_empty() {
                    self.stale = true;
                    return;
                }
                self.sync_queue(ctx);
            }
            Change::Song => {
                let song = ctx.song().map(|(_, song)| song.file.clone());
                self.art.load(song, ctx);
            }
            _ => {}
        }
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        self.list.input()
    }

    fn typed(&mut self, typed: Typed, _ctx: &mut Ctx) {
        self.list.typed(typed);
    }

    fn rows(&mut self) -> Option<&mut dyn Rows> {
        Some(&mut self.list)
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        let picked = !self.list.picked.is_empty();
        match action {
            Action::Cut => self.cut(ctx),
            Action::QueuePlay => match self.list.selected() {
                Some(song) => ctx.send(format!("playid {}", song.id)),
                None => ctx.warn("No song selected"),
            },
            Action::QueueClear => self.clear(ctx),
            Action::Put | Action::PutBefore => {
                let entries = ctx.songs_to_put();
                let first = self.list.picked.first().copied();
                let below = usize::from(action == Action::Put);
                let row = first.unwrap_or(self.list.cursor + below);
                let row = row.min(self.list.items.len());
                self.put(&entries, row, picked, ctx);
            }
            Action::CopyTo(row) => self.put(&self.entries(false), row, false, ctx),
            Action::Undo | Action::Redo => {
                self.follow = Some((Follow::Change, Instant::now()));
                actions::undo(ctx, "queue", action == Action::Undo);
            }
            Action::Sort(SortKey::Original | SortKey::Recent)
            | Action::SortDescending(SortKey::Original | SortKey::Recent) => {
                ctx.warn("The queue can be sorted by title, artist, album or duration");
            }
            Action::Sort(by) => self.sort(SongSort::new(by), ctx),
            Action::SortDescending(by) => {
                let mut sort = SongSort::new(by);
                sort.reverse = true;
                self.sort(sort, ctx);
            }
            Action::ReverseSort => {
                let mut sort = self.sorted;
                if sort.by == SortKey::Original {
                    ctx.warn("Sort the queue by something first");
                    return true;
                }
                sort.reverse = !sort.reverse;
                self.sort(sort, ctx);
            }
            Action::QueueJumpToCurrent => {
                if !self.show_current(ctx) {
                    ctx.info("No song is currently playing");
                }
            }
            Action::QueueShuffle if picked => {
                self.change_ranges("shuffle", ctx);
                ctx.info("Shuffled selected songs");
            }
            Action::QueueShuffle => {
                ctx.send("shuffle");
                ctx.info("Shuffled the queue");
            }
            Action::MoveDown | Action::MoveUp | Action::MoveTo(_) => self.move_songs(action, ctx),
            Action::ContextMenu => self.open_menu(ctx),
            _ => {
                let name = |_| String::new();
                return self.list.navigate(action, ctx.count)
                    || actions::act(ctx, action, |all| self.entries(all), name);
            }
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        if matches!(click, Click::Left | Click::Double)
            && let Some(column) = self.header.iter().position(|area| area.contains(at))
        {
            self.sort_by_column(column, ctx);
        }
        if !self.rows.contains(at) {
            return;
        }
        let row = self.list.row_at(self.rows, at.y);
        let id = row.map(|row| self.list.items[row].id);
        match (click, id) {
            (Click::Scroll(down), _) => self.list.scroll(down),
            (Click::Double, Some(id)) => ctx.send(format!("playid {id}")),
            (Click::Middle, Some(id)) => ctx.send(format!("deleteid {id}")),
            (Click::Left | Click::Right, _) => {
                if let Some(row) = row {
                    self.list.select(row);
                }
                if click == Click::Right {
                    self.open_menu(ctx);
                }
            }
            _ => {}
        }
    }
}
