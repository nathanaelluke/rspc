use std::borrow::Cow;

use anyhow::Result;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    macros::constraint,
    style::Style,
    symbols,
    text::Text,
    widgets::{Block, Borders, Clear, Padding},
};

use super::UiEvent;
use crate::{
    MpdQueryResult,
    ctx::Ctx,
    shared::{id::Id, keys::ActionEvent, mouse_event::MouseEvent},
    ui::{
        input::{BufferId, InputResultEvent},
        widgets::button::{ButtonGroup, ButtonGroupState},
    },
};

pub mod add_random_modal;
pub mod catalog;
pub mod confirm_modal;
pub mod decoders;
pub mod downloads;
pub mod info_list_modal;
pub mod info_modal;
pub mod input_modal;
pub mod keybinds;
pub mod menu;
pub mod outputs;
pub mod select_modal;

fn terminal_columns_per_row() -> f64 {
    crossterm::terminal::window_size()
        .ok()
        .filter(|size| size.width > 0 && size.height > 0 && size.columns > 0 && size.rows > 0)
        .map_or(2.0, |size| {
            (f64::from(size.height) / f64::from(size.rows))
                / (f64::from(size.width) / f64::from(size.columns))
        })
}

fn limit_modal_width(area: Rect, ratio: Option<f64>) -> Rect {
    let Some(ratio) = ratio else {
        return area;
    };
    let width = ((f64::from(area.height) * ratio * terminal_columns_per_row()) as u16)
        .max(1)
        .min(area.width);
    Rect {
        x: area.x + (area.width - width) / 2,
        width,
        ..area
    }
}

pub(crate) trait Modal: std::fmt::Debug {
    fn id(&self) -> Id;

    fn owns_input_buffer(&self, _id: BufferId) -> bool {
        false
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()>;

    fn handle_insert_mode(&mut self, _kind: InputResultEvent, _ctx: &mut Ctx) -> Result<()> {
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()>;

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()>;

    fn on_query_finished(
        &mut self,
        _id: &'static str,
        _data: &mut MpdQueryResult,
        _ctx: &Ctx,
    ) -> Result<()> {
        Ok(())
    }

    fn on_event(&mut self, _event: &mut UiEvent, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }

    fn replacement_id(&self) -> Option<&Cow<'static, str>> {
        None
    }

    fn hide(&mut self, ctx: &Ctx) -> Result<()> {
        ctx.app_event_sender
            .send(crate::AppEvent::UiEvent(crate::ui::UiAppEvent::PopModal(
                self.id(),
            )))?;
        Ok(())
    }
}

const BUTTON_GROUP_SYMBOLS: symbols::border::Set = symbols::border::Set {
    top_right: symbols::line::NORMAL.vertical_left,
    top_left: symbols::line::NORMAL.vertical_right,
    ..symbols::border::PLAIN
};

/// Draws wrapped text above a row of buttons in the middle of the screen.
/// The box is `min_height` rows high, or more if the text needs it.
fn render_message_box(
    frame: &mut Frame,
    ctx: &Ctx,
    title: &str,
    message: &[impl AsRef<str>],
    (width, min_height): (u16, u16),
    buttons: &mut ButtonGroup<'_>,
    buttons_state: &mut ButtonGroupState,
) {
    let text: Text = message
        .iter()
        .flat_map(|message| message.as_ref().lines())
        .flat_map(|line| textwrap::wrap(line, usize::from(width).saturating_sub(4)))
        .collect();

    let height = (text.height() as u16).saturating_add(4).max(min_height);
    let popup_area = frame
        .area()
        .centered(constraint!(==width), constraint!(==height));
    frame.render_widget(Clear, popup_area);
    if let Some(bg_color) = ctx.config.theme.modal_background_color {
        frame
            .buffer_mut()
            .set_style(popup_area, Style::default().bg(bg_color));
    }

    let block = Block::default()
        .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
        .padding(Padding::horizontal(1))
        .border_set(symbols::border::PLAIN)
        .border_style(ctx.config.as_border_style())
        .title(title);
    let [content_area, buttons_area] =
        Layout::vertical([Constraint::Min(2), Constraint::Length(3)]).areas(popup_area);
    let text_area = block.inner(content_area);
    frame.render_widget(block, content_area);
    frame.render_widget(text.style(ctx.config.as_text_style()), text_area);
    frame.render_stateful_widget(buttons, buttons_area, buttons_state);
}
