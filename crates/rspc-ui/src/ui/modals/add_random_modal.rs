use anyhow::Result;
use enum_map::{Enum, EnumMap};
use ratatui::{
    Frame,
    layout::Rect,
    macros::constraint,
    prelude::{Constraint, Layout},
    style::Style,
    symbols::border,
    widgets::{Block, Borders, Clear},
};

use super::{BUTTON_GROUP_SYMBOLS, Modal};
use crate::{
    WorkRequest,
    config::{
        cli::{AddRandom, Command},
        keys::CommonAction,
    },
    ctx::Ctx,
    shared::{
        id::{self, Id},
        keys::ActionEvent,
        macros::status_error,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::{
        input::{BufferId, InputResultEvent},
        widgets::{
            button::{Button, ButtonGroup, ButtonGroupState},
            input::Input,
        },
    },
};

#[derive(Debug)]
pub struct AddRandomModal<'a> {
    id: Id,
    button_group_state: ButtonGroupState,
    button_group: ButtonGroup<'a>,
    active_input: InputType,
    input_areas: EnumMap<InputType, Rect>,
    selected_tag: AddRandom,
    count_buffer_id: BufferId,
}

#[derive(Debug, Clone, Copy, Enum)]
enum InputType {
    Tag,
    Count,
    Buttons,
}

impl AddRandom {
    fn next(self) -> Self {
        match self {
            AddRandom::Song => AddRandom::Artist,
            AddRandom::Artist => AddRandom::Album,
            AddRandom::Album => AddRandom::AlbumArtist,
            AddRandom::AlbumArtist => AddRandom::Genre,
            AddRandom::Genre => AddRandom::Song,
        }
    }
}

impl AddRandomModal<'_> {
    pub fn new(ctx: &Ctx) -> Self {
        let mut button_group_state = ButtonGroupState::default();
        let buttons = vec![
            Button::default().label("Add"),
            Button::default().label("Cancel"),
        ];
        button_group_state.set_button_count(buttons.len());

        let button_group = ButtonGroup::default()
            .buttons(buttons)
            .inactive_style(ctx.config.as_text_style())
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_set(BUTTON_GROUP_SYMBOLS)
                    .border_style(ctx.config.as_border_style()),
            );

        let buffer_id = BufferId::new();
        ctx.input.create_buffer(buffer_id, "5");
        Self {
            id: id::new(),
            button_group_state,
            button_group,
            active_input: InputType::Tag,
            input_areas: EnumMap::default(),
            selected_tag: AddRandom::Song,
            count_buffer_id: buffer_id,
        }
    }

    fn confirm(&mut self, ctx: &Ctx) -> Result<()> {
        let count = ctx.input.value(self.count_buffer_id);
        let Ok(count) = count.trim().parse() else {
            status_error!("Not a valid count: '{count}'");
            return Ok(());
        };
        ctx.work_sender
            .send(WorkRequest::Command(Command::AddRandom {
                tag: self.selected_tag,
                count,
            }))?;
        self.destroy(ctx)
    }

    fn destroy(&mut self, ctx: &Ctx) -> Result<()> {
        ctx.input.destroy_buffer(self.count_buffer_id);
        self.hide(ctx)
    }
}

