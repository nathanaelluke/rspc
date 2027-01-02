//! The GX tab: a map of known and new songs, and a form that tells the player which
//! of them to add to the queue.
mod map;

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};
use std::{collections::HashMap, time::Instant};

use self::map::{Map, Scene};
use super::{
    Change, Click, Ctx, View,
    client::{Client, Pending, State, command},
    form::{Form, Kind, Row},
    input::{TextInput, Typed},
    keys::Action,
    undo::History,
    widgets::draw_column_line,
};
use crate::gx::{self, Inputs, MAX_SONGS, Region, Session, View as MapView};

/// Columns of the form next to the map.
const FORM_WIDTH: u16 = 36;
/// The tab only shows the form if it is narrower than this.
const MIN_WIDTH_WITH_MAP: u16 = 78;
pub struct Gx {
    session: Session,
    map: Map,
    view: MapView,
    form: Form,
    /// Texts that the player has not confirmed, so older replies do not revert them.
    unconfirmed: HashMap<&'static str, String>,
    /// Endless setting that the player has not confirmed yet.
    unconfirmed_endless: Option<bool>,
    history: History<Choices>,
    form_area: Rect,
    visible: bool,
    /// The last pick before the user asked for more, until they are in the queue.
    adding_after: Option<u32>,
    new_session: Option<Pending<Session>>,
    new_map: Option<Pending<gx::Map>>,
}

/// What the user can undo: the view, the text boxes and endless mode.
type Choices = (MapView, Inputs, bool);

/// The names between commas. Quoted names can contain commas.
fn vibe_terms(text: &str) -> impl Iterator<Item = &str> {
    let mut quoted = false;
    text.split(move |ch| {
        if matches!(ch, '"' | '“' | '”') {
            quoted = !quoted;
        }
        !quoted && matches!(ch, ',' | ';')
    })
    .map(str::trim)
    .filter(|term| !term.is_empty())
}

/// The text with its first number raised or lowered, if there is one.
fn with_other_number(text: &str, up: bool, by: u64) -> Option<String> {
    let start = text.find(|ch: char| ch.is_ascii_digit())?;
    let (before, rest) = text.split_at(start);
    let end = rest.find(|ch: char| !ch.is_ascii_digit());
    let (number, after) = rest.split_at(end.unwrap_or(rest.len()));
    let number: u64 = number.parse().ok()?;
    let number = if up {
        number.saturating_add(by)
    } else {
        number.saturating_sub(by)
    };
    Some(format!("{before}{number}{after}"))
}

impl Gx {
    pub fn new(ctx: &Ctx) -> Self {
        let songs = format!("<{}>", ctx.settings.gx.songs.clamp(1, MAX_SONGS));
        let view = ctx.settings.gx.view;
        let mut form = Form::new(vec![
            Row::choice("view", "Map", view.name()),
            Row::rule(),
            Row::field("sound", "Vibe", "<Any>"),
            Row::field("released", "Released", "<Any>"),
            Row::field("plays", "Song plays", "<Any>"),
            Row::field("listeners", "Artist listeners", "<Any>"),
            Row::field("heard", "Song heard", "<50%>"),
            Row::field("known", "Artist heard", "<75%>"),
            Row::rule(),
            Row::field("songs", "Songs", &songs),
            Row::choice("endless", "Endless", "Off"),
            Row::button("add", "Add to queue"),
        ]);
        form.focused = 2;
        Self {
            session: Session::default(),
            map: Map::new(view),
            view,
            form,
            unconfirmed: HashMap::new(),
            unconfirmed_endless: None,
            history: History::new((view, Inputs::default(), false)),
            form_area: Rect::default(),
            visible: false,
            adding_after: None,
            new_session: None,
            new_map: None,
        }
    }

    fn refresh(&mut self, ctx: &Ctx) {
        let read = |client: &mut Client| client.json("rspc_gx");
        self.new_session = Some(ctx.slow.request(Some("gx"), read));
    }

    fn change_view(&mut self, view: MapView) {
        self.view = view;
        if let Some(row) = self.form.row("view") {
            row.value = view.name().into();
        }
    }

    /// Show the texts of the session, except in the box that is being edited.
    fn update_form(&mut self) {
        for (name, input) in self.form.fields().filter(|(_, input)| !input.typing) {
            let value = self.session.inputs.get(name);
            if input.text() != value {
                input.set(value);
            }
        }
        for row in &mut self.form.rows {
            row.problem = self.session.problems.contains_key(row.id);
        }
        if let Some(row) = self.form.row("endless") {
            row.value = if self.session.endless { "On" } else { "Off" }.into();
        }
    }

    /// Send the text of a box to the player if it has changed.
    fn set(&mut self, name: &'static str, value: &str, ctx: &mut Ctx) {
        let before = self.session.inputs.get(name).to_owned();
        self.session.inputs.set(name, value);
        let value = self.session.inputs.get(name);
        if value != before {
            self.unconfirmed.insert(name, value.to_owned());
            ctx.send(command("rspc_gx_set", [name, value]));
        }
    }

