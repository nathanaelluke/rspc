use std::{borrow::Cow, collections::HashMap, fmt::Display};

use anyhow::Result;
use itertools::Itertools;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    macros::constraint,
    style::Style,
    symbols::border,
    widgets::{Block, Borders, Cell, Clear, Row, Table, TableState},
};
use strum::{IntoDiscriminant, VariantArray};

use super::{Modal, limit_modal_width};
use crate::{
    config::keys::{CommonAction, ToDescription},
    ctx::Ctx,
    shared::{
        ext::iter::IntoZipLongest2,
        id::{self, Id},
        keys::ActionEvent,
        mouse_event::{MouseEvent, MouseEventKind},
    },
    status_warn,
    ui::{
        FILTER_PREFIX,
        dirstack::DirState,
        input::{BufferId, InputResultEvent},
    },
};

#[derive(Debug)]
pub struct KeybindsModal {
    id: Id,
    scrolling_state: DirState<TableState>,
    table_area: Rect,
    filter_active: bool,
    filter_rows: Vec<Option<String>>,
    filter_buffer_id: BufferId,
    cached_key: Option<([u16; 3], Option<String>, Style)>,
    cached_rows: Vec<Row<'static>>,
}

trait KeybindsExt<A> {
    fn sort_by_action(
        &self,
        filter: impl Fn(&A) -> bool + Copy,
    ) -> impl Iterator<Item = (String, String, Cow<'static, str>)>;
}

impl<K, ActionEnum, Discriminant> KeybindsExt<ActionEnum> for HashMap<K, ActionEnum>
where
    K: Display + std::cmp::PartialEq<K>,
    ActionEnum: Display + ToDescription + IntoDiscriminant<Discriminant = Discriminant>,
    Discriminant: VariantArray + std::cmp::PartialEq<Discriminant>,
{
    fn sort_by_action(
        &self,
        filter: impl Fn(&ActionEnum) -> bool + Copy,
    ) -> impl Iterator<Item = (String, String, Cow<'static, str>)> {
        Discriminant::VARIANTS.iter().flat_map(move |variant| {
            self.iter()
                .filter(move |(_, v)| filter(v) && &v.discriminant() == variant)
                .map(|(k, v)| (k.to_string(), v))
                .sorted_by(|a, b| a.0.cmp(&b.0))
                .map(|(k, v)| (k, v.to_string(), v.to_description()))
        })
    }
}

fn common_section(action: &CommonAction) -> &'static str {
    use CommonAction as A;
    match action {
        A::Sort { .. } | A::ReverseSort => "Sorting",
        A::ToggleLikedSongs
        | A::AddToLikedSongs { .. }
        | A::Save { .. }
        | A::DeleteFromPlaylist { .. } => "Library",
        A::AddOptions { .. } => "Queue",
        A::Select
        | A::SelectRange
        | A::InvertSelection
        | A::Delete
        | A::Rename
        | A::ShowInfo
        | A::ContextMenu
        | A::Rate { .. }
        | A::MoveUp
        | A::MoveDown => "Selection",
        A::Up
        | A::Down
        | A::Left
        | A::Right
        | A::PaneUp
        | A::PaneDown
        | A::PaneLeft
        | A::PaneRight
        | A::UpHalf
        | A::DownHalf
        | A::PageUp
        | A::PageDown
        | A::Top
        | A::Bottom
        | A::EnterSearch
        | A::NextResult
        | A::PreviousResult
        | A::Close
        | A::Confirm
        | A::FocusInput => "Navigation",
    }
}

impl KeybindsModal {
    fn skip_headers(&mut self, forward: bool, scrolloff: usize, wrap: bool) {
        if self.filter_rows.is_empty() {
            self.scrolling_state.select(None, scrolloff);
            return;
        }
        let selected = self
            .scrolling_state
            .get_selected()
            .unwrap_or(0)
            .min(self.filter_rows.len() - 1);
        if self.filter_rows[selected].is_some() {
            self.scrolling_state.select(Some(selected), scrolloff);
            return;
        }
        let before = || {
            (0..selected)
                .rev()
                .find(|&index| self.filter_rows[index].is_some())
        };
        let after =
            || (selected..self.filter_rows.len()).find(|&index| self.filter_rows[index].is_some());
        let next = if forward {
            after().or_else(before)
        } else {
            before().or_else(|| {
                if wrap {
                    (selected..self.filter_rows.len())
                        .rev()
                        .find(|&index| self.filter_rows[index].is_some())
                } else {
                    after()
                }
            })
        };
        self.scrolling_state.select(next, scrolloff);
    }

