//! The form to search with, and the songs it finds.
use ratatui::{
    buffer::Buffer,
    layout::{Margin, Position, Rect},
};

use super::{
    Change, Click, Ctx, View, actions, browser,
    client::{Client, Entry, Pending, Song, command},
    entries::{Placed, placed, preview_list, preview_song},
    form::{Form, Row},
    input::{TextInput, Typed},
    keys::Action,
    list::{List, Rows},
    modal::{Item, Menu},
    undo::History,
};

/// The search modes with their operators in the protocol.
const MODES: [(&str, &str); 6] = [
    ("Contains", "contains"),
    ("Exact", "=="),
    ("Not exact", "!="),
    ("Starts with", "starts_with"),
    ("Regex", "=~"),
    ("Not regex", "!~"),
];

pub struct Search {
    form: Form,
    results: List<Placed>,
    pending: Option<Pending<Vec<Song>>>,
    /// The results have the focus instead of the form.
    browsing: bool,
    history: History<Vec<String>>,
    columns: [Rect; 3],
}

impl Search {
    pub fn new() -> Self {
        let field = |id, label| Row::field(id, label, "<None>");
        let form = Form::new(vec![
            field("any", "Any Tag"),
            field("artist", "Artist"),
            field("album", "Album"),
            field("albumartist", "Album Artist"),
            field("title", "Title"),
            field("file", "Filename"),
            field("genre", "Genre"),
            Row::rule(),
            Row::choice("mode", "Search mode", MODES[0].0),
            Row::choice("case", "Case sensitive", "No"),
            Row::rule(),
            Row::button("reset", "Reset"),
        ]);
        Self {
            history: History::new(form.texts()),
            form,
            results: List::default(),
            pending: None,
            browsing: false,
            columns: [Rect::default(); 3],
        }
    }

    fn command(&mut self) -> Option<String> {
        let value =
            |form: &mut Form, id| form.row(id).map_or(String::new(), |row| row.value.clone());
        let mode = value(&mut self.form, "mode");
        let operator = MODES
            .iter()
            .find(|(name, _)| *name == mode)
            .map_or("contains", |mode| mode.1);
        let search = if value(&mut self.form, "case") == "Yes" {
            "find"
        } else {
            "search"
        };
        let filters = self.form.fields().filter_map(|(tag, input)| {
            let text = input
                .text()
                .trim()
                .replace('\\', "\\\\")
                .replace('\'', "\\'");
            (!text.is_empty()).then(|| format!("({tag} {operator} '{text}')"))
        });
        let filters: Vec<_> = filters.collect();
        (!filters.is_empty()).then(|| command(search, [format!("({})", filters.join(" AND "))]))
    }

    fn search(&mut self, ctx: &Ctx) {
        self.pending = self.command().map(|command| {
            let run = move |client: &mut Client| client.songs(&command);
            ctx.library.request(Some("search"), run)
        });
        if self.pending.is_none() {
            self.results = List::default();
        }
    }

    fn stop_typing(&mut self, ctx: &Ctx) {
        if self.form.stop_typing() {
            self.search(ctx);
        }
    }

    fn activate(&mut self, ctx: &Ctx) {
        if self.form.edit() {
            return;
        }
        let row = self.form.focused();
        match row.id {
            "mode" => {
                let mode = MODES
                    .iter()
                    .position(|(name, _)| *name == row.value)
                    .unwrap_or(0);
                row.value = MODES[(mode + 1) % MODES.len()].0.into();
            }
            "case" => row.value = if row.value == "No" { "Yes" } else { "No" }.into(),
            _ => {
                *self = Self {
                    columns: self.columns,
                    form: self.form_with_focus(),
                    history: std::mem::take(&mut self.history),
                    ..Self::new()
                }
            }
        }
        self.search(ctx);
    }

    /// An empty form with the focus on the same row.
    fn form_with_focus(&self) -> Form {
        let mut form = Self::new().form;
        form.focused = self.form.focused;
        form
    }

    /// Undo or redo a change of the form, and search again.
    fn step(&mut self, back: bool, times: usize, ctx: &mut Ctx) {
        let mut target = None;
        for _ in 0..times.clamp(1, 100) {
            match self.history.step(back) {
                Some(texts) => target = Some(texts),
                None => break,
            }
        }
        let Some(texts) = target else {
            ctx.info(if back {
                "Nothing to undo"
            } else {
                "Nothing to redo"
            });
            return;
        };
        self.form.set_texts(&texts);
        self.search(ctx);
        self.browsing &= self.pending.is_some();
    }

    /// Remember what the user has changed, but not every letter.
    fn record(&mut self) {
        if self.form.input().is_none() {
            self.history.record(self.form.texts());
        }
    }

    fn open_menu(&self, ctx: &mut Ctx) {
        let all = self.results.entries(true);
        let entries = self.results.entries(false);
        let mut whole = Vec::new();
        if !all.is_empty() {
            for (label, replace) in [
                ("Add all to queue", false),
                ("Replace queue with all", true),
            ] {
                let all = all.clone();
                whole.push(Item::new(label, move |ctx| {
                    actions::enqueue(ctx, &all, replace, None)
                }));
            }
            whole.push(actions::create_item(
                "Create playlist from all",
                all.clone(),
                String::new(),
            ));
            whole.push(Item::new("Add all to playlist", |ctx| {
                actions::save(ctx, all, "")
            }));
        }
        let some = vec![
            actions::create_item("Create playlist", entries.clone(), String::new()),
            actions::save_item(entries.clone()),
        ];
        let library = actions::Library::new(ctx, entries);
        let library_at = whole.len() + 2;
        let menu = Menu::new(vec![whole, some, vec![Item::cancel()]]);
        ctx.open(menu.library(library, library_at));
    }

