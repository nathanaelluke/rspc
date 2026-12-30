//! What keys and commands do in the whole interface: motions after `d` and `y`,
//! registers, marks, jumps and everything after a colon.
use crossterm::event::{KeyCode, KeyEvent};
use std::{collections::BTreeMap, ops::RangeInclusive};

use super::{
    App, Change, Ctx, PLAYLISTS, State, TABS, actions,
    client::{Entry, Folder, command},
    command::{CommandLine, Entered},
    ex::{self, Place as Rowed},
    keys::{Action, Press, Scope, events, is_cancel, normalize},
    list::Rows,
    modal::{Help, Info},
    options,
    registers::exists,
    sort::SortKey,
    widgets::count as counted,
};

const MAX_JUMPS: usize = 100;

/// An action that was typed, with what it needs.
#[derive(Clone, Copy)]
struct Step {
    action: Action,
    count: Option<usize>,
    register: Option<char>,
    /// The motion after an action like `d`.
    motion: Option<(Action, Option<usize>)>,
}

/// A row that one can go back to.
#[derive(Clone, PartialEq)]
pub struct Place {
    tab: usize,
    path: Vec<String>,
    row: usize,
    text: Option<String>,
}

/// What was typed before and matters to what comes next.
#[derive(Default)]
pub struct Typing {
    pub line: Option<CommandLine>,
    history: Vec<String>,
    /// Waits for a motion.
    operator: Option<Step>,
    /// Waits for a letter.
    letter: Option<Step>,
    register: Option<char>,
    last_change: Option<Step>,
    jumps: Vec<Place>,
    /// Where in the jumps the cursor is. At the end unless some were undone.
    jump: usize,
    marks: BTreeMap<char, Place>,
    pub last_tab: usize,
    /// The last action went somewhere else, and one may want to go back.
    jumped: bool,
    /// The last action went through the jumps, which stay as they are.
    traveled: bool,
    /// The keys of `:normal` are being pressed.
    nested: bool,
}

/// Actions after which `''` goes back.
fn is_jump(action: Action) -> bool {
    use Action::*;
    matches!(
        action,
        Top | Bottom
            | Percent
            | ScreenTop
            | ScreenMiddle
            | ScreenBottom
            | NextAlbum
            | PreviousAlbum
            | NextArtist
            | PreviousArtist
            | NextResult
            | PreviousResult
            | Search
            | SearchArtist
            | SearchArtistBack
            | QueueJumpToCurrent
            | GoToMark
    )
}

/// Actions that `.` repeats.
fn is_change(action: Action) -> bool {
    use Action::*;
    matches!(
        action,
        Cut | Put
            | PutBefore
            | MoveDown
            | MoveUp
            | Add
            | ToggleLiked
            | QueueShuffle
            | Increase
            | Decrease
    )
}

/// Actions for as many rows as the number in front of them says.
fn takes_rows(action: Action) -> bool {
    use Action::*;
    matches!(action, Cut | Copy | Add | ToggleLiked | Save | ShowInfo)
}

impl App {
    fn rows(&mut self) -> Option<&mut dyn Rows> {
        self.tabs[self.tab].rows()
    }

    fn is_selecting(&mut self) -> bool {
        self.modals.is_empty() && self.rows().is_some_and(|rows| rows.is_selecting())
    }

    /// Which shortcuts apply now.
    pub fn scopes(&mut self) -> Vec<Scope> {
        let mut scopes = Vec::new();
        if self.modals.is_empty() {
            match self.tab {
                0 => scopes.push(Scope::Queue),
                1 => scopes.push(Scope::Gx),
                _ => {}
            }
        }
        if self.is_selecting() {
            scopes.push(Scope::Visual);
        }
        if self.typing.operator.is_some() {
            scopes.push(Scope::Object);
        }
        scopes
    }

