//! The interface in the terminal.
mod actions;
mod art;
mod browser;
mod client;
mod entries;
mod form;
mod gx;
mod input;
mod keys;
mod list;
mod modal;
mod plays;
mod queue;
mod search;
mod sort;
mod undo;
mod widgets;

use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event as TerminalEvent, KeyEventKind,
        KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::supports_keyboard_enhancement,
};
use ratatui::{
    buffer::Buffer,
    layout::{
        Constraint::{Fill, Length},
        Layout, Position, Rect,
    },
    style::Style,
    text::{Line, Span},
    widgets::{Block, Widget},
};
use std::{
    path::Path,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

use crate::config::UiSettings;
use crate::daemon::options::Mode;
use crate::spotify::CollectionEdit;
use client::{Client, Entry, Pending, Song, State, Status, Worker, command};
use input::{TextInput, Typed};
use keys::{Action, Keys, Scope};
use widgets::{BACKGROUND, BAR, DIM, LINE, SELECTED, SOFT, STRONG, TEXT, WHITE};

pub enum Event {
    Terminal(TerminalEvent),
    Connected,
    Disconnected,
    /// The name of what changed in the daemon.
    Changed(String),
    /// A request may have a result now.
    Done,
}

/// What a tab or popup may want to know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change<'a> {
    Shown,
    Hidden,
    Connected,
    Library,
    Playlists,
    Queue,
    Song,
    Gx,
    /// Go to this artist or album.
    Open(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Left,
    Double,
    Middle,
    Right,
    /// Whether it goes down.
    Scroll(bool),
}

/// A tab or a popup.
pub trait View {
    fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &mut Ctx);
    /// Look for results of requests.
    fn poll(&mut self, _ctx: &mut Ctx) {}
    fn changed(&mut self, _change: Change<'_>, _ctx: &mut Ctx) {}
    /// The text box that has the focus.
    fn input(&mut self) -> Option<&mut TextInput> {
        None
    }
    fn typed(&mut self, _typed: Typed, _ctx: &mut Ctx) {}
    /// Returns false if the key can mean something else.
    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool;
    fn mouse(&mut self, _at: Position, _click: Click, _ctx: &mut Ctx) {}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Info,
    Problem,
}

struct Message {
    text: String,
    level: Level,
    until: Instant,
}

/// Looks whether something is done, and says whether it still waits.
type Waiting = Box<dyn FnMut(&mut Ctx) -> bool>;

/// What tabs and popups share.
pub struct Ctx {
    pub status: Status,
    pub queue: Vec<Song>,
    pub settings: UiSettings,
    pub sorts: sort::Sorts,
    pub plays: plays::PlayCounts,
    /// For changes, which must not wait for a slow search.
    changes: Worker,
    /// Several at a time, so that nothing waits for a playlist that takes long.
    pub library: Worker,
    /// For covers and GX.
    pub slow: Worker,
    events: Sender<Event>,
    waiting: Vec<Waiting>,
    message: Option<Message>,
    opened: Vec<Box<dyn View>>,
    closed: bool,
    goto: Option<(usize, String)>,
    /// When something wants to be drawn again.
    redraw: Option<Instant>,
}

impl Ctx {
    pub fn song(&self) -> Option<(usize, &Song)> {
        let id = self.status.song?;
        let mut queue = self.queue.iter().enumerate();
        queue.find(|(_, song)| song.id == id)
    }

    fn show(&mut self, level: Level, text: String) {
        self.message = Some(Message {
            text,
            level,
            until: Instant::now() + Duration::from_secs(5),
        });
    }
    pub fn info(&mut self, text: impl Into<String>) {
        self.show(Level::Info, text.into());
    }
    pub fn warn(&mut self, text: impl Into<String>) {
        self.show(Level::Problem, text.into());
    }

    /// Load how often these songs were played, for the info about them.
    pub fn load_plays<'a>(&mut self, songs: impl IntoIterator<Item = &'a Song>) {
        self.plays.load(songs, &self.library);
    }

    /// Continue with a result once it is there.
    pub fn then<T: 'static>(
        &mut self,
        pending: Pending<T>,
        run: impl FnOnce(&mut Self, T) + 'static,
    ) {
        let mut pending = Some(pending);
        let mut run = Some(run);
        self.waiting.push(Box::new(move |ctx| {
            match Pending::take(&mut pending) {
                Some(Ok(value)) => {
                    if let Some(run) = run.take() {
                        run(ctx, value);
                    }
                }
                Some(Err(error)) => ctx.warn(format!("{error:#}")),
                None => return false,
            }
            true
        }));
    }

    /// Change something, and show the returned text if it is not empty.
    pub fn change(&mut self, run: impl FnOnce(&mut Client) -> Result<String> + Send + 'static) {
        let pending = self.changes.request(None, run);
        self.then(pending, |ctx, text| {
            if !text.is_empty() {
                ctx.info(text);
            }
        });
    }

    pub fn send(&mut self, command: impl Into<String>) {
        let command = command.into();
        self.change(move |client| client.run(&command).map(|_| String::new()));
    }

    pub fn send_all(&mut self, commands: impl IntoIterator<Item = String>) {
        let commands: Vec<_> = commands.into_iter().collect();
        self.change(move |client| client.run_list(commands).map(|()| String::new()));
    }

    pub fn open(&mut self, view: impl View + 'static) {
        self.opened.push(Box::new(view));
    }
    /// Close the popup that is handling something now.
    pub fn close(&mut self) {
        self.closed = true;
    }
    /// Show an artist or album from the library.
    pub fn goto(&mut self, tab: usize, name: &str) {
        self.goto = Some((tab, name.to_owned()));
    }

    pub fn redraw_in(&mut self, time: Duration) {
        let at = Instant::now() + time;
        self.redraw = Some(self.redraw.map_or(at, |other| other.min(at)));
    }
}

