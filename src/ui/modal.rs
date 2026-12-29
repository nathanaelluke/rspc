//! Popups.
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Layout, Margin, Position, Rect},
    style::Style,
    text::Line,
    widgets::{Block, Widget},
};
use std::{collections::HashSet, time::Duration};
use unicode_width::UnicodeWidthStr;

use super::{
    ALBUMS, ARTISTS, Change, Click, Ctx, View,
    actions::Library,
    browser::Browser,
    client::{Pending, Song},
    input::{TextInput, Typed},
    keys::{Action, SECTIONS},
    list::{List, Row},
    widgets::{
        self, DIM, HIGHLIGHTED, LINE, SELECTED, TEXT, clock, draw_buttons, draw_rule, draw_text,
        popup,
    },
};
use crate::text::form_encoded;

type Run = Box<dyn FnOnce(&mut Ctx)>;
type RunWith = Box<dyn FnOnce(&mut Ctx, String)>;

pub enum Item {
    Button(String, Run),
    /// A label that does nothing.
    Text(&'static str),
    /// A text box with a label.
    Input(&'static str, TextInput, RunWith),
}

impl Item {
    pub fn new(label: impl Into<String>, run: impl FnOnce(&mut Ctx) + 'static) -> Self {
        Self::Button(label.into(), Box::new(run))
    }
    pub fn input(
        label: &'static str,
        text: &str,
        run: impl FnOnce(&mut Ctx, String) + 'static,
    ) -> Self {
        Self::Input(label, TextInput::new(text), Box::new(run))
    }
    pub fn cancel() -> Self {
        Self::new("Cancel", |_| {})
    }
    fn label(&self) -> &str {
        match self {
            Self::Button(label, _) => label,
            Self::Text(label) | Self::Input(label, ..) => label,
        }
    }
}

impl Row for Item {
    fn text(&self) -> String {
        self.label().to_owned()
    }
}

/// Sections with this many items or more scroll.
const MAX_ROWS: usize = 12;

/// Actions to choose from, in sections.
pub struct Menu {
    items: List<Item>,
    /// Where each section ends.
    ends: Vec<usize>,
    /// The first visible item of each section.
    offsets: Vec<usize>,
    width: u16,
    /// Actions that depend on what is in the library, and where they are.
    library: Option<(Library, std::ops::Range<usize>)>,
    /// The item in every row of the popup.
    rows: Vec<(Rect, usize)>,
}

impl Menu {
    pub fn new(sections: Vec<Vec<Item>>) -> Self {
        let mut menu = Self {
            items: List::default(),
            ends: Vec::new(),
            offsets: Vec::new(),
            width: 40,
            library: None,
            rows: Vec::new(),
        };
        for section in sections.into_iter().filter(|section| !section.is_empty()) {
            menu.items.items.extend(section);
            menu.ends.push(menu.items.items.len());
            menu.offsets.push(0);
        }
        menu
    }

    pub fn wide(self) -> Self {
        Self { width: 80, ..self }
    }

    /// Put the actions for the library in front of this item.
    pub fn library(mut self, library: Library, at: usize) -> Self {
        self.library = Some((library, at..at));
        self.replace_library(vec![Item::Text("Loading library…")]);
        self
    }

    fn replace_library(&mut self, items: Vec<Item>) {
        let Some((_, range)) = &mut self.library else {
            return;
        };
        let old = std::mem::replace(range, range.start..range.start + items.len());
        for end in self.ends.iter_mut().filter(|end| **end >= old.start) {
            *end = *end + items.len() - old.len();
        }
        let label = self.items.selected().map(Row::text);
        self.items.items.splice(old, items);
        let mut labels = self.items.items.iter();
        let same = labels.position(|item| Some(item.label()) == label.as_deref());
        self.items.select(same.unwrap_or(self.items.cursor));
    }

    fn run(&mut self, ctx: &mut Ctx) {
        let index = self.items.cursor;
        match self.items.items.get_mut(index) {
            Some(Item::Input(_, input, _)) if !input.typing => {
                input.typing = true;
                return;
            }
            None | Some(Item::Text(_)) => return,
            _ => {}
        }
        ctx.close();
        match self.items.items.swap_remove(index) {
            Item::Button(_, run) => run(ctx),
            Item::Input(_, input, run) => run(ctx, input.text().trim().to_owned()),
            Item::Text(_) => {}
        }
    }
}

impl View for Menu {
    fn render(&mut self, buf: &mut Buffer, area: Rect, _ctx: &mut Ctx) {
        let labels = self
            .items
            .items
            .iter()
            .map(|item| item.label().width() as u16 + 4);
        let width = labels.max().unwrap_or(0).min(80).max(self.width);
        let starts = std::iter::once(0).chain(self.ends.iter().copied());
        let sections: Vec<_> = starts.zip(self.ends.iter().copied()).collect();
        let heights = sections
            .iter()
            .map(|(start, end)| (end - start).min(MAX_ROWS) as u16);
        let height = heights.sum::<u16>() + sections.len() as u16 + 1;
        let area = area.centered(Constraint::Length(width), Constraint::Length(height));
        let title = self.items.filter.as_ref();
        let title = title.map(|filter| format!(" [FILTER]: {} ", filter.text()));
        let inner = popup(buf, area, title.as_deref().unwrap_or_default());
        let inner = inner.inner(Margin::new(1, 0));
        self.items.set_height(u16::MAX);
        let matches = self.items.visible_matches();
        self.rows.clear();
        let mut rows = inner.rows();
        for ((start, end), offset) in sections.into_iter().zip(&mut self.offsets) {
            if start > 0
                && let Some(row) = rows.next()
            {
                draw_rule(buf, row, 0);
            }
            let cursor = self.items.cursor;
            if (start..end).contains(&cursor) {
                let first = (cursor + 1).saturating_sub(start + MAX_ROWS);
                *offset = (*offset).max(first).min(cursor - start);
            }
            for index in (start + *offset..end).take(MAX_ROWS) {
                let Some(row) = rows.next() else { break };
                self.rows.push((row, index));
                let typing =
                    matches!(&self.items.items[index], Item::Input(_, input, _) if input.typing);
                let style = if index == cursor && !typing {
                    SELECTED
                } else if matches[index].0 {
                    HIGHLIGHTED
                } else {
                    TEXT.into()
                };
                if let Item::Input(label, input, _) = &mut self.items.items[index] {
                    let label_area = Rect {
                        width: label.width() as u16 + 2,
                        ..row
                    };
                    draw_text(buf, label_area, 0, label, style);
                    let text_area = Rect {
                        x: label_area.right() + 1,
                        width: row.width.saturating_sub(label_area.width + 1),
                        ..row
                    };
                    let spans = input.spans(text_area.width, Style::new());
                    Line::from(spans).render(text_area, buf);
                } else {
                    buf.set_style(row, style);
                    draw_text(buf, row, 0, self.items.items[index].label(), style);
                }
            }
        }
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        if let Some((library, _)) = &mut self.library
            && let Some(items) = library.poll(ctx)
        {
            self.replace_library(items);
        }
    }

    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        if let Some((library, _)) = &mut self.library
            && matches!(change, Change::Library | Change::Connected)
        {
            library.load(ctx);
            self.replace_library(vec![Item::Text("Loading library…")]);
        }
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        if self
            .items
            .filter
            .as_ref()
            .is_some_and(|filter| filter.typing)
        {
            return self.items.filter.as_mut();
        }
        match self.items.items.get_mut(self.items.cursor) {
            Some(Item::Input(_, input, _)) if input.typing => Some(input),
            _ => None,
        }
    }

    fn typed(&mut self, typed: Typed, ctx: &mut Ctx) {
        match self.items.items.get_mut(self.items.cursor) {
            Some(Item::Input(_, input, _)) if self.items.filter.is_none() => {
                if typed == Typed::Confirm {
                    input.typing = true;
                    self.run(ctx);
                }
            }
            _ => self.items.typed(typed),
        }
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        let last = self.items.items.len().saturating_sub(1);
        match action {
            Action::Down if self.items.cursor == last => self.items.select(0),
            Action::Up if self.items.cursor == 0 => self.items.select(last),
            Action::Confirm => self.run(ctx),
            Action::Close => ctx.close(),
            Action::Select | Action::SelectRange | Action::InvertSelection => {}
            _ => return self.items.navigate(action),
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        match click {
            Click::ScrollDown => _ = self.action(Action::Down, ctx),
            Click::ScrollUp => _ = self.action(Action::Up, ctx),
            Click::Left | Click::Double => {
                let row = self.rows.iter().find(|(area, _)| area.contains(at));
                if let Some((_, index)) = row {
                    self.items.select(*index);
                    if click == Click::Double {
                        self.run(ctx);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Buttons with different actions.
struct Buttons {
    labels: Vec<&'static str>,
    selected: usize,
    areas: Vec<Rect>,
}

impl Buttons {
    fn new(labels: Vec<&'static str>) -> Self {
        Self {
            labels,
            selected: 0,
            areas: Vec::new(),
        }
    }
    fn step(&mut self, forward: bool) {
        let count = self.labels.len();
        self.selected = (self.selected + if forward { 1 } else { count - 1 }) % count;
    }
    /// Draw the buttons and the line above them, which joins the frame.
    fn render(&mut self, buf: &mut Buffer, area: Rect, active: Style) {
        draw_rule(buf, area, 0);
        buf.set_string(area.x, area.y, "├", Style::new().fg(LINE));
        buf.set_string(area.right() - 1, area.y, "┤", Style::new().fg(LINE));
        let styles: Vec<_> = (0..self.labels.len())
            .map(|index| {
                if index == self.selected {
                    active
                } else {
                    Style::new()
                }
            })
            .collect();
        let row = Rect::new(area.x + 1, area.y + 1, area.width - 2, 1);
        self.areas = draw_buttons(buf, row, &self.labels, &styles);
    }
    fn at(&self, at: Position) -> Option<usize> {
        self.areas.iter().position(|area| area.contains(at))
    }
}

/// A question with buttons. The last one cancels.
pub struct Confirm {
    message: Vec<String>,
    size: Option<(u16, u16)>,
    actions: Vec<Option<Run>>,
    buttons: Buttons,
}

impl Confirm {
    pub fn new(message: Vec<String>, actions: Vec<(&'static str, Run)>) -> Self {
        let (mut labels, actions): (Vec<_>, Vec<_>) = actions.into_iter().unzip();
        labels.push("Cancel");
        Self {
            message,
            size: None,
            actions: actions.into_iter().map(Some).collect(),
            buttons: Buttons::new(labels),
        }
    }

    pub fn ask(message: &str, button: &'static str, run: impl FnOnce(&mut Ctx) + 'static) -> Self {
        let message = message.lines().map(str::to_owned).collect();
        Self::new(message, vec![(button, Box::new(run))])
    }

    pub fn size(self, width: u16, height: u16) -> Self {
        let size = Some((width, height));
        Self { size, ..self }
    }

    fn press(&mut self, index: usize, ctx: &mut Ctx) {
        ctx.close();
        if let Some(run) = self.actions.get_mut(index).and_then(Option::take) {
            run(ctx);
        }
    }
}

impl View for Confirm {
    fn render(&mut self, buf: &mut Buffer, area: Rect, _ctx: &mut Ctx) {
        let default = if area.width > 120 {
            area.width / 2
        } else {
            area.width
        };
        let (width, height) = self.size.unwrap_or((default, 0));
        let width = width.min(area.width);
        let lines = self
            .message
            .iter()
            .flat_map(|text| textwrap::wrap(text, usize::from(width.saturating_sub(4)).max(1)));
        let lines: Vec<_> = lines.collect();
        let height = height.max(lines.len() as u16 + 4);
        let area = area.centered(Constraint::Length(width), Constraint::Length(height));
        let inner = popup(buf, area, "");
        if inner.height < 3 {
            return;
        }
        for (y, line) in lines.iter().enumerate() {
            draw_text(
                buf,
                inner.inner(Margin::new(1, 0)),
                y as u16,
                line,
                TEXT.into(),
            );
        }
        let bottom = Rect {
            y: area.bottom() - 3,
            height: 3,
            ..area
        };
        self.buttons.render(buf, bottom, SELECTED);
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        match action {
            Action::Right | Action::NextTab => self.buttons.step(true),
            Action::Left | Action::PreviousTab => self.buttons.step(false),
            Action::Confirm => self.press(self.buttons.selected, ctx),
            Action::Close => ctx.close(),
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        match (self.buttons.at(at), click) {
            (Some(index), Click::Left) => self.buttons.selected = index,
            (Some(index), Click::Double) => self.press(index, ctx),
            (None, Click::Double) => ctx.close(),
            (Some(_), Click::ScrollUp) => self.buttons.step(false),
            (Some(_), Click::ScrollDown) => self.buttons.step(true),
            _ => {}
        }
    }
}

/// Asks for a text.
pub struct Prompt {
    title: &'static str,
    label: &'static str,
    input: TextInput,
    buttons: Buttons,
    run: Option<RunWith>,
    input_area: Rect,
}

impl Prompt {
    pub fn new(
        title: &'static str,
        label: &'static str,
        button: &'static str,
        text: &str,
        run: impl FnOnce(&mut Ctx, String) + 'static,
    ) -> Self {
        let mut input = TextInput::new(text);
        input.typing = true;
        Self {
            title,
            label,
            input,
            buttons: Buttons::new(vec![button, "Cancel"]),
            run: Some(Box::new(run)),
            input_area: Rect::default(),
        }
    }

    fn press(&mut self, index: usize, ctx: &mut Ctx) {
        ctx.close();
        if let Some(run) = self.run.take_if(|_| index == 0) {
            run(ctx, self.input.text().to_owned());
        }
    }
}

impl View for Prompt {
    fn render(&mut self, buf: &mut Buffer, area: Rect, _ctx: &mut Ctx) {
        let area = area.centered(Constraint::Length(50), Constraint::Length(7));
        let inner = popup(buf, area, self.title).inner(Margin::new(1, 0));
        if inner.height < 5 {
            return;
        }
        draw_text(buf, inner, 1, self.label, TEXT.into());
        let width = self.label.width() as u16;
        let width = if width > 0 { width + 2 } else { 0 };
        self.input_area = Rect {
            x: inner.x + width,
            width: inner.width.saturating_sub(width),
            height: 3,
            ..inner
        };
        let border = if self.input.typing { DIM } else { LINE };
        let block = Block::bordered().border_style(border);
        let text = block.inner(self.input_area);
        block.render(self.input_area, buf);
        Line::from(self.input.spans(text.width, Style::new())).render(text, buf);
        let active = if self.input.typing {
            Style::new().reversed()
        } else {
            SELECTED
        };
        let bottom = Rect {
            y: area.bottom() - 3,
            height: 3,
            ..area
        };
        self.buttons.render(buf, bottom, active);
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        self.input.typing.then_some(&mut self.input)
    }

    fn typed(&mut self, typed: Typed, ctx: &mut Ctx) {
        if typed == Typed::Confirm {
            self.press(self.buttons.selected, ctx);
        }
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        match action {
            Action::Down | Action::Right => self.buttons.step(true),
            Action::Up | Action::Left => self.buttons.step(false),
            Action::Confirm => self.press(self.buttons.selected, ctx),
            Action::FocusInput => self.input.typing = true,
            Action::Close => ctx.close(),
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        match (self.buttons.at(at), click) {
            (Some(index), Click::Left) => {
                self.input.typing = false;
                self.buttons.selected = index;
            }
            (Some(index), Click::Double) => self.press(index, ctx),
            (None, Click::Double) if self.input_area.contains(at) => self.input.typing = true,
            _ => {}
        }
    }
}

/// How many columns are as wide as a row is high.
fn columns_per_row() -> f64 {
    let size = crossterm::terminal::window_size().ok();
    let size = size.filter(|size| size.width > 0 && size.height > 0 && size.columns > 0);
    size.map_or(2.0, |size| {
        let (height, width) = (f64::from(size.height), f64::from(size.width));
        height / f64::from(size.rows) * f64::from(size.columns) / width
    })
}

/// A row of a table after wrapping, with the index of its entry.
struct TableRow {
    cells: [String; 2],
    entry: usize,
    style: Style,
}

impl Row for TableRow {
    fn text(&self) -> String {
        self.cells.join(" ")
    }
}

/// Entries with a name and a text, which can take several rows.
struct Table {
    entries: Vec<[String; 2]>,
    /// In percent.
    widths: [u16; 2],
    rows: List<TableRow>,
    area: Rect,
}

impl Table {
    fn new(entries: Vec<[String; 2]>, widths: [u16; 2]) -> Self {
        Self {
            entries,
            widths,
            rows: List::default(),
            area: Rect::default(),
        }
    }

    fn columns(&self, area: Rect) -> [Rect; 2] {
        Layout::horizontal(self.widths.map(Constraint::Percentage))
            .spacing(2)
            .areas(area)
    }

    /// Wrap the texts for a popup of this width, and return how high it gets.
    fn wrap(&mut self, width: u16) -> usize {
        let columns = self.columns(Rect::new(0, 0, width.saturating_sub(4), 1));
        self.rows.items.clear();
        for (entry, [name, text]) in self.entries.iter().enumerate() {
            let wrap = |text: &str, area: Rect| -> Vec<String> {
                let lines = textwrap::wrap(text, usize::from(area.width.max(1)));
                lines.into_iter().map(|line| line.into_owned()).collect()
            };
            let mut names = wrap(name, columns[0]).into_iter();
            let mut texts = wrap(text, columns[1]).into_iter();
            // Without a text, the name is a heading.
            let style = if text.is_empty() {
                HIGHLIGHTED
            } else {
                Style::new()
            };
            loop {
                let (name, text) = (names.next(), texts.next());
                if name.is_none() && text.is_none() {
                    break;
                }
                let cells = [name, text].map(Option::unwrap_or_default);
                self.rows.items.push(TableRow {
                    cells,
                    entry,
                    style,
                });
            }
        }
        self.rows.items.len() + 4
    }

    fn render(&mut self, buf: &mut Buffer, inner: Rect, header: [&str; 2]) {
        let inner = inner.inner(Margin::new(1, 0));
        for (area, text) in self.columns(inner).into_iter().zip(header) {
            draw_text(buf, area, 0, text, Style::new());
        }
        draw_rule(buf, inner, 1);
        self.area = Rect {
            y: inner.y + 2.min(inner.height),
            height: inner.height.saturating_sub(2),
            ..inner
        };
        self.rows.set_height(self.area.height);
        let columns = self.columns(self.area);
        for (y, index) in self.rows.visible().enumerate() {
            let row = &self.rows.items[index];
            let selected = index == self.rows.cursor && row.style != HIGHLIGHTED;
            let style = if selected { SELECTED } else { row.style };
            buf.set_style(
                Rect {
                    y: self.area.y + y as u16,
                    height: 1,
                    ..self.area
                },
                style,
            );
            for (area, text) in columns.into_iter().zip(&row.cells) {
                draw_text(buf, area, y as u16, text, style);
            }
        }
    }

    fn mouse(&mut self, at: Position, click: Click) -> bool {
        match click {
            Click::ScrollDown => self.rows.scroll(true),
            Click::ScrollUp => self.rows.scroll(false),
            Click::Left | Click::Double if self.area.contains(at) => {
                if let Some(index) = self.rows.row_at(self.area, at.y) {
                    self.rows.select(index);
                    return click == Click::Double;
                }
            }
            _ => {}
        }
        false
    }
}

/// Everything about a song, or a summary of several.
pub struct Info {
    table: Table,
    /// The file, if it is one song.
    song: Option<String>,
    pending: Option<Pending<Vec<[String; 2]>>>,
}

impl Info {
    pub fn song(song: &Song) -> Self {
        let mut entries = vec![["File".into(), song.file.clone()]];
        if !song.file_name().is_empty() {
            entries.push(["Filename".into(), song.file_name().into()]);
        }
        let rows = |name: &str, tag: &str| {
            let values = song.tags.get(tag).into_iter().flatten();
            values
                .map(|value| [name.to_owned(), value.clone()])
                .collect::<Vec<_>>()
        };
        for (tag, name) in Song::MAIN_TAGS {
            entries.extend(rows(name, tag));
        }
        entries.extend(
            song.duration
                .map(|duration| ["Duration".into(), clock(duration)]),
        );
        entries.extend(song.other_tags().flat_map(|tag| rows(tag, tag)));
        Self {
            table: Table::new(entries, [30, 70]),
            song: Some(song.file.clone()),
            pending: None,
        }
    }

    pub fn songs(songs: &[Song]) -> Self {
        Self {
            table: Table::new(Self::summary(songs), [50, 50]),
            song: None,
            pending: None,
        }
    }

    pub fn loading(pending: Pending<Vec<[String; 2]>>) -> Self {
        let status = vec![["Status".into(), "Loading selection…".into()]];
        Self {
            table: Table::new(status, [50, 50]),
            song: None,
            pending: Some(pending),
        }
    }

    pub fn summary(songs: &[Song]) -> Vec<[String; 2]> {
        let different = |tag: &str| {
            let values = songs.iter().filter_map(|song| song.tags.get(tag)).flatten();
            values.collect::<HashSet<_>>().len().to_string()
        };
        let duration: Duration = songs.iter().filter_map(|song| song.duration).sum();
        [
            ("Songs", songs.len().to_string()),
            ("Total duration", clock(duration)),
            ("Artists", different("artist")),
            ("Albums", different("album")),
            ("Genres", different("genre")),
        ]
        .map(|(name, text)| [name.to_owned(), text])
        .into()
    }

    /// The largest width at which the popup is not much wider than high.
    fn size(&mut self, area: Rect) -> (u16, u16) {
        let max = area.centered(Constraint::Percentage(80), Constraint::Percentage(80));
        let ratio = 2.0 * columns_per_row();
        // Summaries have five rows, also while they load.
        let least = if self.song.is_some() { 0 } else { 9 };
        let mut height = |width| self.table.wrap(width).max(least).min(max.height.into()) as u16;
        let (mut low, mut high) = (1, max.width.max(1));
        while low < high {
            let width = (low + high).div_ceil(2);
            if f64::from(width) <= f64::from(height(width)) * ratio {
                low = width;
            } else {
                high = width - 1;
            }
        }
        if self.song.is_some() {
            return (low, height(low));
        }
        let width = low.max(
            34.min(max.width)
                .min((f64::from(max.height) * ratio) as u16),
        );
        let height = height(width).max((f64::from(width) / ratio).ceil() as u16);
        (width, height.min(max.height))
    }

    /// Go to the artist or album under the cursor.
    fn follow(&self, ctx: &mut Ctx) {
        let Some(row) = self.table.rows.selected() else {
            return;
        };
        let [name, value] = &self.table.entries[row.entry];
        let album = name == "Album";
        if !album && name != "Artist" && name != "albumartist" {
            return;
        }
        ctx.close();
        let file = self.song.as_deref().unwrap_or_default();
        if let Some(id) = file.strip_prefix("spotify:track:") {
            let path = if album {
                format!("rspc://catalog/album/{id}")
            } else {
                format!("rspc://catalog/artist/{id}/{}", form_encoded(value))
            };
            ctx.open(Catalog(Browser::catalog(path, value)));
        } else {
            ctx.goto(if album { ALBUMS } else { ARTISTS }, value);
        }
    }
}

impl View for Info {
    fn render(&mut self, buf: &mut Buffer, area: Rect, _ctx: &mut Ctx) {
        let (width, height) = self.size(area);
        let area = area.centered(Constraint::Length(width), Constraint::Length(height));
        let title = if self.song.is_some() {
            "Song info"
        } else {
            "Selection info"
        };
        let inner = popup(buf, area, title);
        self.table.wrap(width);
        self.table.render(buf, inner, ["Tag", "Value"]);
    }

    fn poll(&mut self, _ctx: &mut Ctx) {
        match Pending::take(&mut self.pending) {
            Some(Ok(entries)) => self.table.entries = entries,
            Some(Err(error)) => self.table.entries = vec![["Error".into(), error.to_string()]],
            None => {}
        }
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        match action {
            Action::Close => ctx.close(),
            Action::Confirm | Action::Right => self.follow(ctx),
            Action::Search | Action::Select | Action::SelectRange | Action::InvertSelection => {}
            _ => return self.table.rows.navigate(action),
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        if self.table.mouse(at, click) {
            self.follow(ctx);
        }
    }
}

/// All keyboard shortcuts.
pub struct Help(Table);

impl Help {
    pub fn new() -> Self {
        Self(Table::new(Vec::new(), [20, 80]))
    }
}

impl View for Help {
    fn render(&mut self, buf: &mut Buffer, area: Rect, _ctx: &mut Ctx) {
        let area = area.centered(Constraint::Percentage(90), Constraint::Percentage(90));
        let widest = (f64::from(area.height) * 2.0 * columns_per_row()) as u16;
        let area = area.centered_horizontally(Constraint::Length(widest.min(area.width)));
        let filter = self
            .0
            .rows
            .filter
            .as_ref()
            .map(|filter| filter.text().to_lowercase());
        let title = match &self.0.rows.filter {
            Some(filter) => format!("Keybinds | [FILTER]: {}", filter.text()),
            None => "Keybinds".into(),
        };
        self.0.entries.clear();
        for section in SECTIONS {
            let keys = section.keys.iter().map(|(keys, _, text)| [*keys, *text]);
            let keys = keys.filter(|row| {
                let filter = filter.as_deref().unwrap_or_default();
                row.iter().any(|text| text.to_lowercase().contains(filter))
            });
            let mut keys = keys.map(|row| row.map(str::to_owned)).peekable();
            if keys.peek().is_none() {
                continue;
            }
            if !self.0.entries.is_empty() {
                self.0.entries.push([" ".into(), String::new()]);
            }
            self.0.entries.push([section.name.into(), String::new()]);
            self.0.entries.extend(keys);
        }
        let inner = popup(buf, area, &title);
        self.0.wrap(area.width);
        self.0.render(buf, inner, ["Key", "Description"]);
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        self.0.rows.filter.as_mut().filter(|filter| filter.typing)
    }

    fn typed(&mut self, typed: Typed, _ctx: &mut Ctx) {
        if typed == Typed::Cancel {
            self.0.rows.filter = None;
        }
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        match action {
            Action::Close => ctx.close(),
            Action::Select | Action::SelectRange | Action::InvertSelection => {}
            _ => return self.0.rows.navigate(action),
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, _ctx: &mut Ctx) {
        self.0.mouse(at, click);
    }
}

/// An artist or album that does not have to be in the library.
struct Catalog(Browser);

impl View for Catalog {
    fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &mut Ctx) {
        let area = area.inner(Margin::new(2, 1));
        let inner = popup(buf, area, "");
        let title = format!(" {} · Spotify catalog ", self.0.title());
        let text = widgets::shorten(&title, inner.width.into());
        buf.set_string(inner.x, area.y, text, Style::new().fg(LINE));
        self.0.render(buf, inner, ctx);
    }
    fn poll(&mut self, ctx: &mut Ctx) {
        self.0.poll(ctx);
    }
    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        self.0.changed(change, ctx);
    }
    fn input(&mut self) -> Option<&mut TextInput> {
        self.0.input()
    }
    fn typed(&mut self, typed: Typed, ctx: &mut Ctx) {
        self.0.typed(typed, ctx);
    }
    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        if action == Action::Left && self.0.at_top() {
            ctx.close();
            return true;
        }
        let done = self.0.action(action, ctx);
        if !done && action == Action::Close {
            ctx.close();
        }
        true
    }
    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        self.0.mouse(at, click, ctx);
    }
}