    /// The name of the mode, or what was typed so far.
    pub fn mode(&mut self) -> String {
        let typing = &self.typing;
        let mut text = String::new();
        let steps = typing.operator.iter().chain(&typing.letter);
        let register = steps.clone().find_map(|step| step.register);
        if let Some(name) = register.or(typing.register) {
            text.extend(['"', name]);
        }
        for step in steps {
            text.extend(step.count.map(|count| count.to_string()));
            text.push(match step.action {
                Action::CutMotion => 'd',
                Action::CopyMotion => 'y',
                Action::GoToMark => '\'',
                Action::Register => '"',
                _ => '@',
            });
        }
        text += &self.keys.pending();
        if !text.is_empty() {
            text
        } else if self.top().0.input().is_some() {
            "Insert".into()
        } else if self.is_selecting() {
            "Visual".into()
        } else {
            "Normal".into()
        }
    }

    pub fn key(&mut self, key: KeyEvent) {
        if let Some(mut line) = self.typing.line.take() {
            match line.press(key, &self.typing.history) {
                Entered::Nothing => self.typing.line = Some(line),
                Entered::Run(line) if !line.is_empty() => {
                    self.typing.history.retain(|other| *other != line);
                    self.typing.history.push(line.clone());
                    self.execute(&line);
                }
                Entered::Cancel | Entered::Run(_) => {}
            }
            return;
        }
        if let Some(step) = self.typing.letter.take() {
            match normalize(key) {
                (KeyCode::Char(letter), modifiers) if modifiers.is_empty() => {
                    self.with_letter(step, letter);
                }
                _ => self.typing.operator = None,
            }
            return;
        }
        let (view, ctx) = self.top();
        if let Some(input) = view.input() {
            let typed = input.press(key);
            view.typed(typed, ctx);
            return;
        }
        let waiting = self.typing.operator.is_some() || self.typing.register.is_some();
        if waiting && is_cancel(normalize(key)) {
            self.typing.operator = None;
            self.typing.register = None;
            return;
        }
        let scopes = self.scopes();
        for press in self.keys.press(key, &scopes) {
            self.act(press);
        }
    }

    pub fn act(&mut self, press: Press) {
        let Press { actions, count } = press;
        if let Some(operator) = self.typing.operator.take() {
            self.operate(operator, &actions, count);
            return;
        }
        let register = self.typing.register.take();
        for action in actions {
            let step = Step {
                action,
                count,
                register,
                motion: None,
            };
            if self.perform(step) {
                break;
            }
        }
    }

    /// Returns false if the key can mean something else.
    fn perform(&mut self, step: Step) -> bool {
        let Step { action, count, .. } = step;
        if !self.modals.is_empty() {
            self.ctx.count = count;
            let (view, ctx) = self.top();
            return view.action(action, ctx);
        }
        match action {
            Action::CutMotion | Action::CopyMotion => {
                let Some(rows) = self.rows() else {
                    return false;
                };
                if rows.marked() == 0 {
                    self.typing.operator = (rows.count() > 0).then_some(step);
                    return true;
                }
                let action = immediate(action);
                return self.perform(Step { action, ..step });
            }
            Action::Register | Action::GoToMark | Action::RepeatCommand => {
                self.typing.letter = Some(step);
                return true;
            }
            Action::RepeatChange => {
                match self.typing.last_change {
                    Some(change) => self.repeat(Step {
                        count: count.or(change.count),
                        ..change
                    }),
                    None => self.ctx.info("There is no change to repeat"),
                }
                return true;
            }
            _ => {}
        }
        let mut done = step;
        let times = count.unwrap_or(1).max(1);
        let mut unmark = matches!(action, Action::Cut | Action::Copy);
        if let Some(rows) = self.rows().filter(|_| takes_rows(action)) {
            if rows.marked() == 0 && times > 1 {
                rows.mark(rows.cursor()..=rows.cursor() + times - 1);
                unmark = true;
            } else if rows.is_selecting()
                && let Some(range) = rows.selection()
                && unmark
            {
                rows.mark(range.clone());
                rows.select(*range.start());
            }
            done.count = Some(rows.marked()).filter(|count| *count > 1);
        }
        let place = is_change(action).then(|| self.here());
        self.ctx.count = count;
        self.ctx.register = step.register;
        let (view, ctx) = self.top();
        let handled = view.action(action, ctx) || self.global(action, times);
        if handled {
            self.typing.jumped |= is_jump(action);
            if let Some(place) = place {
                self.typing.last_change = Some(done);
                self.typing.marks.insert('.', place);
            }
            if let Some(rows) = self.rows().filter(|_| unmark) {
                rows.unmark();
            }
        }
        handled
    }

