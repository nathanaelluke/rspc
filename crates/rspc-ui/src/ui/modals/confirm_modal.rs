use std::borrow::Cow;

use anyhow::Result;
use bon::bon;
use ratatui::{
    Frame,
    widgets::{Block, Borders},
};

use super::{BUTTON_GROUP_SYMBOLS, Modal, render_message_box};
use crate::{
    config::keys::{CommonAction, GlobalAction},
    ctx::Ctx,
    shared::{
        id::{self, Id},
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::widgets::button::{Button, ButtonGroup, ButtonGroupState},
};

pub struct ConfirmModal<'a> {
    id: Id,
    message: Vec<Cow<'a, str>>,
    button_group_state: ButtonGroupState,
    button_group: ButtonGroup<'a>,
    size: Option<(u16, u16)>,
    /// What each button does. `None` only closes the modal.
    callbacks: Vec<Option<Callback<'a>>>,
}

impl std::fmt::Debug for ConfirmModal<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ConfirmModal(message = {:?}, button_group = {:?}, button_group_state = {:?})",
            self.message, self.button_group, self.button_group_state,
        )
    }
}

type Callback<'a> = Box<dyn FnOnce(&Ctx) -> Result<()> + Send + Sync + 'a>;

pub enum Action<'a> {
    Single {
        confirm_label: Option<&'a str>,
        cancel_label: Option<&'a str>,
        on_confirm: Callback<'a>,
    },
    CustomButtons {
        buttons: Vec<(&'a str, Callback<'a>)>,
    },
}

#[bon]
impl<'a> ConfirmModal<'a> {
    #[builder]
    pub fn new(
        ctx: &Ctx,
        size: Option<(u16, u16)>,
        message: Vec<impl Into<Cow<'a, str>>>,
        action: Action<'a>,
    ) -> Self {
        let (labels, callbacks): (Vec<_>, Vec<_>) = match action {
            Action::Single {
                confirm_label,
                cancel_label,
                on_confirm,
            } => vec![
                (confirm_label.unwrap_or("Confirm"), Some(on_confirm)),
                (cancel_label.unwrap_or("Cancel"), None),
            ],
            Action::CustomButtons { buttons } => buttons
                .into_iter()
                .map(|(label, callback)| (label, Some(callback)))
                .collect(),
        }
        .into_iter()
        .unzip();

        let mut button_group_state = ButtonGroupState::default();
        button_group_state.set_button_count(labels.len());
        let button_group = ButtonGroup::default()
            .active_style(ctx.config.theme.current_item_style)
            .inactive_style(ctx.config.as_text_style())
            .buttons(
                labels
                    .into_iter()
                    .map(|label| Button::default().label(label))
                    .collect(),
            )
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_set(BUTTON_GROUP_SYMBOLS)
                    .border_style(ctx.config.as_border_style()),
            );

        Self {
            id: id::new(),
            message: message.into_iter().map(|line| line.into()).collect(),
            button_group_state,
            button_group,
            callbacks,
            size,
        }
    }
}

impl ConfirmModal<'_> {
    fn press(&mut self, button: usize, ctx: &Ctx) -> Result<()> {
        if let Some(callback) = self.callbacks.get_mut(button).and_then(Option::take) {
            callback(ctx)?;
        }
        self.hide(ctx)
    }
}

impl Modal for ConfirmModal<'_> {
    fn id(&self) -> Id {
        self.id
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let width = match (frame.area().width, self.size) {
            (fw, Some((width, _))) => width.min(fw),
            (fw, None) if fw > 120 => fw / 2,
            (fw, None) => fw,
        };

        render_message_box(
            frame,
            ctx,
            "",
            &self.message,
            (width, self.size.map_or(0, |(_, height)| height)),
            &mut self.button_group,
            &mut self.button_group_state,
        );
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = key.claim_common() {
            match action {
                CommonAction::Right => {
                    self.button_group_state.next();
                    ctx.render()?;
                }
                CommonAction::Left => {
                    self.button_group_state.prev();
                    ctx.render()?;
                }
                CommonAction::Close => {
                    self.hide(ctx)?;
                }
                CommonAction::Confirm => {
                    self.press(self.button_group_state.selected, ctx)?;
                }
                _ => {}
            }
        } else if let Some(action) = key.claim_global() {
            match action {
                GlobalAction::NextTab => {
                    self.button_group_state.next();
                    ctx.render()?;
                }
                GlobalAction::PreviousTab => {
                    self.button_group_state.prev();
                    ctx.render()?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        match event.kind {
            MouseEventKind::LeftClick => {
                if let Some(idx) = self.button_group.get_button_idx_at(event.into()) {
                    self.button_group_state.select(idx);
                    ctx.render()?;
                }
            }
            MouseEventKind::DoubleClick => {
                match self.button_group.get_button_idx_at(event.into()) {
                    Some(idx) => self.press(idx, ctx)?,
                    None => self.hide(ctx)?,
                }
            }
            MouseEventKind::MiddleClick => {}
            MouseEventKind::RightClick => {}
            MouseEventKind::ScrollUp => {
                if self.button_group.get_button_idx_at(event.into()).is_some() {
                    self.button_group_state.prev();
                    ctx.render()?;
                }
            }
            MouseEventKind::ScrollDown => {
                if self.button_group.get_button_idx_at(event.into()).is_some() {
                    self.button_group_state.next();
                    ctx.render()?;
                }
            }
            MouseEventKind::Drag {
                drag_start_position: _,
            } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use ratatui::{Terminal, backend::TestBackend, layout::Position};
    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn only_a_pressed_button_runs_and_only_once(mut ctx: Ctx) {
        let pressed = Arc::new(AtomicUsize::new(0));
        let counter = pressed.clone();
        let mut modal = ConfirmModal::builder()
            .ctx(&ctx)
            .message(vec!["Really?"])
            .action(Action::CustomButtons {
                buttons: vec![(
                    "Yes",
                    Box::new(move |_| {
                        counter.fetch_add(1, Ordering::Relaxed);
                        Ok(())
                    }),
                )],
            })
            .build();
        Terminal::new(TestBackend::new(40, 5))
            .expect("terminal")
            .draw(|frame| modal.render(frame, &mut ctx).expect("render"))
            .expect("draw");
        let mut double_click = |Position { x, y }| {
            let kind = MouseEventKind::DoubleClick;
            modal
                .handle_mouse_event(MouseEvent { x, y, kind }, &mut ctx)
                .expect("double click");
            pressed.load(Ordering::Relaxed)
        };

        assert_eq!(double_click(Position::new(3, 1)), 0);
        assert_eq!(double_click(Position::new(3, 3)), 1);
        assert_eq!(double_click(Position::new(3, 3)), 1);
    }

    #[rstest]
    fn wrapped_confirmation_text_is_not_hidden_by_the_buttons(mut ctx: Ctx) {
        let mut modal = ConfirmModal::builder()
            .ctx(&ctx)
            .message(vec![
                "Are you sure you want to clear the queue?",
                "This action cannot be undone.",
            ])
            .size((45, 6))
            .action(Action::CustomButtons {
                buttons: Vec::new(),
            })
            .build();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("confirmation"))
            .expect("render");
        let buffer = terminal.backend().buffer();
        let text = (0..20)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("This action cannot be undone."), "{text}");
    }
}