    pub fn new() -> Self {
        let mut scrolling_state = DirState::default();
        scrolling_state.select(Some(0), 0);

        Self {
            id: id::new(),
            scrolling_state,
            table_area: Rect::default(),
            filter_active: false,
            filter_rows: Vec::new(),
            filter_buffer_id: BufferId::new(),
            cached_key: None,
            cached_rows: Vec::new(),
        }
    }

    fn jump_forward(&mut self, ctx: &Ctx) {
        let selected = self.scrolling_state.get_selected().unwrap_or(0);
        let length = self.filter_rows.len();
        self.jump((selected + 1..length + selected).map(|i| i % length), ctx);
    }

    fn jump_back(&mut self, ctx: &Ctx) {
        let selected = self.scrolling_state.get_selected().unwrap_or(0);
        let length = self.filter_rows.len();
        self.jump((0..length).rev().map(|i| (i + selected) % length), ctx);
    }

    /// Selects the first of `rows` that matches the filter.
    fn jump(&mut self, mut rows: impl Iterator<Item = usize>, ctx: &Ctx) {
        if !self.filter_active {
            status_warn!("No filter set");
            return;
        }
        let filter = ctx.input.value(self.filter_buffer_id).to_lowercase();
        let found = rows.find(|&i| {
            self.filter_rows[i]
                .as_ref()
                .is_some_and(|row| !row.is_empty() && row.contains(&filter))
        });
        if found.is_some() {
            self.scrolling_state.select(found, ctx.config.scrolloff);
        }
    }
}

/// Table rows with the lowercase text to search them by. Only the first row of
/// a wrapped binding has that text.
fn rows<'a>(
    keys: &'a [(String, String, Cow<'a, str>)],
    [key_width, action_width, description_width]: [u16; 3],
    filter: Option<&str>,
    match_style: Style,
) -> impl Iterator<Item = (String, Row<'static>)> {
    keys.iter().flat_map(move |(key, action, description)| {
        let mut search = [key, action, description.as_ref()]
            .map(str::to_lowercase)
            .join("\n");
        let style = if filter.is_some_and(|filter| search.contains(filter)) {
            match_style
        } else {
            Style::default()
        };

        textwrap::wrap(key, usize::from(key_width))
            .into_iter()
            .zip_longest2(
                textwrap::wrap(action, usize::from(action_width)).into_iter(),
                textwrap::wrap(description, usize::from(description_width)).into_iter(),
            )
            .map(move |(key, action, description)| {
                let cells =
                    [key, action, description].map(|cell| cell.unwrap_or_default().into_owned());
                (std::mem::take(&mut search), Row::new(cells).style(style))
            })
    })
}

impl Modal for KeybindsModal {
    fn id(&self) -> Id {
        self.id
    }

    fn owns_input_buffer(&self, id: BufferId) -> bool {
        id == self.filter_buffer_id
    }