    fn repeat(&mut self, change: Step) {
        match change.motion {
            Some((motion, count)) => {
                let operator = Step {
                    motion: None,
                    ..change
                };
                self.operate(operator, &[motion], count);
            }
            None => _ = self.perform(change),
        }
    }

    /// Cut or copy what a motion covers.
    fn operate(&mut self, operator: Step, motions: &[Action], count: Option<usize>) {
        let times = match (operator.count, count) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(1).saturating_mul(b.unwrap_or(1)).max(1)),
        };
        if motions.contains(&Action::GoToMark) {
            self.typing.letter = Some(Step {
                action: Action::GoToMark,
                register: None,
                count,
                motion: None,
            });
            self.typing.operator = Some(operator);
            return;
        }
        let Some(rows) = self.rows() else { return };
        for &motion in motions {
            let range = if motion == operator.action {
                let last = rows.cursor() + times.unwrap_or(1) - 1;
                Some(rows.cursor()..=last.min(rows.count().saturating_sub(1)))
            } else {
                rows.span(motion, times)
            };
            if let Some(range) = range {
                self.cover(operator, range);
                if operator.action == Action::CutMotion {
                    self.typing.last_change = Some(Step {
                        motion: Some((motion, count)),
                        ..operator
                    });
                }
                return;
            }
        }
    }

    fn cover(&mut self, operator: Step, range: RangeInclusive<usize>) {
        if let Some(rows) = self.rows() {
            rows.mark(range.clone());
            rows.select(*range.start());
            self.perform(Step {
                action: immediate(operator.action),
                count: None,
                ..operator
            });
        }
    }

    /// Finish an action that waited for a letter.
    fn with_letter(&mut self, step: Step, letter: char) {
        match step.action {
            Action::Register if exists(letter) => self.typing.register = Some(letter),
            Action::Register => {}
            Action::RepeatCommand => {
                if let Some(line) = self.typing.history.last().cloned()
                    && matches!(letter, ':' | '@')
                {
                    for _ in 0..step.count.unwrap_or(1).min(100) {
                        self.execute(&line);
                    }
                }
            }
            _ => {
                let operator = self.typing.operator.take();
                let Some(place) = self.marked_place(letter) else {
                    self.ctx.warn("There is no such mark");
                    return;
                };
                let Some(operator) = operator else {
                    self.typing.jumped = true;
                    self.go(&place);
                    return;
                };
                let here = self.here();
                if place.tab != here.tab || place.path != here.path {
                    self.ctx.warn("The mark is in another list");
                    return;
                }
                let (from, to) = (here.row.min(place.row), here.row.max(place.row));
                self.cover(operator, from..=to);
            }
        }
    }

    /// The place with this mark. Some of them are set by themselves.
    fn marked_place(&mut self, name: char) -> Option<Place> {
        if let '<' | '>' = name {
            let range = self.rows()?.selection()?;
            let row = if name == '<' {
                *range.start()
            } else {
                *range.end()
            };
            let here = self.here();
            return Some(Place { row, ..here });
        }
        let name = if name == '`' { '\'' } else { name };
        self.typing.marks.get(&name).cloned()
    }

    /// Where the cursor is.
    pub fn here(&mut self) -> Place {
        let path = self.tabs[self.tab].path();
        let rows = self.rows();
        let row = rows.as_ref().map_or(0, |rows| rows.cursor());
        let text = rows.and_then(|rows| rows.text(row));
        Place {
            tab: self.tab,
            path,
            row,
            text,
        }
    }

    fn go(&mut self, place: &Place) {
        self.change_tab(place.tab);
        self.tabs[self.tab].open_path(&place.path);
        let Some(rows) = self.rows() else { return };
        // The row can have moved.
        let same = (0..rows.count()).filter(|row| rows.text(*row) == place.text);
        let nearest = same.min_by_key(|row| row.abs_diff(place.row));
        rows.select(nearest.unwrap_or(place.row));
    }

    /// Remember where the cursor was before it went far away.
    pub fn note_jump(&mut self, before: Place) {
        let jumped = std::mem::take(&mut self.typing.jumped);
        if std::mem::take(&mut self.typing.traveled) {
            return;
        }
        let here = self.here();
        if (here.tab, &here.path) != (before.tab, &before.path) || jumped && here != before {
            let typing = &mut self.typing;
            typing.jumps.retain(|other| *other != before);
            typing.jumps.push(before.clone());
            if typing.jumps.len() > MAX_JUMPS {
                typing.jumps.remove(0);
            }
            typing.jump = typing.jumps.len();
            typing.marks.insert('\'', before);
        }
    }

    fn travel(&mut self, back: bool, times: usize) {
        self.typing.traveled = true;
        let here = self.here();
        let typing = &mut self.typing;
        if back && typing.jump == typing.jumps.len() {
            // To come back here with Ctrl-I.
            typing.jumps.retain(|other| *other != here);
            typing.jumps.push(here);
            typing.jump = typing.jumps.len() - 1;
        }
        let to = if back {
            typing.jump.checked_sub(times)
        } else {
            typing.jump.checked_add(times)
        };
        match to.and_then(|to| Some((to, typing.jumps.get(to)?.clone()))) {
            Some((to, place)) => {
                typing.jump = to;
                self.go(&place);
            }
            None => self.ctx.info("There is nowhere else to jump to"),
        }
    }

    /// What an action does if the open tab has nothing else to do.
    fn global(&mut self, action: Action, times: usize) -> bool {
        let Self { ctx, tab, .. } = self;
        let playing = ctx.status.state != State::Stop;
        match action {
            Action::Quit => self.quit = true,
            Action::Redraw => self.clear = true,
            Action::ShowHelp => ctx.open(Help::new(self.keys.shortcuts.clone())),
            Action::CommandMode => {
                let range = if self.is_selecting() { "'<,'>" } else { "" };
                let range = match self.ctx.count {
                    Some(count @ 2..) => format!(".,.+{}", count - 1),
                    Some(1) => ".".into(),
                    _ => range.into(),
                };
                self.typing.line = Some(CommandLine::new(&range));
            }
            Action::ShowCurrentSongInfo => match ctx.song() {
                Some((_, song)) => ctx.open(Info::song(song)),
                None => ctx.info("No song is currently playing"),
            },
            Action::LikeCurrentSong => match ctx.song() {
                Some((_, song)) => {
                    let song = vec![Entry::Song(song.clone())];
                    actions::edit_liked(ctx, crate::spotify::CollectionEdit::Add, song);
                }
                None => ctx.info("No song is currently playing"),
            },
            Action::OpenAlbum | Action::OpenArtist | Action::OpenLink => {
                match ctx.song().map(|(_, song)| song.clone()) {
                    Some(song) => actions::open(ctx, action, &song),
                    None => ctx.info("No song is currently playing"),
                }
            }
            Action::NextTrack | Action::PreviousTrack if playing => {
                let step = if action == Action::NextTrack {
                    "next"
                } else {
                    "previous"
                };
                let paused = ctx.status.state == State::Pause;
                let mut commands = vec![step.to_owned(); times.min(ctx.queue.len().max(1))];
                commands.extend(paused.then(|| "pause 1".to_owned()));
                ctx.send_all(commands);
            }
            Action::Stop if playing => ctx.send("stop"),
            Action::TogglePause => ctx.send(if playing { "pause" } else { "play" }),
            Action::ToggleRepeat => ctx.send(super::toggle("repeat", ctx.status.repeat)),
            Action::ToggleRandom => ctx.send(super::toggle("random", ctx.status.random)),
            Action::ToggleSingle => ctx.send(format!("single {}", ctx.status.single.next())),
            Action::ToggleConsume => ctx.send(format!("consume {}", ctx.status.consume.next())),
            Action::VolumeUp => change_volume(ctx, '+', ctx.settings.volume_step.into(), times),
            Action::VolumeDown => change_volume(ctx, '-', ctx.settings.volume_step.into(), times),
            Action::Increase => change_volume(ctx, '+', 1, times),
            Action::Decrease => change_volume(ctx, '-', 1, times),
            Action::SeekForward if playing => ctx.send(format!("seekcur +{}", times * 5)),
            Action::SeekBack if playing => ctx.send(format!("seekcur -{}", times * 5)),
            Action::Update => ctx.send("update"),
            Action::Rescan => ctx.send("rescan"),
            Action::Undo | Action::Redo => {
                actions::undo(ctx, "queue", action == Action::Undo);
            }
            Action::NextTab => {
                let tab = match ctx.count {
                    // As in `3gt`.
                    Some(tab) => tab.clamp(1, TABS.len()) - 1,
                    None => (*tab + 1) % TABS.len(),
                };
                self.change_tab(tab);
            }
            Action::PreviousTab => {
                let back = times % TABS.len();
                let tab = (*tab + TABS.len() - back) % TABS.len();
                self.change_tab(tab);
            }
            Action::LastTab => {
                let tab = self.typing.last_tab;
                self.change_tab(tab);
            }
            Action::Tab(tab) => self.change_tab(tab),
            Action::JumpBack | Action::JumpForward => {
                self.travel(action == Action::JumpBack, times);
            }
            Action::ShowPosition => {
                let Some(rows) = self.rows().filter(|rows| rows.count() > 0) else {
                    return false;
                };
                let (row, count) = (rows.cursor() + 1, rows.count());
                let percent = row * 100 / count;
                let text = rows.text(row - 1).unwrap_or_default();
                let text = text.lines().take(2).collect::<Vec<_>>().join(" - ");
                self.ctx
                    .info(format!("\"{text}\" row {row} of {count} --{percent}%--"));
            }
            Action::SearchArtist | Action::SearchArtistBack => {
                let Some(rows) = self.rows() else {
                    return false;
                };
                if let Some(artist) = rows.artist() {
                    rows.search(&artist, action == Action::SearchArtist);
                }
            }
            Action::Cut => ctx.warn("Nothing can be removed here"),
            Action::Put | Action::PutBefore | Action::MoveTo(_) | Action::CopyTo(_) => {
                ctx.warn("Songs cannot be put here");
            }
            _ => return false,
        }
        true
    }

    fn execute(&mut self, line: &str) {
        if let Err(problem) = self.try_execute(line) {
            self.ctx.warn(problem);
        }
    }

    fn try_execute(&mut self, line: &str) -> Result<(), String> {
        let here = self.here();
        let count = self.rows().map_or(0, |rows| rows.count());
        let selection = self.rows().and_then(|rows| rows.selection());
        let marks = &self.typing.marks;
        let mark = |name| match name {
            '<' => Some(selection.as_ref()?.start() + 1),
            '>' => Some(selection.as_ref()?.end() + 1),
            name => {
                let place = marks.get(&name)?;
                let same = place.tab == here.tab && place.path == here.path;
                same.then_some(place.row + 1)
            }
        };
        let place = Rowed {
            cursor: (here.row + 1).min(count),
            last: count,
            mark: &mark,
        };
        let Some(ex) = place.parse(line)? else {
            let words = ex::words(line)?;
            self.ctx
                .change(move |client| super::execute_words(client, &words));
            return Ok(());
        };
        let range = ex.range;
        let (args, bang) = (ex.args, ex.bang);
        // `:move` and `:copy` name the row after which the songs go.
        let target = match ex.name {
            "move" | "t" | "copy" => match place.row(args)? {
                (Some(row), "") if row <= count => Some(row),
                _ => return Err("That is not a row to put songs after".into()),
            },
            _ => None,
        };
        let step = |action| Step {
            action,
            count: None,
            register: None,
            motion: None,
        };
        let number = args.parse::<usize>().ok();
        let numbered = |action| Step {
            count: number,
            ..step(action)
        };
        match ex.name {
            "" => {
                let row = range.map_or(0, |range| range.end().saturating_sub(1));
                if let Some(rows) = self.rows() {
                    rows.unmark();
                    rows.select(row);
                    self.typing.jumped = true;
                }
            }
            "quit" | "quitall" | "qall" | "exit" | "xit" | "xall" => self.quit = true,
            "wq" | "wqall" if args.is_empty() => self.quit = true,
            "write" | "wq" | "wqall" => {
                if args.is_empty() {
                    return Err("Name the playlist to save the queue as, such as :w Mix".into());
                }
                let (line, name) = (command("save", [args]), args.to_owned());
                self.ctx.change(move |client| {
                    client.run(&line)?;
                    Ok(format!("Saved the queue as playlist {name}"))
                });
                // Without waiting, nothing would run the command.
                self.quit_after_changes |= ex.name != "write";
            }
            "read" => {
                if args.is_empty() {
                    return Err("Name the playlist to put here, such as :r Mix".into());
                }
                self.select_end(range);
                self.ctx.given = Some(vec![playlist(args)]);
                self.perform(step(Action::Put));
            }
            "edit" => {
                self.change_tab(PLAYLISTS);
                if !args.is_empty() {
                    self.tabs[PLAYLISTS].changed(Change::Open(args), &mut self.ctx);
                }
            }
            "delete" | "yank" => {
                let register = args.chars().next().filter(|name| exists(*name));
                self.mark(range);
                let action = if ex.name == "delete" {
                    Action::Cut
                } else {
                    Action::Copy
                };
                self.perform(Step {
                    register,
                    ..step(action)
                });
            }
            "put" => {
                self.select_end(range);
                let register = args.chars().next().filter(|name| exists(*name));
                let action = if bang { Action::PutBefore } else { Action::Put };
                self.perform(Step {
                    register,
                    ..step(action)
                });
            }
            "move" | "t" | "copy" => {
                self.mark(range);
                let row = target.unwrap_or(0);
                self.perform(step(if ex.name == "move" {
                    Action::MoveTo(row)
                } else {
                    Action::CopyTo(row)
                }));
                if let Some(rows) = self.rows() {
                    rows.unmark();
                }
            }
            "undo" | "earlier" => _ = self.perform(numbered(Action::Undo)),
            "redo" | "later" => _ = self.perform(numbered(Action::Redo)),
            "next" => _ = self.perform(numbered(Action::NextTrack)),
            "previous" => _ = self.perform(numbered(Action::PreviousTrack)),
            "sort" => {
                let by = match args.to_lowercase().as_str() {
                    "" | "artist" => SortKey::Artist,
                    "title" => SortKey::Title,
                    "album" => SortKey::Album,
                    "duration" | "time" => SortKey::Duration,
                    "recent" | "added" | "date" => SortKey::Recent,
                    "original" => SortKey::Original,
                    _ => return Err(format!("Songs cannot be sorted by {args}")),
                };
                self.perform(step(Action::Sort(by)));
                if bang {
                    self.perform(step(Action::ReverseSort));
                }
            }
            "global" | "vglobal" => {
                self.global_command(args, bang != (ex.name == "vglobal"))?;
            }
            "normal" => {
                // The keys could repeat this command.
                if std::mem::replace(&mut self.typing.nested, true) {
                    return Err(":normal cannot run itself".into());
                }
                for key in events(args) {
                    self.key(key);
                }
                self.typing.nested = false;
            }
            "nohlsearch" => {
                if let Some(rows) = self.rows() {
                    rows.forget_search();
                }
            }
            "set" => self.set(args)?,
            "registers" | "display" => {
                let rows = self.ctx.registers.list();
                self.show("Registers", ["Name", "Songs"], rows);
            }
            "mark" | "k" => {
                let mut letters = args.chars();
                let (Some(name), None) = (letters.next(), letters.next()) else {
                    return Err("Name the mark with one letter, such as :mark a".into());
                };
                if !name.is_ascii_alphabetic() {
                    return Err("Marks have letters as names".into());
                }
                self.select_end(range);
                let here = self.here();
                self.typing.marks.insert(name, here);
            }
            "delmarks" => {
                let marks = &mut self.typing.marks;
                marks.retain(|name, _| !(bang || args.contains(*name)));
            }
            "marks" => {
                let marks = self.typing.marks.iter();
                let rows = marks.map(|(name, place)| [name.to_string(), place.describe()]);
                let rows = rows.collect();
                self.show("Marks", ["Name", "Place"], rows);
            }
            "jumps" => {
                let jumps = self.typing.jumps.iter().enumerate();
                let rows = jumps.map(|(index, place)| {
                    let distance = self.typing.jump.abs_diff(index);
                    [distance.to_string(), place.describe()]
                });
                let rows = rows.collect();
                self.show("Jumps", ["Distance", "Place"], rows);
            }
            "history" => {
                let lines = self.typing.history.iter().enumerate();
                let rows = lines.map(|(index, line)| [(index + 1).to_string(), format!(":{line}")]);
                let rows = rows.collect();
                self.show("Commands", ["Number", "Command"], rows);
            }
            "map" | "unmap" if !args.is_empty() => {
                let (keys, action) = args.split_once(' ').unwrap_or((args, "[]"));
                if ex.name == "map" && action == "[]" {
                    return Err("Name an action, such as :map w TogglePause".into());
                }
                let map = format!("{{{keys:?}: {action}}}");
                let map =
                    ron::value::RawValue::from_ron(&map).map_err(|error| error.to_string())?;
                self.keys.customize(map)?;
            }
            "help" | "map" | "unmap" => {
                let help = Help::new(self.keys.shortcuts.clone());
                self.ctx.open(help.about(args));
            }
            "tabnext" => self.global_with(Action::NextTab, number),
            "bnext" => self.global_with(Action::NextTab, None),
            "tabprevious" | "tabNext" | "bprevious" | "bNext" => {
                self.global_with(Action::PreviousTab, number);
            }
            "tabs" => {
                let mark = |index| if index == self.tab { " >" } else { "" };
                let tabs = TABS.iter().enumerate();
                let rows = tabs.map(|(index, name)| {
                    [format!("{}{}", index + 1, mark(index)), (*name).to_owned()]
                });
                let rows = rows.collect();
                self.show("Tabs", ["Number", "Name"], rows);
            }
            "tabfirst" | "tabrewind" => self.change_tab(0),
            "tablast" => self.change_tab(TABS.len() - 1),
            "buffer" => {
                let name = args.to_lowercase();
                let found = match number {
                    Some(number) => number.checked_sub(1).filter(|tab| *tab < TABS.len()),
                    None => (TABS.iter()).position(|tab| tab.to_lowercase().starts_with(&name)),
                };
                let tab = found.filter(|_| !args.is_empty());
                self.change_tab(tab.ok_or_else(|| format!("There is no tab {args}"))?);
            }
            "file" => _ = self.perform(step(Action::ShowPosition)),
            "version" => self.ctx.info(concat!("rspc ", env!("CARGO_PKG_VERSION"))),
            "redraw" => self.clear = true,
            name => return Err(format!("Not a command: {name}")),
        }
        Ok(())
    }

    fn global_with(&mut self, action: Action, count: Option<usize>) {
        self.ctx.count = count;
        self.global(action, count.unwrap_or(1));
    }

    /// Mark the rows of a command, which are counted from 1.
    fn mark(&mut self, range: Option<RangeInclusive<usize>>) {
        if let (Some(range), Some(rows)) = (range, self.rows()) {
            let first = range.start().saturating_sub(1);
            let last = range.end().saturating_sub(1);
            rows.mark(first..=last);
            rows.select(first);
        }
    }

    fn select_end(&mut self, range: Option<RangeInclusive<usize>>) {
        if let (Some(range), Some(rows)) = (range, self.rows()) {
            rows.unmark();
            rows.select(range.end().saturating_sub(1));
        }
    }

    /// Run a command for all rows with a text, as in `:g/text/d`.
    fn global_command(&mut self, args: &str, others: bool) -> Result<(), String> {
        let mut letters = args.chars();
        let separator = letters
            .next()
            .ok_or("Search for something, as in :g/text/d")?;
        let rest = letters.as_str();
        let (text, command) = rest.split_once(separator).unwrap_or((rest, ""));
        let text = if text.is_empty() {
            options::last_search()
        } else {
            text.to_owned()
        };
        let command = command.trim().to_owned();
        let rows = self.rows().ok_or("There is no list here")?;
        let found = rows.mark_matching(&text, others);
        if found == 0 {
            return Err(format!("Nothing found: {text}"));
        }
        let name = command.split([' ', '$', '0']).next().unwrap_or_default();
        match name {
            "" | "p" | "print" => {
                self.ctx.info(format!("Marked {}", counted(found, "row")));
                Ok(())
            }
            // These work with marked rows.
            _ if !command.starts_with(['g', 'v']) => self.try_execute(&command),
            _ => Err(format!("This cannot be done for several rows: {command}")),
        }
    }

    fn set(&mut self, args: &str) -> Result<(), String> {
        if matches!(args, "" | "all") {
            self.show("Options", ["Name", "Value"], options::list());
            return Ok(());
        }
        for option in args.split_whitespace() {
            if let Some(value) = options::set(option)? {
                self.ctx.info(value);
            }
        }
        Ok(())
    }

    fn show(&mut self, title: &'static str, header: [&'static str; 2], rows: Vec<[String; 2]>) {
        if rows.is_empty() {
            self.ctx.info("There is nothing to show");
        } else {
            self.ctx.open(Info::table(title, header, rows));
        }
    }
}

impl Place {
    fn describe(&self) -> String {
        let text = self.text.as_deref().unwrap_or_default();
        let text = text.lines().take(2).collect::<Vec<_>>().join(" - ");
        let path = std::iter::once(TABS[self.tab]).chain(self.path.iter().map(String::as_str));
        let path = path.collect::<Vec<_>>().join("/");
        format!("{path}:{} {text}", self.row + 1)
    }
}

/// What an action does with marked rows, for which it does not wait for a motion.
fn immediate(action: Action) -> Action {
    if action == Action::CopyMotion {
        Action::Copy
    } else {
        Action::Cut
    }
}

fn change_volume(ctx: &mut Ctx, sign: char, step: usize, times: usize) {
    ctx.send(format!("volume {sign}{}", (step * times).min(100)));
}

fn playlist(name: &str) -> Entry {
    let path = if name.starts_with("Local Playlists/") {
        name.to_owned()
    } else {
        format!("Playlists/{name}")
    };
    Entry::Folder(Folder {
        name: name.to_owned(),
        paths: vec![path],
        playlist: true,
    })
}
