//! The GX tab: a map of known and new songs, and a form that tells the rspc player
//! which of them to add to the queue.
mod form;
mod map;
mod styles;

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use anyhow::Result;
use ratatui::{Frame, layout::Rect};

use self::{
    form::{Action, Form, Row},
    map::{Map, Scene, View},
    styles::{GxStyles, draw_text},
};
use super::Pane;
use crate::{
    MpdQueryResult,
    config::{
        keys::{CommonAction, GxActions},
        tabs::PaneType,
    },
    ctx::Ctx,
    mpd::{
        commands::{
            State,
            gx::{GxRegion, GxSession},
        },
        mpd_client::MpdClient,
    },
    shared::{
        events::AppEvent,
        keys::ActionEvent,
        macros::{status_info, status_warn},
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::{
        UiEvent,
        input::{BufferId, InputResultEvent},
    },
};

const SESSION: &str = "gx_session";
const MAP: &str = "gx_map";
/// Columns of the form next to the map.
const FORM_WIDTH: u16 = 36;
/// The tab only shows the form if it is narrower than this.
const MIN_WIDTH_WITH_MAP: u16 = 78;

/// The daemon shortens the text of a box to this many characters.
const MAX_TEXT: usize = 200;

#[derive(Debug)]
pub struct GxPane {
    session: GxSession,
    map: Map,
    view: View,
    form: Form,
    /// Boxes with edits still in flight so stale session replies do not revert them.
    pending: HashMap<&'static str, String>,
    form_area: Rect,
    /// When the next frame of the map is due.
    next_frame: Option<Instant>,
}

/// Whether a timer for the next frame is needed. Every redraw asks for one, also
/// those after a key press, so without this check more and more would run.
fn needs_timer(next_frame: &mut Option<Instant>, now: Instant, interval: Duration) -> bool {
    let due = now + interval;
    let needed = next_frame.is_none_or(|next| next <= now || next > due);
    if needed {
        *next_frame = Some(due);
    }
    needed
}

/// Keep literal names (including their quotes) intact, as in the daemon's Vibe parser.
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

impl GxPane {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            session: GxSession::default(),
            map: Map::new(ctx.config.gx.view),
            view: ctx.config.gx.view,
            form: Form::new(ctx),
            pending: HashMap::new(),
            form_area: Rect::default(),
            next_frame: None,
        }
    }

    pub fn owns_input_buffer(&self, id: BufferId) -> bool {
        self.form.owns(id)
    }

    fn supported(ctx: &Ctx) -> bool {
        ctx.supports_gx()
    }

    fn refresh(&self, ctx: &Ctx) {
        if Self::supported(ctx) {
            ctx.query()
                .id(SESSION)
                .replace_id(SESSION)
                .target(PaneType::Gx)
                .query(|client| Ok(MpdQueryResult::GxSession(client.gx_session()?)));
        }
    }

    /// Send the text of a box to the player if it has changed.
    fn set(&mut self, name: &'static str, value: &str, ctx: &Ctx) {
        let value = value.trim().to_owned();
        let known = self.session.inputs.entry(name.to_owned()).or_default();
        if *known != value && Self::supported(ctx) {
            known.clone_from(&value);
            self.pending.insert(name, value.clone());
            ctx.command(move |client| Ok(client.gx_set(name, &value)?));
        }
    }

    fn commit(&mut self, ctx: &Ctx) {
        if let Row::Field(field) = self.form.focused() {
            let (name, value) = (field.name, field.value(ctx));
            self.set(name, &value, ctx);
        }
    }

    /// Stop typing, because the user clicked somewhere else or left the tab.
    fn stop_typing(&mut self, ctx: &Ctx) {
        if ctx.input.is_insert_mode() {
            ctx.input.normal_mode();
            self.commit(ctx);
        }
    }

    fn reset(&mut self, ctx: &Ctx) {
        let names: Vec<_> = self.form.fields().map(|field| field.name).collect();
        let mut cleared = Vec::new();
        for name in names {
            let known = self.session.inputs.entry(name.to_owned()).or_default();
            if !known.is_empty() {
                known.clear();
                self.pending.insert(name, String::new());
                cleared.push(name);
            }
        }
        if !cleared.is_empty() && Self::supported(ctx) {
            ctx.command(move |client| {
                for name in cleared {
                    client.gx_set(name, "")?;
                }
                Ok(())
            });
        }
        self.form.update(ctx, &self.session);
    }

    fn activate(&mut self, ctx: &Ctx) {
        if let Some(buffer) = self.form.buffer() {
            ctx.input.insert_mode(buffer);
            return;
        }
        match self.form.focused() {
            Row::Button(Action::Add) => {
                if Self::supported(ctx) {
                    ctx.command(|client| Ok(client.gx_add()?));
                }
                status_info!("Adding songs to the queue");
            }
            Row::Button(Action::Endless) => {
                if Self::supported(ctx) {
                    let enabled = !self.session.endless;
                    ctx.command(move |client| Ok(client.gx_set_endless(enabled)?));
                }
            }
            Row::Button(Action::Reset) => self.reset(ctx),
            Row::View => self.view = self.view.next(),
            Row::Field(_) | Row::Rule => {}
        }
    }

    /// Select a region with the text boxes, or deselect it.
    fn toggle(&mut self, region: &GxRegion, ctx: &Ctx) {
        if region.input == "sound" {
            self.toggle_genre(&region.text, ctx);
            return;
        }
        let field = self.form.fields().find(|field| field.name == region.input);
        if let Some(name) = field.map(|field| field.name) {
            let selected = map::is_selected(&self.session, region);
            self.set(name, if selected { "" } else { &region.text }, ctx);
            self.form.update(ctx, &self.session);
        }
    }

    /// Add a genre to the Vibe box, or remove it.
    fn toggle_genre(&mut self, name: &str, ctx: &Ctx) {
        let text = self.session.inputs.get("sound").map_or("", String::as_str);
        let mut genres: Vec<_> = vibe_terms(text).collect();
        let count = genres.len();
        genres.retain(|item| !item.eq_ignore_ascii_case(name));
        if genres.len() == count {
            genres.push(name);
        }
        let genres = genres.join(", ");
        self.set("sound", &genres, ctx);
        self.form.update(ctx, &self.session);
    }

    fn act(&mut self, action: &CommonAction, ctx: &Ctx) -> bool {
        match action {
            CommonAction::Down => self.form.move_focus(true, ctx.config.wrap_navigation),
            CommonAction::Up => self.form.move_focus(false, ctx.config.wrap_navigation),
            CommonAction::Top => self.form.first(),
            CommonAction::Bottom => self.form.last(),
            CommonAction::Confirm => self.activate(ctx),
            CommonAction::FocusInput => {
                if matches!(self.form.focused(), Row::Field(_)) {
                    self.activate(ctx);
                }
            }
            CommonAction::Left | CommonAction::Right => {
                if !matches!(self.form.focused(), Row::View) {
                    return false;
                }
                self.view = if matches!(action, CommonAction::Right) {
                    self.view.next()
                } else {
                    self.view.previous()
                };
            }
            CommonAction::Delete => {
                if let Some(buffer) = self.form.buffer() {
                    ctx.input.clear_buffer(buffer);
                    self.commit(ctx);
                }
            }
            _ => return false,
        }
        true
    }
}