    fn act_on_form(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        match action {
            Action::Right if !self.results.items.is_empty() => self.browsing = true,
            Action::Confirm => self.activate(ctx),
            Action::FocusInput => _ = self.form.edit(),
            Action::Delete | Action::Cut => {
                let before = self.form.texts();
                let empty = Self::new().form.rows.swap_remove(self.form.focused);
                *self.form.focused() = empty;
                if self.form.texts() != before {
                    self.search(ctx);
                }
            }
            Action::ShowInfo if self.results.items.is_empty() => {
                ctx.warn("Select a search result to view song info");
            }
            Action::Add | Action::Save => {}
            _ => {
                return self.form.navigate(action, ctx.times())
                    || actions::act(
                        ctx,
                        action,
                        |all| self.results.entries(all),
                        |_| String::new(),
                    );
            }
        }
        true
    }
}

impl View for Search {
    fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &mut Ctx) {
        self.record();
        ctx.load_plays(self.results.songs_around_cursor());
        self.columns = browser::columns(buf, area, true);
        let [left, middle, right] = self.columns;
        let margin = Margin::new(1, 0);
        if self.browsing {
            self.form.render(buf, left.inner(margin));
            self.columns[1] = self.results.render(buf, middle, true);
            if let Some(Entry::Song(song)) = self.results.selected().map(|item| &item.entry) {
                preview_song(buf, right, song, &ctx.plays);
            }
        } else {
            self.form.render(buf, middle.inner(margin));
            self.results.set_height(right.height);
            preview_list(buf, right, &self.results.items[self.results.visible()]);
        }
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        match Pending::take(&mut self.pending) {
            Some(Ok(songs)) => {
                ctx.info(format!("Found {} matching songs", songs.len()));
                self.results = List::new(placed(songs.into_iter().map(Entry::Song)));
            }
            Some(Err(error)) => ctx.warn(format!("{error:#}")),
            None => {}
        }
    }

    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        match change {
            Change::Connected => {
                self.pending = None;
                self.browsing = false;
                self.results = List::default();
            }
            Change::Hidden if !self.browsing => self.stop_typing(ctx),
            _ => {}
        }
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        if self.browsing {
            self.results.input()
        } else {
            self.form.input()
        }
    }

    fn typed(&mut self, typed: Typed, ctx: &mut Ctx) {
        if self.browsing {
            self.results.typed(typed);
        } else {
            match typed {
                Typed::Added | Typed::Removed => self.pending = None,
                Typed::Confirm | Typed::Cancel => self.search(ctx),
                Typed::Nothing => {}
            }
        }
    }

    fn rows(&mut self) -> Option<&mut dyn Rows> {
        self.browsing.then_some(&mut self.results as _)
    }

    fn path(&self) -> Vec<String> {
        let results = self.browsing.then(|| "Results".to_owned());
        results.into_iter().collect()
    }

    fn open_path(&mut self, path: &[String]) {
        self.results.unpick();
        self.browsing = !path.is_empty() && !self.results.items.is_empty();
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        self.record();
        if matches!(action, Action::Undo | Action::Redo) {
            self.step(action == Action::Undo, ctx.times(), ctx);
            return true;
        }
        if !self.browsing {
            return self.act_on_form(action, ctx);
        }
        match action {
            Action::Left => {
                self.results.unpick();
                self.browsing = false;
            }
            Action::Right => {
                let entry = self.results.selected().map(|item| item.entry.clone());
                actions::enqueue(ctx, entry.as_slice(), false, None);
            }
            Action::Confirm if self.results.picked.is_empty() => {
                let play = Some(self.results.cursor);
                actions::enqueue(ctx, &self.results.entries(true), true, play);
            }
            Action::Confirm => {}
            Action::ContextMenu => self.open_menu(ctx),
            _ => {
                return self.results.navigate(action, ctx.count)
                    || actions::act(
                        ctx,
                        action,
                        |all| self.results.entries(all),
                        |_| String::new(),
                    );
            }
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        let [left, middle, right] = self.columns;
        let clicked = matches!(click, Click::Left | Click::Double);
        if !self.browsing {
            match click {
                Click::Scroll(down) => {
                    self.stop_typing(ctx);
                    self.form.scroll(down);
                }
                _ if clicked && right.contains(at) && !self.results.items.is_empty() => {
                    self.stop_typing(ctx);
                    self.browsing = true;
                    if let Some(row) = self.results.row_at(right, at.y) {
                        self.results.select(row);
                    }
                }
                _ if clicked && middle.contains(at) => {
                    self.stop_typing(ctx);
                    if self.form.focus_at(at) && click == Click::Double {
                        self.activate(ctx);
                    }
                }
                _ => {}
            }
            return;
        }
        let row = self
            .results
            .row_at(middle, at.y)
            .filter(|_| middle.contains(at));
        match click {
            Click::Scroll(down) => self.results.scroll(down),
            Click::Left | Click::Double if left.contains(at) => {
                self.results.unpick();
                self.browsing = false;
                self.form.focus_at(at);
            }
            Click::Left if row.is_some() => self.results.select(row.unwrap_or_default()),
            Click::Left | Click::Double if row.is_some() || right.contains(at) => {
                actions::enqueue(ctx, &self.results.entries(false), false, None);
            }
            Click::Middle | Click::Right => {
                if let Some(row) = row {
                    self.results.select(row);
                    if click == Click::Middle {
                        let entry = self.results.items[row].entry.clone();
                        actions::enqueue(ctx, &[entry], false, None);
                    }
                }
                if click == Click::Right {
                    self.open_menu(ctx);
                }
            }
            _ => {}
        }
    }
}
