use std::borrow::Cow;

use anyhow::Result;
use bon::bon;
use ratatui::{
    Frame,
    widgets::{Block, Borders},
};

use super::{BUTTON_GROUP_SYMBOLS, Modal, render_message_box};
use crate::{
    config::{Size, keys::CommonAction},
    ctx::Ctx,
    shared::{
        id::{self, Id},
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::widgets::button::{Button, ButtonGroup, ButtonGroupState},
};

#[derive(Debug)]
pub struct InfoModal<'a> {
    id: Id,
    message: Vec<String>,
    button_group_state: ButtonGroupState,
    button_group: ButtonGroup<'a>,
    replacement_id: Option<Cow<'static, str>>,
    size: Option<Size>,
    percent_width: u16,
    title: Option<Cow<'a, str>>,
}

#[bon]
impl<'a> InfoModal<'a> {
    #[builder]
    pub fn new(
        ctx: &Ctx,
        size: Option<Size>,
        percent_width: Option<u16>,
        message: Vec<String>,
        replacement_id: Option<impl Into<Cow<'static, str>>>,
        title: Option<impl Into<Cow<'a, str>>>,
    ) -> Self {
        let mut button_group_state = ButtonGroupState::default();
        let buttons = vec![Button::default().label("Ok")];
        button_group_state.set_button_count(buttons.len());
        let button_group = ButtonGroup::default()
            .active_style(ctx.config.theme.current_item_style)
            .inactive_style(ctx.config.as_text_style())
            .buttons(buttons)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_set(BUTTON_GROUP_SYMBOLS)
                    .border_style(ctx.config.as_border_style()),
            );

        Self {
            id: id::new(),
            message,
            button_group_state,
            button_group,
            size,
            title: title.map(|v| v.into()),
            replacement_id: replacement_id.map(|i| i.into()),
            percent_width: percent_width.unwrap_or(50),
        }
    }
}

impl Modal for InfoModal<'_> {
    fn id(&self) -> Id {
        self.id
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let width = match (frame.area().width, self.size) {
            (fw, Some(Size { width, .. })) => width.min(fw),
            (fw, None) if fw > 80 => (u32::from(fw) * u32::from(self.percent_width) / 100) as u16,
            (fw, None) => fw,
        };

        render_message_box(
            frame,
            ctx,
            self.title.as_deref().unwrap_or_default(),
            &self.message,
            (width, self.size.map_or(0, |size| size.height)),
            &mut self.button_group,
            &mut self.button_group_state,
        );
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(CommonAction::Close | CommonAction::Confirm) = key.claim_common() {
            self.hide(ctx)?;
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        match event.kind {
            MouseEventKind::LeftClick | MouseEventKind::DoubleClick => {
                if let Some(idx) = self.button_group.get_button_idx_at(event.into()) {
                    self.button_group_state.select(idx);
                    self.hide(ctx)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn replacement_id(&self) -> Option<&Cow<'static, str>> {
        self.replacement_id.as_ref()
    }
}