    fn render(&mut self, frame: &mut Frame, ctx: &mut Ctx) -> Result<()> {
        let popup_area = limit_modal_width(
            frame
                .area()
                .centered(constraint!(==90%), constraint!(==90%)),
            ctx.config.modal_max_aspect_ratio,
        );
        frame.render_widget(Clear, popup_area);
        if let Some(bg_color) = ctx.config.theme.modal_background_color {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg_color)),
                popup_area,
            );
        }
        let filter = ctx.input.value(self.filter_buffer_id);

        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_set(border::PLAIN)
            .border_style(ctx.config.as_border_style())
            .title_alignment(ratatui::prelude::Alignment::Center);
        if self.filter_active {
            block = block.title(format!("Keybinds | {FILTER_PREFIX} {filter}"));
        } else {
            block = block.title("Keybinds");
        }

        let margin = Margin {
            horizontal: 1,
            vertical: 0,
        };
        let [header_area, table_area] =
            Layout::vertical([Constraint::Length(2), Constraint::Percentage(100)])
                .areas(block.inner(popup_area));
        let header_area = header_area.inner(margin);
        let table_area = table_area.inner(margin);

        let (key_width, action_width, desc_width) = (20, 30, 50);
        let constraints = [
            Constraint::Percentage(key_width),
            Constraint::Percentage(action_width),
            Constraint::Percentage(desc_width),
        ];
        let [key_area, action_area, desc_area] =
            Layout::horizontal(constraints).spacing(2).areas(table_area);

        let widths = [key_area, action_area, desc_area].map(|area| area.width);
        let header_style = ctx.config.theme.highlighted_item_style;
        let lowercase_filter = self.filter_active.then(|| filter.to_lowercase());
        let cache_key = (widths, lowercase_filter.clone(), header_style);
        if self.cached_key.as_ref() != Some(&cache_key) {
            let keybinds = &ctx.config.keybinds;
            let common = |section| {
                keybinds
                    .navigation
                    .sort_by_action(move |action| common_section(action) == section)
                    .collect_vec()
            };
            let sections = [
                (
                    "Global",
                    keybinds.global.sort_by_action(|_| true).collect_vec(),
                ),
                ("Navigation", common("Navigation")),
                ("Selection", common("Selection")),
                ("Sorting", common("Sorting")),
                ("Library", common("Library")),
                (
                    "Queue",
                    common("Queue")
                        .into_iter()
                        .chain(keybinds.queue.sort_by_action(|_| true))
                        .collect_vec(),
                ),
                ("GX", keybinds.gx.sort_by_action(|_| true).collect_vec()),
            ];

            self.cached_rows.clear();
            self.filter_rows.clear();
            for (label, keys) in &sections {
                if keys.is_empty() {
                    continue;
                }
                if !self.cached_rows.is_empty() {
                    self.cached_rows.push(Row::new([""]));
                    self.filter_rows.push(None);
                }
                self.cached_rows
                    .push(Row::new([*label]).style(header_style));
                self.filter_rows.push(None);
                for (search, row) in rows(keys, widths, lowercase_filter.as_deref(), header_style) {
                    self.cached_rows.push(row);
                    self.filter_rows.push(Some(search));
                }
            }
            self.cached_key = Some(cache_key);
        }

        self.scrolling_state
            .set_content_and_viewport_len(self.cached_rows.len(), table_area.height.into());
        self.skip_headers(true, ctx.config.scrolloff, false);

        let header_table = Table::new(
            vec![Row::new([
                Cell::from("Key"),
                Cell::from("Action"),
                Cell::from("Description"),
            ])],
            constraints,
        )
        .column_spacing(2)
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(ctx.config.as_border_style()),
        );

        let table = Table::new(self.cached_rows.clone(), constraints)
            .column_spacing(2)
            .style(ctx.config.as_text_style())
            .row_highlight_style(ctx.config.theme.current_item_style);

        self.table_area = table_area;

        frame.render_widget(block, popup_area);
        frame.render_widget(header_table, header_area);
        frame.render_stateful_widget(
            table,
            table_area,
            self.scrolling_state.as_render_state_ref(),
        );
        if let Some(scrollbar) = ctx.config.as_styled_scrollbar() {
            frame.render_stateful_widget(
                scrollbar,
                popup_area.inner(Margin {
                    horizontal: 0,
                    vertical: 1,
                }),
                self.scrolling_state.as_scrollbar_state_ref(),
            );
        }

        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        match kind {
            InputResultEvent::Push => {
                self.jump(0..self.filter_rows.len(), ctx);
            }
            InputResultEvent::Cancel => {
                ctx.input.clear_buffer(self.filter_buffer_id);
                self.filter_active = false;
            }
            InputResultEvent::Pop | InputResultEvent::Confirm | InputResultEvent::NoChange => {}
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_key(&mut self, key: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = key.claim_common() {
            match action {
                CommonAction::DownHalf => {
                    self.scrolling_state
                        .next_half_viewport(ctx.config.scrolloff);
                    self.skip_headers(true, ctx.config.scrolloff, false);

                    ctx.render()?;
                }
                CommonAction::UpHalf => {
                    self.scrolling_state
                        .prev_half_viewport(ctx.config.scrolloff);
                    self.skip_headers(false, ctx.config.scrolloff, false);

                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.scrolling_state
                        .prev(ctx.config.scrolloff, ctx.config.wrap_navigation);
                    self.skip_headers(false, ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::Down => {
                    self.scrolling_state
                        .next(ctx.config.scrolloff, ctx.config.wrap_navigation);
                    self.skip_headers(true, ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.scrolling_state.last();
                    self.skip_headers(false, ctx.config.scrolloff, false);

                    ctx.render()?;
                }
                CommonAction::Top => {
                    self.scrolling_state.first();
                    self.skip_headers(true, ctx.config.scrolloff, false);

                    ctx.render()?;
                }
                CommonAction::Close => {
                    ctx.input.destroy_buffer(self.filter_buffer_id);
                    self.hide(ctx)?;
                }
                CommonAction::EnterSearch => {
                    ctx.input.clear_buffer(self.filter_buffer_id);
                    ctx.input.insert_mode(self.filter_buffer_id);
                    self.filter_active = true;

                    ctx.render()?;
                }
                CommonAction::NextResult => {
                    self.jump_forward(ctx);

                    ctx.render()?;
                }
                CommonAction::PreviousResult => {
                    self.jump_back(ctx);

                    ctx.render()?;
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &mut Ctx) -> Result<()> {
        if !self.table_area.contains(event.into()) {
            return Ok(());
        }

        match event.kind {
            MouseEventKind::LeftClick | MouseEventKind::DoubleClick => {
                let y: usize = event.y.saturating_sub(self.table_area.y).into();
                if let Some(idx) = self.scrolling_state.get_at_rendered_row(y)
                    && self.filter_rows.get(idx).is_some_and(Option::is_some)
                {
                    self.scrolling_state.select(Some(idx), ctx.config.scrolloff);
                    ctx.render()?;
                }
            }
            MouseEventKind::MiddleClick => {}
            MouseEventKind::RightClick => {}
            MouseEventKind::ScrollDown => {
                self.scrolling_state
                    .scroll_down(ctx.config.scroll_amount, ctx.config.scrolloff);
                self.skip_headers(true, ctx.config.scrolloff, false);
                ctx.render()?;
            }
            MouseEventKind::ScrollUp => {
                self.scrolling_state
                    .scroll_up(ctx.config.scroll_amount, ctx.config.scrolloff);
                self.skip_headers(false, ctx.config.scrolloff, false);
                ctx.render()?;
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
    use std::sync::Arc;

    use ratatui::{Terminal, backend::TestBackend, style::Color};
    use rstest::rstest;

    use super::*;
    use crate::tests::fixtures::ctx;

    #[rstest]
    fn search_ignores_case_and_finds_text_that_wrapped(mut ctx: Ctx) {
        let mut modal = KeybindsModal::new();
        let mut terminal = Terminal::new(TestBackend::new(60, 200)).expect("test terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("render help"))
            .expect("draw help");
        modal.filter_active = true;

        // Too long for a column of this width, so it is only on the first line in part.
        let description = CommonAction::ReverseSort.to_description().to_uppercase();
        ctx.input
            .set_buffer(description.clone(), modal.filter_buffer_id);
        modal.jump_forward(&ctx);

        let selected = modal.scrolling_state.get_selected().expect("a selection");
        let row = modal.filter_rows[selected].as_ref().expect("a binding");
        assert!(row.contains(&description.to_lowercase()), "{row}");
    }

    #[rstest]
    fn custom_bindings_appear_in_their_sections(mut ctx: Ctx) {
        use crate::config::{keys::key::KeySequence, sort_mode::SongSortKey};
        let config = Arc::make_mut(&mut ctx.config);
        config.keybinds.global.clear();
        config.keybinds.queue.clear();
        config.keybinds.gx.clear();
        config.keybinds.navigation = HashMap::from([
            (KeySequence::new().char('j'), CommonAction::Down),
            (KeySequence::new().char(' '), CommonAction::Select),
            (
                KeySequence::new().char('o').char('r'),
                CommonAction::Sort {
                    by: SongSortKey::Recent,
                },
            ),
            (
                KeySequence::new().char('s').ctrl().char('l'),
                CommonAction::ToggleLikedSongs,
            ),
            (
                KeySequence::new().char('s').ctrl().char('L'),
                CommonAction::AddToLikedSongs { current: true },
            ),
        ]);
        let mut modal = KeybindsModal::new();
        let mut terminal = Terminal::new(TestBackend::new(140, 50)).expect("test terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("render help"))
            .expect("draw help");
        let buffer = terminal.backend().buffer();
        let lines = (0..50)
            .map(|y| {
                (0..140)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect_vec();
        let position = |text: &str| {
            lines
                .iter()
                .position(|line| line.contains(text))
                .expect(text)
        };
        let navigation = position("Navigation");
        let selection = position("Selection");
        let sorting = position("Sorting");
        let library = position("Library");
        assert!(navigation < selection && selection < sorting && sorting < library);
        assert!(position(" or ") > sorting && position(" or ") < library);
        assert!(position("<C-s>l") > library);
        assert!(position("<C-s>L") > library);
        assert!(!lines[selection - 1].chars().any(char::is_alphanumeric));

        modal
            .handle_mouse_event(
                MouseEvent {
                    x: modal.table_area.x,
                    y: u16::try_from(library + 1).expect("a row on the screen"),
                    kind: MouseEventKind::LeftClick,
                },
                &mut ctx,
            )
            .expect("click a binding");
        let selected = modal.scrolling_state.get_selected().expect("a selection");
        let row = modal.filter_rows[selected].as_ref().expect("a binding");
        assert!(row.contains("<c-s>l"), "{row}");
    }

    #[rstest]
    fn section_headers_are_skipped(mut ctx: Ctx) {
        let config = Arc::make_mut(&mut ctx.config);
        config.scrolloff = 0;
        config.wrap_navigation = true;
        config.theme.background_color = Some(Color::Rgb(16, 16, 16));
        config.theme.modal_background_color = Some(Color::Rgb(30, 30, 30));
        config.theme.current_item_style = Style::default().bg(Color::Rgb(58, 58, 58));
        let mut modal = KeybindsModal::new();
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("test terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("render keybinds"))
            .expect("draw terminal");
        assert_eq!(modal.scrolling_state.get_selected(), Some(1));
        let mut up = ActionEvent::from(Arc::new(vec![CommonAction::Up.into()]));
        modal
            .handle_key(&mut up, &mut ctx)
            .expect("wrap above first binding");
        assert_eq!(
            modal.scrolling_state.get_selected(),
            Some(modal.filter_rows.len() - 1)
        );
        let mut down = ActionEvent::from(Arc::new(vec![CommonAction::Down.into()]));
        modal
            .handle_key(&mut down, &mut ctx)
            .expect("wrap below last binding");
        assert_eq!(modal.scrolling_state.get_selected(), Some(1));
        let area = modal.table_area;
        assert_eq!(
            terminal.backend().buffer()[(area.x, area.y)].bg,
            Color::Rgb(30, 30, 30)
        );
        assert!(
            terminal.backend().buffer()[(area.x, area.y)]
                .modifier
                .contains(ratatui::style::Modifier::BOLD)
        );
        assert_eq!(
            terminal.backend().buffer()[(area.x, area.y + 1)].bg,
            Color::Rgb(58, 58, 58)
        );
        modal
            .handle_mouse_event(
                MouseEvent {
                    x: area.x,
                    y: area.y,
                    kind: MouseEventKind::LeftClick,
                },
                &mut ctx,
            )
            .expect("ignore heading click");
        assert_eq!(modal.scrolling_state.get_selected(), Some(1));
        for action in [
            CommonAction::Down,
            CommonAction::Up,
            CommonAction::Top,
            CommonAction::Bottom,
            CommonAction::UpHalf,
            CommonAction::DownHalf,
        ] {
            for _ in 0..=modal.filter_rows.len() {
                let mut event = ActionEvent::from(Arc::new(vec![action.clone().into()]));
                modal
                    .handle_key(&mut event, &mut ctx)
                    .expect("navigate keybinds");
                let selected = modal
                    .scrolling_state
                    .get_selected()
                    .expect("binding selected");
                assert!(modal.filter_rows[selected].is_some());
            }
        }
    }

    #[rstest]
    fn empty_keybind_sections_do_not_create_phantom_headers(mut ctx: Ctx) {
        let config = Arc::make_mut(&mut ctx.config);
        config.keybinds.global.clear();
        config.keybinds.navigation.clear();
        config.keybinds.queue.clear();
        config.keybinds.gx.clear();
        let mut modal = KeybindsModal::new();
        let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("test terminal");
        terminal
            .draw(|frame| {
                modal
                    .render(frame, &mut ctx)
                    .expect("render empty keybinds");
            })
            .expect("draw terminal");
        assert_eq!(modal.scrolling_state.get_selected(), None);
        assert_eq!(modal.filter_rows.len(), 0);
    }
}
