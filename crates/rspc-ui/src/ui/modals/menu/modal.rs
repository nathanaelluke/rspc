use std::borrow::Cow;

use anyhow::Result;
use itertools::Itertools;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    macros::constraint,
    style::Style,
    symbols::border,
    widgets::{Block, Borders, Clear},
};
use unicode_width::UnicodeWidthStr;

use super::{
    SectionType, input_section::InputSection, list_section::ListSection,
    multi_action_section::MultiActionSection,
};
use crate::{
    MpdQueryResult,
    config::keys::CommonAction,
    ctx::Ctx,
    shared::{
        id::{self, Id},
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    ui::{
        FILTER_PREFIX,
        input::{BufferId, InputResultEvent},
        modals::{Modal, menu::select_section::SelectSection},
    },
};

#[derive(Debug)]
pub struct MenuModal<'a> {
    sections: Vec<SectionType<'a>>,
    sections_labels: Vec<Vec<String>>,
    current_section_idx: usize,
    areas: Vec<Rect>,
    width: u16,
    id: Id,
    filter: Option<String>,
    filter_buffer_id: BufferId,
    displayed: bool,
}

impl Modal for MenuModal<'_> {
    fn id(&self) -> Id {
        self.id
    }

    fn owns_input_buffer(&self, id: BufferId) -> bool {
        id == self.filter_buffer_id
            || self.sections.iter().any(
                |section| matches!(section, SectionType::Input(input) if input.buffer_id == id),
            )
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let mut changed = false;
        for (index, section) in self.sections.iter_mut().enumerate() {
            if let SectionType::Menu(section) = section {
                changed |= super::library::start_loading(section, ctx, self.id, index);
            }
        }
        if changed {
            self.refresh_labels();
        }
        // Resolve membership before the first frame so the popup opens at its
        // final size instead of shifting rows from a loading placeholder.
        if self.waiting_for_library() {
            return Ok(());
        }
        self.displayed = true;
        let needed_height = self
            .sections
            .iter()
            .map(|section| section.preferred_height())
            .fold(self.sections.len() as u16 + 1, u16::saturating_add);

        let popup_area = frame
            .area()
            .centered(constraint!(==self.width), constraint!(==needed_height));
        frame.render_widget(Clear, popup_area);
        if let Some(bg_color) = ctx.config.theme.modal_background_color {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg_color)),
                popup_area,
            );
        }

        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_set(border::PLAIN)
            .border_style(ctx.config.as_border_style())
            .title_alignment(ratatui::prelude::Alignment::Center);
        if let Some(filter) = self.filter.as_ref() {
            block = block.title(format!(" {FILTER_PREFIX}: {filter} "));
        }

        let content_area = block.inner(popup_area).inner(ratatui::layout::Margin {
            horizontal: 1,
            vertical: 0,
        });

        let areas = Layout::vertical(Itertools::intersperse(
            self.sections
                .iter()
                .map(|s| Constraint::Length(s.preferred_height())),
            Constraint::Length(1),
        ))
        .split(content_area);

        let filter = self.filter.as_deref().map(str::to_lowercase);
        for (section_idx, area) in areas.iter().step_by(2).enumerate() {
            self.sections[section_idx].render(*area, frame.buffer_mut(), filter.as_deref(), ctx);
            self.areas[section_idx] = *area;
        }
        for separator in areas.iter().skip(1).step_by(2) {
            let block = Block::default()
                .borders(Borders::BOTTOM)
                .border_set(border::PLAIN)
                .border_style(ctx.config.as_border_style());
            frame.render_widget(block, *separator);
        }

        frame.render_widget(block, popup_area);

        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        if ctx.input.is_active(self.filter_buffer_id)
            && let Some(filter) = &mut self.filter
        {
            match kind {
                InputResultEvent::Push => {
                    *filter = ctx.input.value(self.filter_buffer_id);
                    self.first_result(ctx);
                }
                InputResultEvent::Pop => {
                    *filter = ctx.input.value(self.filter_buffer_id);
                }
                InputResultEvent::Confirm => {
                    ctx.input.clear_buffer(self.filter_buffer_id);
                }
                InputResultEvent::Cancel => {
                    self.filter = None;
                    ctx.input.clear_buffer(self.filter_buffer_id);
                }
                InputResultEvent::NoChange => {}
            }
        } else {
            if self.waiting_for_library() {
                return Ok(());
            }
            match kind {
                InputResultEvent::Push | InputResultEvent::Pop | InputResultEvent::NoChange => {}
                InputResultEvent::Confirm => {
                    if self.sections[self.current_section_idx].confirm(ctx)? {
                        self.destroy(ctx)?;
                    }
                }
                InputResultEvent::Cancel => {
                    self.sections[self.current_section_idx].unfocus(ctx);
                }
            }
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = key.claim_common() {
            if self.waiting_for_library()
                && !matches!(action, CommonAction::Close | CommonAction::EnterSearch)
            {
                return Ok(());
            }
            match action {
                CommonAction::EnterSearch => {
                    ctx.input.insert_mode(self.filter_buffer_id);
                    self.filter = Some(String::new());
                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.prev();
                    ctx.render()?;
                }
                CommonAction::Down => {
                    self.next();
                    ctx.render()?;
                }
                CommonAction::Right => {
                    self.sections[self.current_section_idx].right();
                    ctx.render()?;
                }
                CommonAction::Left => {
                    self.sections[self.current_section_idx].left();
                    ctx.render()?;
                }
                CommonAction::Top => {
                    let Some(index) = self.sections.iter().position(|section| section.len() > 0)
                    else {
                        return Ok(());
                    };
                    if self.current_section_idx != index {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = index;
                    self.sections[index].select(0);
                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    let Some(sect_idx) =
                        self.sections.iter().rposition(|section| section.len() > 0)
                    else {
                        return Ok(());
                    };
                    let last_sect_item_idx = self.sections[sect_idx].len() - 1;

                    if self.current_section_idx != sect_idx {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = sect_idx;
                    self.sections[sect_idx].select(last_sect_item_idx);
                    ctx.render()?;
                }
                CommonAction::Close => {
                    self.destroy(ctx)?;
                }
                CommonAction::Confirm => {
                    if self.sections[self.current_section_idx].confirm(ctx)? {
                        self.destroy(ctx)?;
                    }
                }
                CommonAction::NextResult => {
                    self.next_result(ctx);
                    ctx.render()?;
                }
                CommonAction::PreviousResult => {
                    self.prev_result(ctx);
                    ctx.render()?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        if self.waiting_for_library() {
            return Ok(());
        }
        match event.kind {
            MouseEventKind::LeftClick => {
                if let Some(idx) = self.section_idx_at_position(event.into()) {
                    if idx != self.current_section_idx {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = idx;
                    self.sections[idx].left_click(event.into(), ctx);
                    ctx.render()?;
                }
            }
            MouseEventKind::DoubleClick => {
                if let Some(idx) = self.section_idx_at_position(event.into()) {
                    let close = self.sections[idx].double_click(event.into(), ctx)?;
                    if close {
                        self.destroy(ctx)?;
                    } else {
                        ctx.render()?;
                    }
                }
            }
            MouseEventKind::MiddleClick => {}
            MouseEventKind::RightClick => {}
            MouseEventKind::ScrollUp => {
                self.prev();
                ctx.render()?;
            }
            MouseEventKind::ScrollDown => {
                self.next();
                ctx.render()?;
            }
            MouseEventKind::Drag {
                drag_start_position: _,
            } => {}
        }
        Ok(())
    }
    fn on_query_finished(
        &mut self,
        id: &'static str,
        data: &mut MpdQueryResult,
        ctx: &Ctx,
    ) -> Result<()> {
        if id != super::library::QUERY_ID {
            return Ok(());
        }
        let MpdQueryResult::Any(data) = data else {
            return Ok(());
        };
        let Some(data) = data.downcast_mut::<super::library::LibraryData>() else {
            return Ok(());
        };
        if data.modal != self.id {
            return Ok(());
        }
        if let Some(SectionType::Menu(section)) = self.sections.get_mut(data.section)
            && super::library::apply(section, data, ctx)
        {
            self.refresh_labels();
            if let Some(filter) = self.filter.as_ref() {
                let matches = self.sections[self.current_section_idx]
                    .selected()
                    .and_then(|index| self.sections_labels[self.current_section_idx].get(index))
                    .is_some_and(|label| label.contains(&filter.to_lowercase()));
                if !matches {
                    self.first_result(ctx);
                }
            }
            ctx.render()?;
        }
        Ok(())
    }

    fn on_event(&mut self, event: &mut crate::ui::UiEvent, ctx: &Ctx) -> Result<()> {
        if matches!(
            event,
            crate::ui::UiEvent::Database | crate::ui::UiEvent::Reconnected
        ) {
            let mut changed = false;
            for section in &mut self.sections {
                if let SectionType::Menu(section) = section
                    && let Some(request) = &mut section.library
                {
                    request.reset();
                    changed = true;
                }
            }
            if changed {
                ctx.render()?;
            }
        }
        Ok(())
    }
}

impl<'a> MenuModal<'a> {
    fn waiting_for_library(&self) -> bool {
        !self.displayed && self.sections.iter().any(|section| matches!(section, SectionType::Menu(section) if super::library::is_loading(section)))
    }

    pub fn new(_ctx: &Ctx) -> Self {
        Self {
            sections: Vec::default(),
            sections_labels: Vec::default(),
            current_section_idx: 0,
            areas: Vec::new(),
            width: 40,
            id: id::new(),
            filter: None,
            filter_buffer_id: BufferId::new(),
            displayed: false,
        }
    }

    pub fn destroy(&mut self, ctx: &Ctx) -> Result<()> {
        for s in &mut self.sections {
            s.on_close(ctx);
        }
        ctx.input.destroy_buffer(self.filter_buffer_id);
        self.hide(ctx)
    }

    fn next_result(&mut self, ctx: &Ctx) {
        let Some(filter) = self.filter.as_deref().map(str::to_lowercase) else {
            return;
        };

        let sect_count = self.sections.len();
        let curr_sect_idx = self.current_section_idx;
        for i in curr_sect_idx..sect_count + curr_sect_idx {
            let sect_i = i % sect_count;

            let sect = &self.sections[sect_i];
            let start = sect.selected().map_or(0, |s| s + 1);

            for label_idx in start..sect.len() {
                let label = &self.sections_labels[sect_i][label_idx];
                if label.contains(&filter) {
                    if sect_i != self.current_section_idx {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = sect_i;
                    self.sections[sect_i].select(label_idx);
                    return;
                }
            }
        }

        // if nothing was found, try to search the current section again from
        // the start to wrap around inside just the section itself
        let sect = &self.sections[self.current_section_idx];
        for label_idx in 0..sect.len() {
            let label = &self.sections_labels[self.current_section_idx][label_idx];
            if label.contains(&filter) {
                self.sections[self.current_section_idx].select(label_idx);
                break;
            }
        }
    }

    fn prev_result(&mut self, ctx: &Ctx) {
        let Some(filter) = self.filter.as_deref().map(str::to_lowercase) else {
            return;
        };

        let sect_count = self.sections.len();
        let curr_sect_idx = self.current_section_idx;
        for i in (0..=sect_count).rev() {
            let sect_i = (i + curr_sect_idx) % sect_count;

            let sect = &self.sections[sect_i];
            let end = sect.selected().unwrap_or(sect.len());

            for label_idx in (0..end).rev() {
                let label = &self.sections_labels[sect_i][label_idx];
                if label.contains(&filter) {
                    if sect_i != self.current_section_idx {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = sect_i;
                    self.sections[sect_i].select(label_idx);
                    return;
                }
            }
        }

        // if nothing was found, try to search the current section again from
        // the end to wrap around inside just the section itself
        let sect = &self.sections[self.current_section_idx];
        for label_idx in (0..sect.len()).rev() {
            let label = &self.sections_labels[self.current_section_idx][label_idx];
            if label.contains(&filter) {
                self.sections[self.current_section_idx].select(label_idx);
                break;
            }
        }
    }

    fn first_result(&mut self, ctx: &Ctx) {
        let Some(filter) = self.filter.as_deref().map(str::to_lowercase) else {
            return;
        };

        for sect_i in 0..self.sections_labels.len() {
            for label_idx in 0..self.sections_labels[sect_i].len() {
                let label = &self.sections_labels[sect_i][label_idx];
                if label.contains(&filter) {
                    if sect_i != self.current_section_idx {
                        self.sections[self.current_section_idx].unselect(ctx);
                    }
                    self.current_section_idx = sect_i;
                    self.sections[sect_i].select(label_idx);
                    return;
                }
            }
        }
    }

    pub fn width(mut self, width: u16) -> Self {
        self.width = width;
        self
    }

    fn refresh_labels(&mut self) {
        let label_width = self
            .sections
            .iter()
            .flat_map(|section| section.item_labels_iter())
            .map(|label| label.width().saturating_add(4).min(80) as u16)
            .max()
            .unwrap_or(0);
        self.width = self.width.max(label_width);
        self.sections_labels = self
            .sections
            .iter()
            .map(|section| section.item_labels_iter().map(str::to_lowercase).collect())
            .collect();
    }

    pub fn build(mut self) -> Self {
        self.refresh_labels();
        if let Some((i, s)) = self
            .sections
            .iter_mut()
            .enumerate()
            .find_or_first(|(_, s)| s.len() > 0)
        {
            self.current_section_idx = i;
            s.down();
        }
        self
    }

    pub fn list_section(
        mut self,
        ctx: &Ctx,
        cb: impl FnOnce(ListSection) -> Option<ListSection>,
    ) -> Self {
        let section = ListSection::new(ctx.config.theme.current_item_style);
        let section = cb(section);
        if let Some(mut section) = section {
            section
                .rows
                .state
                .set_content_len(Some(section.items.len()));
            self.sections.push(SectionType::Menu(section));
            self.areas.push(Rect::default());
        }
        self
    }

    pub fn multi_section(
        mut self,
        ctx: &Ctx,
        cb: impl FnOnce(MultiActionSection) -> Option<MultiActionSection<'_>>,
    ) -> Self {
        let section = MultiActionSection::new(ctx.config.theme.current_item_style);
        let section = cb(section);
        if let Some(mut section) = section {
            section.build();
            self.sections.push(SectionType::Multi(section));
            self.areas.push(Rect::default());
        }
        self
    }

    pub fn input_section(
        mut self,
        _ctx: &Ctx,
        label: impl Into<Cow<'a, str>>,
        cb: impl FnOnce(InputSection) -> Option<InputSection<'_>>,
    ) -> Self {
        let section = InputSection::new(label);
        let section = cb(section);
        if let Some(section) = section {
            self.sections.push(SectionType::Input(section));
            self.areas.push(Rect::default());
        }
        self
    }

    pub fn select_section(
        mut self,
        ctx: &Ctx,
        cb: impl FnOnce(SelectSection) -> Option<SelectSection>,
    ) -> Self {
        let section = SelectSection::new(ctx.config.theme.current_item_style);
        let section = cb(section);
        if let Some(mut section) = section {
            section
                .rows
                .state
                .set_content_len(Some(section.items.len()));
            self.sections.push(SectionType::Select(section));
            self.areas.push(Rect::default());
        }
        self
    }

    fn next(&mut self) {
        if self.sections.is_empty() {
            return;
        }
        for _ in 0..=self.sections.len() {
            if self.sections[self.current_section_idx].len() > 0
                && self.sections[self.current_section_idx].down()
            {
                return;
            }
            self.current_section_idx = (self.current_section_idx + 1) % self.sections.len();
        }
    }

    fn prev(&mut self) {
        if self.sections.is_empty() {
            return;
        }
        for _ in 0..=self.sections.len() {
            if self.sections[self.current_section_idx].len() > 0
                && self.sections[self.current_section_idx].up()
            {
                return;
            }
            self.current_section_idx =
                (self.current_section_idx + self.sections.len() - 1) % self.sections.len();
        }
    }

    fn section_idx_at_position(&self, position: Position) -> Option<usize> {
        self.areas.iter().position(|area| area.contains(position))
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend};
    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn tiny_terminals_do_not_panic(
        mut ctx: Ctx,
        #[values(0, 1, 2, 5)] width: u16,
        #[values(0, 1, 2, 3, 4)] height: u16,
    ) {
        let mut modal = MenuModal::new(&ctx)
            .input_section(&ctx, "New playlist", |section| Some(section))
            .list_section(&ctx, |section| Some(section.item("One", |_| Ok(()))))
            .multi_section(&ctx, |section| {
                Some(section.add_action("Go", |_, _| {}).add_item("Two"))
            })
            .list_section(&ctx, |section| Some(section.item("Cancel", |_| Ok(()))))
            .build();
        Terminal::new(TestBackend::new(width, height))
            .expect("terminal")
            .draw(|frame| modal.render(frame, &mut ctx).expect("render"))
            .expect("draw");
    }

    #[rstest]
    fn double_clicking_an_input_starts_typing_and_keeps_the_menu(mut ctx: Ctx) {
        let mut modal = MenuModal::new(&ctx)
            .input_section(&ctx, "New playlist", |section| Some(section))
            .build();
        Terminal::new(TestBackend::new(40, 5))
            .expect("terminal")
            .draw(|frame| modal.render(frame, &mut ctx).expect("render"))
            .expect("draw");
        let Position { x, y } = modal.areas[0].as_position();
        let kind = MouseEventKind::DoubleClick;
        modal
            .handle_mouse_event(MouseEvent { x, y, kind }, &mut ctx)
            .expect("double click");
        let SectionType::Input(input) = &modal.sections[0] else {
            panic!("not an input");
        };
        assert!(ctx.input.is_active(input.buffer_id));
    }

    #[rstest]
    fn empty_playlist_sections_do_not_trap_keyboard_navigation(mut ctx: Ctx) {
        use std::sync::Arc;

        let mut modal = MenuModal::new(&ctx)
            .input_section(&ctx, "New playlist", |section| Some(section))
            .select_section(&ctx, Some)
            .list_section(&ctx, |section| Some(section.item("Cancel", |_| Ok(()))))
            .build();
        let mut down = ActionEvent::from(Arc::new(vec![CommonAction::Down.into()]));
        modal
            .handle_key(&mut down, &mut ctx)
            .expect("navigate down");
        assert_eq!(modal.current_section_idx, 2);
        let mut up = ActionEvent::from(Arc::new(vec![CommonAction::Up.into()]));
        modal.handle_key(&mut up, &mut ctx).expect("navigate up");
        assert_eq!(modal.current_section_idx, 0);
    }

    #[rstest]
    fn menu_end_navigation_skips_empty_sections(mut ctx: Ctx) {
        use std::sync::Arc;

        let mut modal = MenuModal::new(&ctx)
            .select_section(&ctx, Some)
            .list_section(&ctx, |section| Some(section.item("Cancel", |_| Ok(()))))
            .select_section(&ctx, Some)
            .build();
        for action in [CommonAction::Bottom, CommonAction::Top] {
            let mut event = ActionEvent::from(Arc::new(vec![action.into()]));
            modal
                .handle_key(&mut event, &mut ctx)
                .expect("navigate menu");
            assert_eq!(modal.current_section_idx, 1);
            assert_eq!(modal.sections[1].selected(), Some(0));
        }
    }

    #[rstest]
    fn mixed_case_search_finds_and_cycles_matches_across_sections(ctx: Ctx) {
        let mut modal = MenuModal::new(&ctx)
            .list_section(&ctx, |mut section| {
                section.add_item("Keep playing", |_| Ok(()));
                section.add_item("Remove from Liked Songs", |_| Ok(()));
                Some(section)
            })
            .list_section(&ctx, |mut section| {
                section.add_item("Add to Liked Songs", |_| Ok(()));
                Some(section)
            })
            .build();
        modal.filter = Some("LiKeD SoNgS".into());
        modal.first_result(&ctx);
        assert_eq!(modal.current_section_idx, 0);
        assert_eq!(modal.sections[0].selected(), Some(1));
        modal.next_result(&ctx);
        assert_eq!(modal.current_section_idx, 1);
        assert_eq!(modal.sections[1].selected(), Some(0));
        modal.next_result(&ctx);
        assert_eq!(modal.current_section_idx, 0);
        modal.prev_result(&ctx);
        assert_eq!(modal.current_section_idx, 1);
        modal.prev_result(&ctx);
        assert_eq!(modal.current_section_idx, 0);
        assert_eq!(modal.sections[0].selected(), Some(1));
        assert_eq!(modal.filter.as_deref(), Some("LiKeD SoNgS"));
    }
}