const TABS: [&str; 8] = [
    "Queue",
    "GX",
    "Artists",
    "Liked Songs",
    "Albums",
    "Playlists",
    "People",
    "Search",
];
pub const ARTISTS: usize = 2;
pub const ALBUMS: usize = 4;

struct App {
    ctx: Ctx,
    tabs: Vec<Box<dyn View>>,
    tab: usize,
    modals: Vec<Box<dyn View>>,
    keys: Keys,
    state: Worker,
    status: Option<Pending<Status>>,
    queue: Option<Pending<Vec<Song>>>,
    next_status: Instant,
    song: Option<String>,
    last_click: Option<(Position, Instant)>,
    tab_areas: Vec<Rect>,
    content: Rect,
    progress: Rect,
    /// The connection is lost.
    lost: bool,
    quit: bool,
}

impl App {
    fn new(socket: &Path, settings: UiSettings, events: &Sender<Event>) -> Self {
        let worker = |connections| Worker::start(socket, events.clone(), connections);
        let ctx = Ctx {
            status: Status::default(),
            queue: Vec::new(),
            sorts: sort::Sorts::load(),
            plays: plays::PlayCounts::default(),
            changes: worker(1),
            library: worker(8),
            slow: worker(1),
            events: events.clone(),
            waiting: Vec::new(),
            message: None,
            opened: Vec::new(),
            closed: false,
            goto: None,
            redraw: None,
            settings,
        };
        use browser::{Browser, Kind};
        Self {
            tabs: vec![
                Box::new(queue::Queue::default()),
                Box::new(gx::Gx::new(&ctx)),
                Box::new(Browser::new(Kind::Artists)),
                Box::new(Browser::new(Kind::Liked)),
                Box::new(Browser::new(Kind::Albums)),
                Box::new(Browser::new(Kind::Playlists)),
                Box::new(Browser::new(Kind::People)),
                Box::new(search::Search::new()),
            ],
            ctx,
            tab: 0,
            modals: Vec::new(),
            keys: Keys::new(),
            state: worker(1),
            status: None,
            queue: None,
            next_status: Instant::now(),
            song: None,
            last_click: None,
            tab_areas: Vec::new(),
            content: Rect::default(),
            progress: Rect::default(),
            lost: false,
            quit: false,
        }
    }

    fn top(&mut self) -> (&mut dyn View, &mut Ctx) {
        let view = self.modals.last_mut().unwrap_or(&mut self.tabs[self.tab]);
        (view.as_mut(), &mut self.ctx)
    }

    fn scope(&self) -> Scope {
        match self.tab {
            _ if !self.modals.is_empty() => Scope::Everywhere,
            0 => Scope::Queue,
            1 => Scope::Gx,
            _ => Scope::Everywhere,
        }
    }

    fn refresh_status(&mut self) {
        self.status = Some(self.state.request(Some("status"), Status::read));
        self.next_status = Instant::now() + Duration::from_secs(1);
    }

    fn changed(&mut self, change: Change<'_>) {
        for view in self.tabs.iter_mut().chain(&mut self.modals) {
            view.changed(change, &mut self.ctx);
        }
    }