impl Modal for AddRandomModal<'_> {
    fn id(&self) -> Id {
        self.id
    }

    fn owns_input_buffer(&self, id: BufferId) -> bool {
        id == self.count_buffer_id
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let block = Block::default()
            .borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
            .padding(ratatui::widgets::Padding::horizontal(1))
            .border_set(border::PLAIN)
            .border_style(ctx.config.as_border_style())
            .title_alignment(ratatui::prelude::Alignment::Center);

        let popup_area = frame.area().centered(constraint!(==50), constraint!(==6));
        frame.render_widget(Clear, popup_area);
        if let Some(bg_color) = ctx.config.theme.modal_background_color {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg_color)),
                popup_area,
            );
        }

        let [body_area, buttons_area] =
            Layout::vertical([Constraint::Length(3), Constraint::Max(3)]).areas(popup_area);

        let [tag_area, count_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)])
                .areas(block.inner(body_area));

        let combobox = Input::new_static()
            .ctx(ctx)
            .label("Tag:   ")
            .text(self.selected_tag.into())
            .focused(false)
            .borderless(true)
            .unfocused_style(ctx.config.as_border_style());

        let combobox = if matches!(self.active_input, InputType::Tag) {
            combobox
                .label_style(ctx.config.theme.current_item_style)
                .input_style(ctx.config.theme.current_item_style)
                .call()
        } else {
            combobox.label_style(ctx.config.as_text_style()).call()
        };

        let count = Input::builder()
            .ctx(ctx)
            .buffer_id(self.count_buffer_id)
            .label("Count: ")
            .focused(
                matches!(self.active_input, InputType::Count)
                    && ctx.input.is_active(self.count_buffer_id),
            )
            .focused_style(ctx.config.theme.highlight_border_style)
            .borderless(true)
            .unfocused_style(ctx.config.as_border_style());

        let count = if matches!(self.active_input, InputType::Count) {
            count
                .label_style(ctx.config.theme.current_item_style)
                .input_style(ctx.config.theme.current_item_style)
                .build()
        } else {
            count.label_style(ctx.config.as_text_style()).build()
        };

        self.button_group.set_active_style(match self.active_input {
            InputType::Buttons => ctx.config.theme.current_item_style,
            _ => Style::default().reversed(),
        });

        self.input_areas[InputType::Tag] = tag_area;
        self.input_areas[InputType::Count] = count_area;
        self.input_areas[InputType::Buttons] = buttons_area;

        frame.render_widget(combobox, tag_area);
        frame.render_widget(count, count_area);
        frame.render_widget(block, body_area);
        frame.render_stateful_widget(
            &mut self.button_group,
            buttons_area,
            &mut self.button_group_state,
        );
        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        if matches!(kind, InputResultEvent::Confirm) {
            self.confirm(ctx)?;
        }
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        let Some(action) = key.claim_common() else {
            return Ok(());
        };
        match self.active_input {
            InputType::Tag => match action {
                CommonAction::Down => {
                    self.active_input = InputType::Count;
                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.active_input = InputType::Buttons;
                    self.button_group_state.last();
                    ctx.render()?;
                }
                CommonAction::FocusInput | CommonAction::Confirm => {
                    self.selected_tag = self.selected_tag.next();
                    ctx.render()?;
                }
                CommonAction::Close => {
                    self.destroy(ctx)?;
                }
                _ => {}
            },
            InputType::Count => match action {
                CommonAction::Down => {
                    self.active_input = InputType::Buttons;
                    self.button_group_state.first();
                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.active_input = InputType::Tag;
                    ctx.render()?;
                }
                CommonAction::FocusInput | CommonAction::Confirm => {
                    ctx.input.insert_mode(self.count_buffer_id);
                    ctx.render()?;
                }
                CommonAction::Close => {
                    self.destroy(ctx)?;
                }
                _ => {}
            },
            InputType::Buttons => {
                let state = &mut self.button_group_state;
                match action {
                    CommonAction::Down => {
                        if state.selected == state.button_count() - 1 {
                            self.active_input = InputType::Tag;
                        } else {
                            self.button_group_state.next();
                        }

                        ctx.render()?;
                    }
                    CommonAction::Up => {
                        if state.selected == 0 {
                            self.active_input = InputType::Count;
                        } else {
                            self.button_group_state.prev();
                        }

                        ctx.render()?;
                    }
                    CommonAction::Close => {
                        self.destroy(ctx)?;
                    }
                    CommonAction::Confirm => {
                        if state.selected == 0 {
                            self.confirm(ctx)?;
                        } else {
                            self.destroy(ctx)?;
                        }
                    }
                    _ => {}
                }
            }
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        match event.kind {
            MouseEventKind::LeftClick
                if self.input_areas[InputType::Tag].contains(event.into()) =>
            {
                if ctx.input.is_active(self.count_buffer_id) {
                    ctx.input.normal_mode();
                }
                self.active_input = InputType::Tag;
                ctx.render()?;
            }
            MouseEventKind::DoubleClick | MouseEventKind::RightClick
                if self.input_areas[InputType::Tag].contains(event.into()) =>
            {
                self.active_input = InputType::Tag;
                if ctx.input.is_active(self.count_buffer_id) {
                    ctx.input.normal_mode();
                }
                self.selected_tag = self.selected_tag.next();
                ctx.render()?;
            }
            MouseEventKind::LeftClick
                if self.input_areas[InputType::Count].contains(event.into()) =>
            {
                self.active_input = InputType::Count;
                ctx.render()?;
            }
            MouseEventKind::DoubleClick
                if self.input_areas[InputType::Count].contains(event.into()) =>
            {
                ctx.input.insert_mode(self.count_buffer_id);
                ctx.render()?;
            }
            MouseEventKind::LeftClick => {
                if let Some(idx) = self.button_group.get_button_idx_at(event.into()) {
                    self.button_group_state.select(idx);
                    self.active_input = InputType::Buttons;
                    if ctx.input.is_active(self.count_buffer_id) {
                        ctx.input.normal_mode();
                    }
                    ctx.render()?;
                }
            }
            MouseEventKind::DoubleClick => {
                match self.button_group.get_button_idx_at(event.into()) {
                    Some(0) => {
                        self.confirm(ctx)?;
                    }
                    Some(_) => {
                        self.destroy(ctx)?;
                    }
                    None => {}
                }
            }
            MouseEventKind::MiddleClick => {}
            MouseEventKind::RightClick => {}
            MouseEventKind::ScrollUp => {
                if self.button_group.get_button_idx_at(event.into()).is_some() {
                    self.active_input = InputType::Buttons;
                    self.button_group_state.prev();
                } else {
                    match self.active_input {
                        InputType::Tag => {
                            self.active_input = InputType::Buttons;
                            self.button_group_state.last();
                        }
                        InputType::Count => {
                            self.active_input = InputType::Tag;
                        }
                        InputType::Buttons
                            if self.button_group_state.selected
                                == self.button_group_state.button_count() - 1 =>
                        {
                            self.button_group_state.prev();
                        }
                        InputType::Buttons => {
                            self.active_input = InputType::Count;
                        }
                    }
                }
                ctx.render()?;
            }
            MouseEventKind::ScrollDown => {
                if self.button_group.get_button_idx_at(event.into()).is_some() {
                    self.active_input = InputType::Buttons;
                    self.button_group_state.next();
                } else {
                    match self.active_input {
                        InputType::Tag => {
                            self.active_input = InputType::Count;
                        }
                        InputType::Count => {
                            self.active_input = InputType::Buttons;
                            self.button_group_state.first();
                        }
                        InputType::Buttons if self.button_group_state.selected == 0 => {
                            self.button_group_state.next();
                        }
                        InputType::Buttons => {
                            self.active_input = InputType::Tag;
                        }
                    }
                }
                ctx.render()?;
            }
            MouseEventKind::Drag { .. } => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn an_invalid_count_keeps_the_modal_and_its_text(ctx: Ctx) {
        let mut modal = AddRandomModal::new(&ctx);
        ctx.input.set_buffer("5x".into(), modal.count_buffer_id);

        modal
            .confirm(&ctx)
            .expect("an invalid count is not a failure");

        assert_eq!(ctx.input.value(modal.count_buffer_id), "5x");
    }
}