impl Pane for GxPane {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        let styles = GxStyles::new(&ctx.config.theme);
        let buf = frame.buffer_mut();
        if !Self::supported(ctx) {
            let text = "GX needs the rspc player. This is another MPD server.";
            let text = format!("{text:^0$}", usize::from(area.width));
            draw_text(buf, area, area.height / 2, &text, styles.dim);
            return Ok(());
        }
        let mut map = Rect::default();
        self.form_area = area;
        if area.width >= MIN_WIDTH_WITH_MAP {
            self.form_area.width = FORM_WIDTH;
            for y in area.top()..area.bottom() {
                buf.set_string(area.x + FORM_WIDTH + 1, y, "│", styles.line);
            }
            map = Rect {
                x: area.x + FORM_WIDTH + 3,
                width: area.width - FORM_WIDTH - 3,
                ..area
            };
        }
        self.form
            .render(self.form_area, buf, ctx, &self.session, self.view, &styles);
        let playing = ctx.find_current_song_in_queue().map(|(_, song)| song.id);
        let picks = &self.session.picks;
        let batch = picks
            .iter()
            .find(|pick| Some(pick.id) == playing)
            .map(|pick| pick.batch);
        let batch: Vec<_> = picks
            .iter()
            .filter(|pick| Some(pick.batch) == batch)
            .collect();
        let now = Instant::now();
        let speed = ctx.config.gx.rotation_speed;
        let next_frame = self.map.render(
            map,
            buf,
            &Scene {
                session: &self.session,
                batch: &batch,
                playing,
                rotating: ctx.status.state == State::Play && speed > 0.0,
                speed,
                view: self.view,
                styles: &styles,
                now,
            },
        );
        if let Some(interval) = next_frame
            && needs_timer(&mut self.next_frame, now, interval)
        {
            ctx.scheduler.schedule(interval, |(events, _)| {
                events.send(AppEvent::RequestRender)?;
                Ok(())
            });
        }
        Ok(())
    }

    fn before_show(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx);
        Ok(())
    }

    fn on_hide(&mut self, ctx: &Ctx) -> Result<()> {
        self.stop_typing(ctx);
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            // A hidden tab is refreshed when it is shown.
            UiEvent::Gx if is_visible => self.refresh(ctx),
            UiEvent::Reconnected => {
                // The version numbers of another player process start again.
                self.map.version = None;
                self.pending.clear();
                if is_visible {
                    self.refresh(ctx);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn on_query_finished(
        &mut self,
        id: &'static str,
        data: MpdQueryResult,
        _is_visible: bool,
        ctx: &Ctx,
    ) -> Result<()> {
        match (id, data) {
            (SESSION, MpdQueryResult::GxSession(mut session)) => {
                // Keep locally submitted edits until a reply confirms them.
                let mut arrived = Vec::new();
                self.pending.retain(|&name, expected| {
                    let received = session.inputs.get(name).map_or("", String::as_str);
                    if expected.chars().take(MAX_TEXT).eq(received.chars()) {
                        arrived.push(name);
                        false
                    } else {
                        session.inputs.insert(name.to_owned(), expected.clone());
                        true
                    }
                });
                self.session = session;
                self.form.update(ctx, &self.session);
                for name in arrived {
                    if let Some(problem) = self.session.problems.get(name) {
                        status_warn!("{problem}");
                    }
                }
                if self.session.ready && self.map.version != Some(self.session.version) {
                    ctx.query()
                        .id(MAP)
                        .replace_id(MAP)
                        .target(PaneType::Gx)
                        .query(|client| Ok(MpdQueryResult::GxMap(client.gx_map()?)));
                }
            }
            (MAP, MpdQueryResult::GxMap(map)) => {
                self.map.load(map);
            }
            _ => return Ok(()),
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        if matches!(kind, InputResultEvent::Confirm | InputResultEvent::Cancel) {
            self.commit(ctx);
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if Self::supported(ctx)
            && let Some(action) = event.claim_gx().copied()
        {
            match action {
                GxActions::Reset => self.reset(ctx),
                GxActions::NextView => self.view = self.view.next(),
                GxActions::PreviousView => self.view = self.view.previous(),
            }
            ctx.render()?;
            return Ok(());
        }
        let Some(action) = event.claim_common().cloned() else {
            return Ok(());
        };
        let done = Self::supported(ctx) && self.act(&action, ctx);
        if done {
            ctx.render()?;
        } else {
            event.abandon();
        }
        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        if !Self::supported(ctx) {
            return Ok(());
        }
        match event.kind {
            MouseEventKind::LeftClick | MouseEventKind::DoubleClick => {
                let double = matches!(event.kind, MouseEventKind::DoubleClick);
                self.stop_typing(ctx);
                if self.form.focus_at(event.into()) {
                    if double {
                        self.activate(ctx);
                    }
                } else if !double {
                    let at = event.into();
                    if let Some(region) = self.map.label_at(at).cloned() {
                        self.toggle(&region, ctx);
                    } else if let Some(region) = self.map.region_at(at).map(ToOwned::to_owned) {
                        let view = self.map.view().id();
                        ctx.command(move |client| Ok(client.gx_play(view, &region)?));
                    }
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                if self.form_area.contains(event.into()) =>
            {
                self.stop_typing(ctx);
                let down = matches!(event.kind, MouseEventKind::ScrollDown);
                self.form.move_focus(down, false);
            }
            _ => return Ok(()),
        }
        ctx.render()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