    fn change_tab(&mut self, tab: usize) {
        if tab != self.tab {
            self.tabs[self.tab].changed(Change::Hidden, &mut self.ctx);
            self.tab = tab;
            self.tabs[self.tab].changed(Change::Shown, &mut self.ctx);
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Terminal(event) => self.terminal(event),
            Event::Connected => {
                if std::mem::take(&mut self.lost) {
                    self.ctx.info("Connected to rspc again");
                }
                self.refresh_status();
                self.queue = Some(self.state.request(Some("queue"), read_queue));
                self.changed(Change::Connected);
            }
            Event::Disconnected => {
                self.lost = true;
                self.ctx.status.state = State::Stop;
                self.ctx.warn("Lost the connection to rspc, trying again");
            }
            Event::Changed(name) => match name.as_str() {
                "database" => self.changed(Change::Library),
                "stored_playlist" => self.changed(Change::Playlists),
                "rspc_gx" => self.changed(Change::Gx),
                "playlist" => {
                    self.queue = Some(self.state.request(Some("queue"), read_queue));
                    self.refresh_status();
                }
                "player" | "mixer" | "options" => self.refresh_status(),
                _ => {}
            },
            Event::Done => self.poll(),
        }
        // Popups that were opened or closed meanwhile.
        if std::mem::take(&mut self.ctx.closed) {
            self.modals.pop();
        }
        self.modals.append(&mut self.ctx.opened);
        if let Some((tab, name)) = self.ctx.goto.take() {
            self.change_tab(tab);
            self.tabs[tab].changed(Change::Open(&name), &mut self.ctx);
        }
    }

    fn poll(&mut self) {
        if let Some(Ok(queue)) = Pending::take(&mut self.queue) {
            self.ctx.queue = queue;
            self.changed(Change::Queue);
        }
        if let Some(Ok(status)) = Pending::take(&mut self.status) {
            if let Some(error) = &status.error
                && self.ctx.status.error != status.error
            {
                self.ctx.warn(error.clone());
            }
            self.ctx.status = status;
        }
        let song = self.ctx.song().map(|(_, song)| song.file.clone());
        if song != self.song && self.queue.is_none() {
            self.song = song;
            self.changed(Change::Song);
        }
        for mut wait in std::mem::take(&mut self.ctx.waiting) {
            if !wait(&mut self.ctx) {
                self.ctx.waiting.push(wait);
            }
        }
        for view in self.tabs.iter_mut().chain(&mut self.modals) {
            view.poll(&mut self.ctx);
        }
    }

    fn terminal(&mut self, event: TerminalEvent) {
        match event {
            TerminalEvent::Key(key) if key.kind != KeyEventKind::Release => {
                let (view, ctx) = self.top();
                if let Some(input) = view.input() {
                    let typed = input.press(key);
                    view.typed(typed, ctx);
                    return;
                }
                let scope = self.scope();
                let actions = self.keys.press(key, scope);
                self.act(actions);
            }
            TerminalEvent::Mouse(mouse) => self.mouse(mouse),
            _ => {}
        }
    }

    fn act(&mut self, actions: Vec<Action>) {
        for action in actions {
            let (view, ctx) = self.top();
            if view.action(action, ctx) || self.modals.is_empty() && self.global(action) {
                return;
            }
        }
    }

