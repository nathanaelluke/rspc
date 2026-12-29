//! The GX tab: a map of known and new songs, and a form that tells the player which
//! of them to add to the queue.
mod map;

use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
};
use serde::Deserialize;
use std::{collections::HashMap, time::Instant};

use self::map::{GxMap, Map, Scene, View as MapView};
use super::{
    Change, Click, Ctx, View,
    client::{Client, Pending, State, command},
    form::{Form, Kind, Row},
    input::{TextInput, Typed},
    keys::Action,
    widgets::draw_column_line,
};

/// Columns of the form next to the map.
const FORM_WIDTH: u16 = 36;
/// The tab only shows the form if it is narrower than this.
const MIN_WIDTH_WITH_MAP: u16 = 78;
/// The player shortens the text of a box to this many characters.
const MAX_TEXT: usize = 200;
/// The player adds at most this many songs at once.
const MAX_SONGS: usize = 500;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GxSession {
    /// Songs are added whenever the queue is about to end.
    endless: bool,
    /// There is a map to load.
    ready: bool,
    /// The map or new songs are being prepared.
    busy: bool,
    problem: Option<String>,
    /// The text boxes by name.
    inputs: HashMap<String, String>,
    /// Why the text in a box cannot be used.
    problems: HashMap<String, String>,
    /// Changes whenever the map has to be loaded again.
    version: u64,
    picks: Vec<GxPick>,
}

/// A song that GX put into the queue.
#[derive(Debug, Deserialize)]
struct GxPick {
    /// The queue ID.
    id: u32,
    batch: u32,
    /// Index into the stars of the same map version.
    star: Option<usize>,
}

/// Songs that belong together.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct GxRegion {
    name: String,
    /// The box that selects these songs, and the text to type into it.
    input: String,
    text: String,
}

pub struct Gx {
    session: GxSession,
    map: Map,
    view: MapView,
    form: Form,
    /// Texts that the player has not confirmed, so older replies do not revert them.
    unconfirmed: HashMap<&'static str, String>,
    form_area: Rect,
    visible: bool,
    new_session: Option<Pending<GxSession>>,
    new_map: Option<Pending<GxMap>>,
}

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
            Row::rule(),
            Row::field("heard", "Song heard", "<Half>"),
            Row::field("known", "Artist heard", "<Most>"),
            Row::rule(),
            Row::field("songs", "Songs", &songs),
            Row::button("add", "Add to queue"),
            Row::rule(),
            Row::choice("endless", "Endless", "Off"),
            Row::button("reset", "Reset"),
        ]);
        form.focused = 2;
        Self {
            session: GxSession::default(),
            map: Map::new(view),
            view,
            form,
            unconfirmed: HashMap::new(),
            form_area: Rect::default(),
            visible: false,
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
            let value = self.session.inputs.get(name).map_or("", String::as_str);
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
        let value = value.trim();
        let known = self.session.inputs.entry(name.to_owned()).or_default();
        if known != value {
            value.clone_into(known);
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

    fn stop_typing(&mut self, ctx: &mut Ctx) {
        if self.form.stop_typing() {
            self.commit(ctx);
        }
    }

    fn reset(&mut self, ctx: &mut Ctx) {
        let names: Vec<_> = self.form.fields().map(|(name, _)| name).collect();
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
                ctx.send("rspc_gx_add");
                ctx.info("Adding songs to the queue");
            }
            "endless" => {
                ctx.send(format!(
                    "rspc_gx_endless {}",
                    u8::from(!self.session.endless)
                ));
            }
            "reset" => self.reset(ctx),
            _ => self.change_view(self.view.next()),
        }
    }

    /// Select a region with the text boxes, or deselect it.
    fn toggle(&mut self, region: &GxRegion, ctx: &mut Ctx) {
        let name = self
            .form
            .fields()
            .map(|(name, _)| name)
            .find(|name| *name == region.input);
        let Some(name) = name else { return };
        let text = if name == "sound" {
            let text = self.session.inputs.get(name).map_or("", String::as_str);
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

    fn receive(&mut self, mut session: GxSession, ctx: &mut Ctx) {
        let mut confirmed = Vec::new();
        self.unconfirmed.retain(|&name, expected| {
            let received = session.inputs.get(name).map_or("", String::as_str);
            if expected.chars().take(MAX_TEXT).eq(received.chars()) {
                confirmed.push(name);
                false
            } else {
                session.inputs.insert(name.to_owned(), expected.clone());
                true
            }
        });
        self.session = session;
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
        let on_view = self.form.focused == 0;
        match action {
            Action::GxReset => self.reset(ctx),
            Action::GxNextView => self.change_view(self.view.next()),
            Action::GxPreviousView => self.change_view(self.view.previous()),
            Action::Right if on_view => self.change_view(self.view.next()),
            Action::Left if on_view => self.change_view(self.view.previous()),
            Action::Confirm => self.activate(ctx),
            Action::FocusInput => _ = self.form.edit(),
            Action::Delete => {
                if let Kind::Field(input) = &mut self.form.focused().kind {
                    input.set("");
                    self.commit(ctx);
                }
            }
            _ => return self.form.navigate(action),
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
                } else if let Some(region) = self.map.region_at(at) {
                    ctx.send(command("rspc_gx_play", [self.map.view().id(), region]));
                }
            }
            Click::ScrollDown | Click::ScrollUp if self.form_area.contains(at) => {
                self.stop_typing(ctx);
                let down = click == Click::ScrollDown;
                self.form
                    .navigate(if down { Action::Down } else { Action::Up });
            }
            _ => {}
        }
    }
}
