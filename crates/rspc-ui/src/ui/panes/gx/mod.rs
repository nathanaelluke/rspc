//! GX: a galaxy of songs you know and songs you have never heard, from which the
//! rspc player adds songs to the queue.
mod form;
mod look;
mod map;

use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::{Frame, layout::Rect};

use self::{
    form::{Action, Form, Row},
    look::{Look, put},
    map::{Map, Scene, View},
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
            gx::{GxRegion, GxSession, GxStars},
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
const STARS: &str = "gx_stars";
/// Columns of the form next to the map.
const FORM: u16 = 36;
/// Too narrow for a map next to the form.
const NARROW: u16 = 78;

/// The daemon keeps this many characters of a box.
const MAX_TEXT: usize = 200;

#[derive(Debug)]
pub struct GxPane {
    session: GxSession,
    map: Map,
    view: View,
    form: Form,
    /// The box that was changed last and its text; a problem with it is told once.
    changed: Option<(&'static str, String)>,
    form_area: Rect,
    /// When the map moves on.
    next: Option<Instant>,
}

/// Whether to wake up after this time. Not if that happens before anyway:
/// everything that draws the map would otherwise start one more timer that
/// never ends.
fn wake(next: &mut Option<Instant>, now: Instant, time: Duration) -> bool {
    let due = now + time;
    let wake = next.is_none_or(|next| next <= now || next > due);
    if wake {
        *next = Some(due);
    }
    wake
}

impl GxPane {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            session: GxSession::default(),
            map: Map::new(),
            view: ctx.config.gx.view,
            form: Form::new(ctx),
            changed: None,
            form_area: Rect::default(),
            next: None,
        }
    }

    pub fn owns_input_buffer(&self, id: BufferId) -> bool {
        self.form.owns(id)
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

    fn send(ctx: &Ctx, action: &'static str, args: &'static [&'static str]) {
        if Self::supported(ctx) {
            ctx.command(move |client| Ok(client.gx(action, args)?));
        }
    }

    /// Tell the player what is in a box if that is news.
    fn set(&mut self, name: &'static str, value: &str, ctx: &Ctx) {
        let value = value.trim().to_owned();
        let known = self.session.inputs.entry(name.to_owned()).or_default();
        if *known != value && Self::supported(ctx) {
            known.clone_from(&value);
            self.changed = Some((name, value.clone()));
            ctx.command(move |client| Ok(client.gx("set", &[name, &value])?));
        }
    }

    fn commit(&mut self, ctx: &Ctx) {
        if let Row::Field(field) = self.form.focused() {
            let (name, value) = (field.name, field.value(ctx));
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

    fn reset(&mut self, ctx: &Ctx) {
        let names: Vec<_> = self.form.fields().map(|field| field.name).collect();
        for name in names {
            self.set(name, "", ctx);
        }
        self.form.fill(ctx, &self.session);
    }

    fn activate(&mut self, ctx: &Ctx) {
        if let Some(buffer) = self.form.buffer() {
            ctx.input.insert_mode(buffer);
            return;
        }
        match self.form.focused() {
            Row::Button(Action::Add) => {
                Self::send(ctx, "add", &[]);
                status_info!("Adding songs to the queue");
            }
            Row::Button(Action::Endless) => {
                Self::send(
                    ctx,
                    "endless",
                    if self.session.endless { &["0"] } else { &["1"] },
                );
            }
            Row::Button(Action::Reset) => self.reset(ctx),
            Row::View => self.view = self.view.step(true),
            Row::Field(_) | Row::Rule => {}
        }
    }

    /// Type what asks for a region, or take it out again.
    fn toggle(&mut self, region: &GxRegion, ctx: &Ctx) {
        if region.input == "sound" {
            self.toggle_genre(&region.text, ctx);
            return;
        }
        let field = self.form.fields().find(|field| field.name == region.input);
        if let Some(name) = field.map(|field| field.name) {
            let asked = map::asked(&self.session, region);
            self.set(name, if asked { "" } else { &region.text }, ctx);
            self.form.fill(ctx, &self.session);
        }
    }

    /// Add this name to the genres, or take it out again.
    fn toggle_genre(&mut self, name: &str, ctx: &Ctx) {
        let genres = self.session.inputs.get("sound").cloned();
        let genres = genres.unwrap_or_default();
        let mut genres: Vec<_> = genres
            .split([',', ';'])
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .collect();
        let count = genres.len();
        genres.retain(|item| !map::has(item, name));
        if genres.len() == count {
            genres.push(name);
        }
        let genres = genres.join(", ");
        self.set("sound", &genres, ctx);
        self.form.fill(ctx, &self.session);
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
            CommonAction::Left | CommonAction::Right => {
                if !matches!(self.form.focused(), Row::View) {
                    return false;
                }
                self.view = self.view.step(matches!(action, CommonAction::Right));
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
        let now = Instant::now();
        let speed = ctx.config.gx.rotation_speed;
        let again = self.map.render(
            map,
            buf,
            &Scene {
                session: &self.session,
                batch: &batch,
                playing,
                // A galaxy that stands still has no reason to be drawn again.
                lively: ctx.status.state == State::Play && speed > 0.0,
                speed,
                view: self.view,
                look: &look,
                now,
            },
        );
        if let Some(time) = again
            && wake(&mut self.next, now, time)
        {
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
                let arrived = self.changed.as_ref().is_some_and(|(name, value)| {
                    let received = session.inputs.get(*name).map_or("", String::as_str);
                    value.chars().take(MAX_TEXT).eq(received.chars())
                });
                self.session = *session;
                self.form.fill(ctx, &self.session);
                if arrived
                    && let Some((name, _)) = self.changed.take()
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
            match action {
                GxActions::Reset => self.reset(ctx),
                GxActions::NextView | GxActions::PreviousView => {
                    self.view = self.view.step(action == GxActions::NextView);
                }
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
                self.leave_box(ctx);
                if self.form.focus_at(event.into()) {
                    if double {
                        self.activate(ctx);
                    }
                } else if !double {
                    let at = event.into();
                    if let Some(region) = self.map.name_at(at).cloned() {
                        self.toggle(&region, ctx);
                    } else if let Some(region) = self.map.region_at(at).map(ToOwned::to_owned) {
                        let view = self.map.view().id();
                        ctx.command(move |client| Ok(client.gx("play", &[view, &region])?));
                    }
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