    fn global(&mut self, action: Action) -> bool {
        let Self { ctx, tab, .. } = self;
        let playing = ctx.status.state != State::Stop;
        match action {
            Action::Quit => self.quit = true,
            Action::ShowHelp => ctx.open(modal::Help::new(self.keys.shortcuts.clone())),
            Action::CommandMode => actions::open_command_prompt(ctx),
            Action::ShowCurrentSongInfo => match ctx.song() {
                Some((_, song)) => ctx.open(modal::Info::song(song)),
                None => ctx.info("No song is currently playing"),
            },
            Action::LikeCurrentSong => match ctx.song() {
                Some((_, song)) => {
                    let song = vec![Entry::Song(song.clone())];
                    actions::edit_liked(ctx, CollectionEdit::Add, song);
                }
                None => ctx.info("No song is currently playing"),
            },
            Action::NextTrack | Action::PreviousTrack if playing => {
                let step = if action == Action::NextTrack {
                    "next"
                } else {
                    "previous"
                };
                let paused = ctx.status.state == State::Pause;
                let commands = [step, "pause 1"].map(str::to_owned);
                ctx.send_all(commands.into_iter().take(1 + usize::from(paused)));
            }
            Action::Stop if playing => ctx.send("stop"),
            Action::TogglePause => ctx.send(if playing { "pause" } else { "play" }),
            Action::ToggleRepeat => ctx.send(toggle("repeat", ctx.status.repeat)),
            Action::ToggleRandom => ctx.send(toggle("random", ctx.status.random)),
            Action::ToggleSingle => ctx.send(format!("single {}", ctx.status.single.next())),
            Action::ToggleConsume => ctx.send(format!("consume {}", ctx.status.consume.next())),
            Action::VolumeUp => ctx.send(format!("volume +{}", ctx.settings.volume_step)),
            Action::VolumeDown => ctx.send(format!("volume -{}", ctx.settings.volume_step)),
            Action::SeekForward if playing => ctx.send("seekcur +5"),
            Action::SeekBack if playing => ctx.send("seekcur -5"),
            Action::Update => ctx.send("update"),
            Action::Rescan => ctx.send("rescan"),
            Action::NextTab => {
                let next = (*tab + 1) % TABS.len();
                self.change_tab(next);
            }
            Action::PreviousTab => {
                let previous = (*tab + TABS.len() - 1) % TABS.len();
                self.change_tab(previous);
            }
            Action::Tab(tab) => self.change_tab(tab),
            _ => return false,
        }
        true
    }