    fn commit(&mut self, ctx: &mut Ctx) {
        let row = self.form.focused();
        if let Kind::Field(input) = &row.kind {
            let (name, value) = (row.id, input.text().to_owned());
            self.set(name, &value, ctx);
        }
    }

    fn choices(&self) -> Choices {
        let session = &self.session;
        (self.view, session.inputs.clone(), session.endless)
    }

    fn set_endless(&mut self, on: bool, ctx: &mut Ctx) {
        if on != self.session.endless {
            self.session.endless = on;
            self.unconfirmed_endless = Some(on);
            ctx.send(format!("rspc_gx_endless {}", u8::from(on)));
        }
    }

    fn step(&mut self, back: bool, times: usize, ctx: &mut Ctx) {
        let mut target = None;
        for _ in 0..times.clamp(1, 100) {
            match self.history.step(back) {
                Some(state) => target = Some(state),
                None => break,
            }
        }
        let Some((view, inputs, endless)) = target else {
            ctx.info(if back {
                "Nothing to undo"
            } else {
                "Nothing to redo"
            });
            return;
        };
        self.change_view(view);
        let names: Vec<_> = self.form.fields().map(|(name, _)| name).collect();
        for name in names {
            self.set(name, inputs.get(name), ctx);
        }
        self.set_endless(endless, ctx);
        self.update_form();
    }

    fn stop_typing(&mut self, ctx: &mut Ctx) {
        if self.form.stop_typing() {
            self.commit(ctx);
        }
    }

    /// Raise or lower the first number in the focused box.
    fn change_number(&mut self, up: bool, ctx: &mut Ctx) -> bool {
        let by = ctx.times() as u64;
        let row = self.form.focused();
        let Kind::Field(input) = &mut row.kind else {
            return false;
        };
        let text = if input.text().is_empty() {
            row.value.trim_matches(['<', '>'])
        } else {
            input.text()
        };
        let Some(text) = with_other_number(text, up, by) else {
            return false;
        };
        input.set(&text);
        self.commit(ctx);
        true
    }

    fn reset(&mut self, ctx: &mut Ctx) {
        // The number of songs says nothing about which ones.
        let names = self.form.fields().map(|(name, _)| name);
        let names: Vec<_> = names.filter(|name| *name != "songs").collect();
        for name in names {
            self.set(name, "", ctx);
        }
        self.update_form();
    }

    fn activate(&mut self, ctx: &mut Ctx) {
        if self.form.edit() {
            return;
        }
        match self.form.focused().id {
            "add" => {
                self.adding_after = Some(self.last_pick());
                ctx.send("rspc_gx_add");
                ctx.info("Adding songs to the queue");
            }
            "endless" => {
                if !self.session.endless {
                    ctx.info("GX adds songs whenever the queue is about to end");
                }
                self.set_endless(!self.session.endless, ctx);
                self.update_form();
            }
            _ => self.change_view(self.view.next()),
        }
    }

    /// Select a region with the text boxes, or deselect it.
    fn toggle(&mut self, region: &Region, ctx: &mut Ctx) {
        let name = self
            .form
            .fields()
            .map(|(name, _)| name)
            .find(|name| *name == region.input);
        let Some(name) = name else { return };
        let text = if name == "sound" {
            let text = self.session.inputs.get(name);
            let mut genres: Vec<_> = vibe_terms(text).collect();
            let count = genres.len();
            genres.retain(|genre| !genre.eq_ignore_ascii_case(&region.text));
            if genres.len() == count {
                genres.push(&region.text);
            }
            genres.join(", ")
        } else if map::is_selected(&self.session, region) {
            String::new()
        } else {
            region.text.clone()
        };
        self.set(name, &text, ctx);
        self.update_form();
    }

    fn last_pick(&self) -> u32 {
        let picks = self.session.picks.iter();
        picks.map(|pick| pick.id).max().unwrap_or(0)
    }

    /// Say that the songs are there, because the queue is on another tab.
    fn report_added(&mut self, ctx: &mut Ctx) {
        let Some(before) = self.adding_after else {
            return;
        };
        let picks = self.session.picks.iter();
        match picks.filter(|pick| pick.id > before).count() {
            0 => return,
            1 => ctx.info("Added 1 song to the end of the queue"),
            count => ctx.info(format!("Added {count} songs to the end of the queue")),
        }
        // The rest may come with the results of a search.
        self.adding_after = self.session.busy.then(|| self.last_pick());
    }

    fn receive(&mut self, mut session: Session, ctx: &mut Ctx) {
        let mut confirmed = Vec::new();
        self.unconfirmed.retain(|&name, expected| {
            let received = session.inputs.get(name);
            if expected == received {
                confirmed.push(name);
                false
            } else {
                session.inputs.set(name, expected);
                true
            }
        });
        if let Some(expected) = self.unconfirmed_endless {
            if session.endless == expected {
                self.unconfirmed_endless = None;
            } else {
                session.endless = expected;
            }
        }
        // Changes of the user are recorded with the frame after them.
        self.history.record(self.choices());
        self.session = session;
        self.history.follow(self.choices());
        self.report_added(ctx);
        self.update_form();
        for name in confirmed {
            if let Some(problem) = self.session.problems.get(name) {
                ctx.warn(problem);
            }
        }
        if self.session.ready && self.map.version != Some(self.session.version) {
            let request = |client: &mut Client| client.json("rspc_gx_stars");
            self.new_map = Some(ctx.slow.request(Some("map"), request));
        }
    }
}

