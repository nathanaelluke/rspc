//! GX: a galaxy of songs you know and songs you have never heard, and the way
//! that the rspc player takes through it.
mod form;
mod look;
mod map;

use std::time::Instant;

use anyhow::Result;
use ratatui::{Frame, layout::Rect};

use self::{
    form::{Action, Form, Row},
    look::{Look, put},
    map::{Dimension, Map, Scene, View},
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
            gx::{GxSession, GxStars},
        },
        mpd_client::MpdClient,
    },
    shared::{
        events::AppEvent,
        keys::ActionEvent,
        macros::status_warn,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::{
        UiEvent,
        input::{BufferId, InputResultEvent},
    },
};

const SESSION: &str = "gx_session";
const STARS: &str = "gx_stars";
/// Columns of the form next to the map.
const FORM: u16 = 32;
/// Too narrow for a map next to the form.
const NARROW: u16 = 74;

#[derive(Debug)]
pub struct GxPane {
    session: GxSession,
    map: Map,
    form: Form,
    /// The box that was changed last; a problem with it is told once.
    changed: Option<&'static str>,
    view: View,
    form_area: Rect,
}

impl GxPane {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            session: GxSession::default(),
            map: Map::new(),
            form: Form::new(ctx),
            changed: None,
            view: View::default(),
            form_area: Rect::default(),
        }
    }

    pub fn owns_input_buffer(&self, id: BufferId) -> bool {
        self.form.fields().any(|field| field.buffer == id)
    }

    fn supported(ctx: &Ctx) -> bool {
        ctx.supported_commands.contains("rspc_gx")
    }

    fn refresh(&self, ctx: &Ctx) {
        if Self::supported(ctx) {
            ctx.query()
                .id(SESSION)
                .replace_id(SESSION)
                .target(PaneType::Gx)
                .query(|client| Ok(MpdQueryResult::Any(Box::new(client.gx_session()?))));
        }
    }

    fn send(ctx: &Ctx, action: &'static str) {
        if Self::supported(ctx) {
            ctx.command(move |client| Ok(client.gx(action, &[])?));
        }
    }

    /// Tell the player what is in a box if that is news.
    fn set(&mut self, name: &'static str, value: &str, ctx: &Ctx) {
        let value = value.trim().to_owned();
        let known = self.session.inputs.entry(name.to_owned()).or_default();
        if *known != value && Self::supported(ctx) {
            known.clone_from(&value);
            self.changed = Some(name);
            ctx.command(move |client| Ok(client.gx("set", &[name, &value])?));
        }
    }

    fn commit(&mut self, ctx: &Ctx) {
        if let Row::Field(field) = self.form.focused() {
            let (name, value) = (field.name, ctx.input.value(field.buffer));
            self.set(name, &value, ctx);
        }
    }

    /// End typing because the user went somewhere else.
    fn leave_box(&mut self, ctx: &Ctx) {
        if ctx.input.is_insert_mode() {
            ctx.input.normal_mode();
            self.commit(ctx);
        }
    }

    fn activate(&mut self, ctx: &Ctx) {
        match self.form.focused() {
            Row::Field(field) => ctx.input.insert_mode(field.buffer),
            Row::View => self.compare(true),
            Row::Button(Action::Toggle) => {
                Self::send(ctx, if self.session.on { "stop" } else { "start" });
            }
            Row::Button(Action::Next) if self.session.on => Self::send(ctx, "next"),
            Row::Button(Action::Next) => status_warn!("Start GX to get a batch"),
            Row::Button(Action::Reset) => {
                let names: Vec<_> = self.form.fields().map(|field| field.name).collect();
                for name in names {
                    self.set(name, "", ctx);
                }
                self.form.fill(ctx, &self.session);
            }
            Row::Rule => {}
        }
    }

    /// Compare the next thing on the map, or the one before.
    fn compare(&mut self, forward: bool) {
        let step = if forward {
            Dimension::next
        } else {
            Dimension::previous
        };
        self.view.across = step(self.view.compared());
        if self.view.compared() != self.view.across || self.view.is_line() {
            self.view.across = step(self.view.across);
        }
    }

    fn change_view(&mut self, action: GxActions) {
        match action {
            GxActions::NextMap => self.view.style = self.view.style.next(),
            GxActions::PreviousMap => self.view.style = self.view.style.previous(),
            GxActions::NextDimension => self.compare(true),
            GxActions::NextUpDimension if self.view.has_up() => {
                self.view.up = self.view.up.next();
                if self.view.is_line() {
                    self.view.up = self.view.up.next();
                }
            }
            GxActions::NextUpDimension => {}
        }
        // The map before may have compared only one thing.
        if self.view.is_line() {
            self.view.up = Dimension::Sound;
        }
    }

    /// Add the name of a region to the genres, or take it out again.
    fn toggle_region(&mut self, name: &str, ctx: &Ctx) {
        let sounds = self
            .session
            .inputs
            .get("sound")
            .cloned()
            .unwrap_or_default();
        let mut sounds: Vec<_> = sounds
            .split([',', ';'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        let count = sounds.len();
        sounds.retain(|item| !map::has(item, name));
        if sounds.len() == count {
            sounds.push(name.to_owned());
        }
        self.set("sound", &sounds.join(", "), ctx);
        self.form.fill(ctx, &self.session);
        self.form.focus("sound");
    }

    fn act(&mut self, action: &CommonAction, ctx: &Ctx) -> bool {
        match action {
            CommonAction::Down => self.form.step(true, ctx.config.wrap_navigation),
            CommonAction::Up => self.form.step(false, ctx.config.wrap_navigation),
            CommonAction::Top => self.form.first(),
            CommonAction::Bottom => self.form.last(),
            CommonAction::Confirm => self.activate(ctx),
            CommonAction::FocusInput => {
                if matches!(self.form.focused(), Row::Field(_)) {
                    self.activate(ctx);
                }
            }
            CommonAction::Left => self.compare(false),
            CommonAction::Right => self.compare(true),
            CommonAction::Delete => {
                if let Row::Field(field) = self.form.focused() {
                    ctx.input.clear_buffer(field.buffer);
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
        let look = Look::new(&ctx.config.theme);
        let buf = frame.buffer_mut();
        if !Self::supported(ctx) {
            let text = "GX needs the rspc player. This is another MPD server.";
            let text = format!("{text:^0$}", usize::from(area.width));
            put(buf, area, area.height / 2, &text, look.dim);
            return Ok(());
        }
        let mut map = Rect::default();
        self.form_area = area;
        if area.width >= NARROW {
            self.form_area.width = FORM;
            for y in area.top()..area.bottom() {
                buf.set_string(area.x + FORM + 1, y, "│", look.line);
            }
            map = Rect {
                x: area.x + FORM + 3,
                width: area.width - FORM - 3,
                ..area
            };
        }
        self.form
            .render(self.form_area, buf, ctx, &self.session, self.view, &look);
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
        let again = self.map.render(
            map,
            buf,
            &Scene {
                session: &self.session,
                batch: &batch,
                playing,
                lively: ctx.status.state == State::Play,
                view: self.view,
                look: &look,
                now: Instant::now(),
            },
        );
        if let Some(time) = again {
            ctx.scheduler.schedule(time, |(events, _)| {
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
        self.leave_box(ctx);
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            // A hidden map is brought up to date when it is shown.
            UiEvent::Gx if is_visible => self.refresh(ctx),
            UiEvent::Reconnected => {
                // Another player counts its maps from the start.
                self.map.version = None;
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
        let MpdQueryResult::Any(data) = data else {
            return Ok(());
        };
        match id {
            SESSION => {
                let Ok(session) = data.downcast::<GxSession>() else {
                    return Ok(());
                };
                // An answer from before the change says nothing about it.
                let arrived = self
                    .changed
                    .is_some_and(|name| session.inputs.get(name) == self.session.inputs.get(name));
                self.session = *session;
                self.form.fill(ctx, &self.session);
                if arrived
                    && let Some(name) = self.changed.take()
                    && let Some(problem) = self.session.problems.get(name)
                {
                    status_warn!("{problem}");
                }
                if self.session.ready && self.map.version != Some(self.session.version) {
                    ctx.query()
                        .id(STARS)
                        .replace_id(STARS)
                        .target(PaneType::Gx)
                        .query(|client| Ok(MpdQueryResult::Any(Box::new(client.gx_stars()?))));
                }
            }
            STARS => {
                let Ok(stars) = data.downcast::<GxStars>() else {
                    return Ok(());
                };
                self.map.load(*stars);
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
            self.change_view(action);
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
                self.leave_box(ctx);
                if self.form.focus_at(event.into()) {
                    if double {
                        self.activate(ctx);
                    }
                } else if !double
                    && let Some(name) = self.map.name_at(event.into()).map(ToOwned::to_owned)
                {
                    self.toggle_region(&name, ctx);
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                if self.form_area.contains(event.into()) =>
            {
                self.leave_box(ctx);
                let down = matches!(event.kind, MouseEventKind::ScrollDown);
                self.form.step(down, false);
            }
            _ => return Ok(()),
        }
        ctx.render()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