    fn mouse(&mut self, event: MouseEvent) {
        let at = Position::new(event.column, event.row);
        let click = match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let double = self.last_click.take().is_some_and(|(place, time)| {
                    place == at && time.elapsed() < Duration::from_millis(500)
                });
                if double {
                    Click::Double
                } else {
                    self.last_click = Some((at, Instant::now()));
                    Click::Left
                }
            }
            MouseEventKind::Down(MouseButton::Right) => Click::Right,
            MouseEventKind::Down(MouseButton::Middle) => Click::Middle,
            MouseEventKind::ScrollDown => Click::Scroll(true),
            MouseEventKind::ScrollUp => Click::Scroll(false),
            _ => return,
        };
        if !self.modals.is_empty() || self.content.contains(at) {
            let (view, ctx) = self.top();
            view.mouse(at, click, ctx);
        } else if !matches!(click, Click::Left | Click::Double) {
        } else if let Some(tab) = self.tab_areas.iter().position(|area| area.contains(at)) {
            self.change_tab(tab);
        } else if self.progress.contains(at) && self.ctx.status.state != State::Stop {
            let part = f64::from(at.x - self.progress.x) / f64::from(self.progress.width);
            let seconds = self.ctx.status.duration.as_secs_f64() * part;
            self.ctx.send(format!("seekcur {}", seconds as u64));
        }
    }

    /// Do what is due now.
    fn tick(&mut self) {
        let now = Instant::now();
        let due = |at: Option<Instant>| at.is_some_and(|at| at <= now);
        if due(self.keys.deadline) {
            let actions = self.keys.finish(self.scope());
            self.act(actions);
        }
        if due(self.ctx.message.as_ref().map(|message| message.until)) {
            self.ctx.message = None;
        }
        if due(self.ctx.redraw) {
            self.ctx.redraw = None;
        }
        if self.ctx.status.state == State::Play && self.next_status <= now {
            self.refresh_status();
        }
    }

    /// When something is due again.
    fn deadline(&self) -> Option<Instant> {
        let playing = self.ctx.status.state == State::Play;
        let message = self.ctx.message.as_ref().map(|message| message.until);
        let status = playing.then_some(self.next_status);
        [self.keys.deadline, message, self.ctx.redraw, status]
            .into_iter()
            .flatten()
            .min()
    }

    fn render(&mut self, buf: &mut Buffer) {
        let area = buf.area;
        Block::new()
            .style(Style::new().fg(TEXT).bg(BACKGROUND))
            .render(area, buf);
        let [top, tabs, content, bottom] =
            Layout::vertical([Length(1), Length(2), Fill(1), Length(2)]).areas(area);
        self.render_top(buf, top);
        self.render_tabs(buf, tabs);
        self.content = Rect {
            x: content.x + 1.min(content.width),
            width: content.width.saturating_sub(2),
            ..content
        };
        self.tabs[self.tab].render(buf, self.content, &mut self.ctx);
        self.render_bottom(buf, bottom);
        widgets::join_lines(buf);
        for modal in &mut self.modals {
            modal.render(buf, area, &mut self.ctx);
        }
    }

    fn render_top(&self, buf: &mut Buffer, area: Rect) {
        let status = &self.ctx.status;
        let [state, line, _, song, _, other_line, volume] = Layout::horizontal([
            Length(10),
            Length(1),
            Length(1),
            Fill(1),
            Length(1),
            Length(1),
            Length(10),
        ])
        .areas(area);
        buf.set_style(area, Style::new().bg(BAR));
        let text = match status.state {
            State::Play => "PLAYING",
            State::Pause => "PAUSED",
            State::Stop => "STOPPED",
        };
        widgets::draw_centered(buf, state, &Line::styled(text, SOFT));
        for area in [line, other_line] {
            Line::styled("|", LINE).render(area, buf);
        }
        let level = Span::styled(format!("{}%", status.volume), SOFT);
        let level = Line::from_iter([Span::styled("VOL ", DIM), level]);
        widgets::draw_centered(buf, volume, &level);
        let mut title = Line::default();
        if let Some((_, playing)) = self.ctx.song() {
            let name = playing.tag("title");
            let name = name.unwrap_or_else(|| playing.file_name().to_owned());
            title.push_span(Span::styled(name, STRONG));
            for (tag, color) in [("artist", SOFT), ("album", DIM)] {
                if let Some(text) = playing.tag(tag) {
                    title.push_span(Span::styled(" · ", DIM));
                    title.push_span(Span::styled(text, color));
                }
            }
        } else {
            title.push_span(Span::styled("Nothing playing", SOFT));
        }
        widgets::draw_moving_line(buf, song, &title, status.elapsed);
    }

    fn render_tabs(&mut self, buf: &mut Buffer, area: Rect) {
        let width = |name: &str| name.width() as u16 + 2;
        let widths = |tabs: &[&str]| tabs.iter().map(|name| width(name)).sum::<u16>();
        // Leave out the first ones if the current one would not fit.
        let shown = TABS[..=self.tab].iter().enumerate();
        let hidden = shown.take_while(|(index, _)| widths(&TABS[*index..=self.tab]) > area.width);
        let hidden = hidden.count();
        let mut x = area.x + (area.width / 2).saturating_sub(widths(&TABS[hidden..]) / 2);
        self.tab_areas.clear();
        for (index, name) in TABS.iter().enumerate() {
            let width = if index < hidden { 0 } else { width(name) };
            let place = Rect::new(x, area.y, width.min(area.right().saturating_sub(x)), 1);
            let style = if index == self.tab {
                SELECTED
            } else {
                Style::new().fg(DIM)
            };
            widgets::draw_text(buf, place, 0, &format!(" {name} "), style);
            self.tab_areas.push(place);
            x += width;
        }
        widgets::draw_rule(buf, area, 1);
    }

    fn render_bottom(&mut self, buf: &mut Buffer, area: Rect) {
        widgets::draw_rule(buf, area, 0);
        let inner = Rect {
            y: area.bottom() - 1,
            height: 1,
            ..area
        };
        buf.set_style(inner, Style::new().bg(BAR));
        let [_, mode, _, switches, _, line, progress, other_line, songs] = Layout::horizontal([
            Length(1),
            Length(6),
            Length(1),
            Length(6),
            Length(1),
            Length(1),
            Fill(1),
            Length(1),
            Length(15),
        ])
        .areas(inner);
        for area in [line, other_line] {
            Line::styled("|", LINE).render(area, buf);
        }
        let typing = self.top().0.input().is_some();
        let pending = self.keys.pending();
        let text = match pending.as_str() {
            _ if typing => "Insert",
            "" => "Normal",
            pending => pending,
        };
        Line::styled(text, SOFT).centered().render(mode, buf);
        let status = &self.ctx.status;
        let mut line = Line::styled("[", DIM);
        for (name, switch) in [
            ("z", status.repeat),
            ("x", status.random),
            ("c", status.consume),
            ("v", status.single),
        ] {
            let style = match switch {
                Mode::On => STRONG,
                Mode::Oneshot => TEXT.into(),
                Mode::Off => DIM.into(),
            };
            line.push_span(Span::styled(name, style));
        }
        line.push_span(Span::styled("]", DIM));
        line.render(switches, buf);
        let count = self.ctx.queue.len().to_string();
        Line::from_iter([Span::styled(count, SOFT), Span::styled(" tracks", DIM)])
            .centered()
            .render(songs, buf);
        let elapsed = format!(" {} ", widgets::clock(status.elapsed));
        let duration = format!(" {} ", widgets::clock(status.duration));
        let [before, bar, after] = Layout::horizontal([
            Length(elapsed.len() as u16),
            Fill(1),
            Length(duration.len() as u16),
        ])
        .areas(progress);
        Line::styled(elapsed, TEXT).render(before, buf);
        Line::styled(duration, DIM).render(after, buf);
        if let Some(message) = &self.ctx.message {
            let color = if message.level == Level::Info {
                SOFT
            } else {
                WHITE
            };
            let text = widgets::shorten(&message.text, bar.width.into());
            buf.set_style(
                bar,
                Style::new().bg(ratatui::style::Color::from_u32(0x25_2525)),
            );
            widgets::draw_centered(buf, bar, &Line::styled(text, color));
            self.progress = Rect::default();
            return;
        }
        let part = status.elapsed.as_secs_f64() / status.duration.as_secs_f64();
        widgets::draw_progress(buf, bar, part);
        self.progress = bar;
    }
}