impl View for Gx {
    fn render(&mut self, buf: &mut Buffer, area: Rect, ctx: &mut Ctx) {
        self.history.record(self.choices());
        let mut map = Rect::default();
        self.form_area = area;
        if area.width >= MIN_WIDTH_WITH_MAP {
            self.form_area.width = FORM_WIDTH;
            draw_column_line(buf, area.x + FORM_WIDTH + 1, area);
            map = Rect {
                x: area.x + FORM_WIDTH + 3,
                width: area.width - FORM_WIDTH - 3,
                ..area
            };
        }
        self.form.render(buf, self.form_area);
        let playing = ctx.status.song;
        let picks = &self.session.picks;
        let batch = picks.iter().find(|pick| Some(pick.id) == playing);
        let batch = picks
            .iter()
            .filter(|pick| batch.is_some_and(|other| other.batch == pick.batch));
        let speed = ctx.settings.gx.rotation_speed;
        let scene = Scene {
            session: &self.session,
            batch: &batch.collect::<Vec<_>>(),
            playing,
            rotating: ctx.status.state == State::Play && speed > 0.0,
            speed,
            view: self.view,
            now: Instant::now(),
        };
        if let Some(interval) = self.map.render(map, buf, &scene) {
            ctx.redraw_in(interval);
        }
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        match Pending::take(&mut self.new_map) {
            Some(Ok(map)) => self.map.load(map),
            Some(Err(error)) => ctx.warn(format!("{error:#}")),
            None => {}
        }
        match Pending::take(&mut self.new_session) {
            Some(Ok(session)) => self.receive(session, ctx),
            Some(Err(error)) => ctx.warn(format!("{error:#}")),
            None => {}
        }
    }

    fn changed(&mut self, change: Change<'_>, ctx: &mut Ctx) {
        match change {
            Change::Shown => self.visible = true,
            Change::Hidden => {
                self.visible = false;
                self.stop_typing(ctx);
            }
            Change::Connected => {
                // The version numbers of another player process start again.
                self.map.version = None;
                self.unconfirmed.clear();
                self.unconfirmed_endless = None;
            }
            Change::Gx => {}
            _ => return,
        }
        // A hidden tab is refreshed when it is shown.
        if self.visible {
            self.refresh(ctx);
        }
    }

    fn input(&mut self) -> Option<&mut TextInput> {
        self.form.input()
    }

    fn typed(&mut self, typed: Typed, ctx: &mut Ctx) {
        if matches!(typed, Typed::Confirm | Typed::Cancel) {
            self.commit(ctx);
        }
    }

    fn action(&mut self, action: Action, ctx: &mut Ctx) -> bool {
        // Several keys can come before the next frame.
        self.history.record(self.choices());
        let on_view = self.form.focused == 0;
        match action {
            Action::GxReset => self.reset(ctx),
            Action::Undo | Action::Redo => {
                self.step(action == Action::Undo, ctx.times(), ctx);
            }
            Action::Increase | Action::Decrease => {
                let up = action == Action::Increase;
                return self.change_number(up, ctx);
            }
            Action::GxNextView => self.change_view(self.view.next()),
            Action::GxPreviousView => self.change_view(self.view.previous()),
            Action::Right if on_view => self.change_view(self.view.next()),
            Action::Left if on_view => self.change_view(self.view.previous()),
            Action::Confirm => self.activate(ctx),
            Action::FocusInput => _ = self.form.edit(),
            Action::Delete | Action::Cut => {
                if let Kind::Field(input) = &mut self.form.focused().kind {
                    input.set("");
                    self.commit(ctx);
                }
            }
            _ => return self.form.navigate(action, ctx.times()),
        }
        true
    }

    fn mouse(&mut self, at: Position, click: Click, ctx: &mut Ctx) {
        match click {
            Click::Left | Click::Double => {
                self.stop_typing(ctx);
                if self.form.focus_at(at) {
                    if click == Click::Double {
                        self.activate(ctx);
                    }
                } else if click == Click::Double {
                } else if let Some(region) = self.map.label_at(at).cloned() {
                    self.toggle(&region, ctx);
                } else if let Some(version) = self.map.version {
                    let stars = self.map.stars_at(at);
                    if !stars.is_empty() {
                        let numbers = stars.iter().map(ToString::to_string);
                        let numbers = std::iter::once(version.to_string()).chain(numbers);
                        ctx.send(command("rspc_gx_play", numbers));
                    }
                }
            }
            Click::Scroll(down) if self.form_area.contains(at) => {
                self.stop_typing(ctx);
                self.form.scroll(down);
            }
            _ => {}
        }
    }
}