fn toggle(name: &str, switch: Mode) -> String {
    format!("{name} {}", u8::from(switch == Mode::Off))
}

fn read_queue(client: &mut Client) -> Result<Vec<Song>> {
    client.songs("playlistinfo")
}

/// Send a command as people type it, such as `volume +5`, and return the reply.
pub fn run_command(socket: &Path, words: &[String]) -> Result<String> {
    let limit = Duration::from_secs(45);
    execute_words(&mut Client::connect(socket, Some(limit))?, words)
}

fn execute_words(client: &mut Client, words: &[String]) -> Result<String> {
    let mut words: Vec<_> = words.iter().map(String::as_str).collect();
    let line = match words.as_mut_slice() {
        ["togglepause"] => "pause".into(),
        ["pause"] => "pause 1".into(),
        ["unpause"] => "pause 0".into(),
        ["prev"] => "previous".into(),
        ["seek", place] => command("seekcur", [place]),
        ["volume"] => "getvol".into(),
        ["volume", value] if !value.starts_with(['+', '-']) => command("setvol", [value]),
        ["repeat" | "random" | "single" | "consume", value] => {
            match *value {
                "on" => *value = "1",
                "off" => *value = "0",
                _ => {}
            }
            command(words[0], &words[1..])
        }
        [name, args @ ..] => command(name, args),
        [] => return Ok(String::new()),
    };
    let reply = client.run(&line)?;
    let lines = reply
        .into_iter()
        .map(|(key, value)| format!("{key}: {value}\n"));
    Ok(lines.collect())
}

fn draw(app: &mut App, terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
    use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
    execute!(std::io::stdout(), BeginSynchronizedUpdate)?;
    terminal.draw(|frame| app.render(frame.buffer_mut()))?;
    execute!(std::io::stdout(), EndSynchronizedUpdate)?;
    Ok(())
}

fn run_until_quit(
    app: &mut App,
    events: &Receiver<Event>,
    terminal: &mut ratatui::DefaultTerminal,
) -> Result<()> {
    while !app.quit {
        app.tick();
        draw(app, terminal)?;
        // A frame can ask for the next one, so this comes after it.
        let wait = app.deadline().map_or(Duration::from_secs(3600), |at| {
            at.saturating_duration_since(Instant::now())
        });
        match events.recv_timeout(wait) {
            Ok(event) => {
                app.handle(event);
                while let Ok(event) = events.try_recv() {
                    app.handle(event);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

pub fn run(socket: &Path, config: &Path) -> Result<()> {
    let settings = UiSettings::read(config)?;
    let (sender, events) = channel();
    let mut app = App::new(socket, settings, &sender);
    if let Some(keybinds) = app.ctx.settings.keybinds.take()
        && let Err(problem) = app.keys.customize(&keybinds)
    {
        app.ctx.warn(problem);
    }
    client::watch(socket.to_owned(), sender.clone());
    let mut terminal = ratatui::try_init()?;
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    let mut out = std::io::stdout();
    execute!(out, EnableMouseCapture)?;
    if enhanced {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
        execute!(out, PushKeyboardEnhancementFlags(flags))?;
    }
    std::thread::spawn(move || {
        while let Ok(event) = event::read() {
            if sender.send(Event::Terminal(event)).is_err() {
                return;
            }
        }
    });
    let result = run_until_quit(&mut app, &events, &mut terminal);
    art::delete_image();
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, DisableMouseCapture);
    ratatui::restore();
    result
}
