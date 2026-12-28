use std::collections::HashSet;

use anyhow::Result;
use enum_map::{Enum, EnumMap};
use itertools::Itertools;
use ratatui::{
    Frame,
    layout::Flex,
    prelude::{Constraint, Layout, Rect},
    style::Style,
    text::Line,
    widgets::{Row, TableState},
};
use unicode_width::UnicodeWidthStr;

use super::Pane;
use crate::{
    config::{
        keys::{
            CommonAction, GlobalAction, QueueActions,
            actions::{AddKind, AutoplayKind, DeleteKind, RateKind, SaveKind},
        },
        theme::{
            AlbumSeparator,
            properties::{Property, SongProperty},
        },
    },
    core::command::{create_env, run_external},
    ctx::{Ctx, LIKE_STICKER, RATING_STICKER},
    mpd::{QueuePosition, client::Client, commands::Song, mpd_client::MpdClient},
    shared::{
        ext::{btreeset_ranges::BTreeSetRanges, rect::RectExt},
        keys::ActionEvent,
        macros::{modal, status_error, status_info, status_warn},
        mouse_event::{MouseEvent, MouseEventKind, calculate_scrollbar_position},
        mpd_client_ext::{Enqueue, MpdClientExt},
    },
    ui::{
        UiEvent,
        dirstack::Dir,
        input::InputResultEvent,
        modals::{
            confirm_modal::{Action, ConfirmModal},
            info_list_modal::InfoListModal,
            input_modal::InputModal,
            menu::{
                add_saved_library_actions, add_song_collection_actions,
                add_to_playlist_or_show_modal, create_add_modal, create_rating_modal,
                delete_from_playlist_or_show_confirmation, modal::MenuModal, open_delete_modal,
                open_save_modal, update_selected_liked_songs,
            },
        },
        panes::queue_header::QueueHeaderPane,
        widgets::virtualized_table::VirtualizedTable,
    },
};

#[derive(Debug)]
pub struct QueuePane {
    queue: Dir<Song, TableState>,
    column_widths: Vec<Constraint>,
    column_formats: Vec<Property<SongProperty>>,
    areas: EnumMap<Areas, Rect>,
    should_center_cursor_on_current: bool,
}

#[derive(Debug, Enum)]
enum Areas {
    Table,
    Scrollbar,
    FilterArea,
}

pub(super) fn column_widths(ctx: &Ctx) -> Vec<Constraint> {
    (ctx.config.theme.song_table_format.iter())
        // This 0 is fine - song_table_format should never have the Ratio constraint
        .map(|column| column.width.into_constraint(0))
        .collect()
}

fn column_formats(ctx: &Ctx) -> Vec<Property<SongProperty>> {
    (ctx.config.theme.song_table_format.iter())
        .map(|column| column.prop.clone())
        .collect()
}

impl QueuePane {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            queue: Dir::new(ctx.queue.clone()),
            column_widths: column_widths(ctx),
            column_formats: column_formats(ctx),
            areas: EnumMap::default(),
            should_center_cursor_on_current: ctx.config.center_current_song_on_change,
        }
    }

    pub fn owns_input_buffer(&self, id: crate::ui::input::BufferId) -> bool {
        self.queue.filter_buffer_id == id
    }

    fn enqueue_items(&self, all: bool) -> Vec<Enqueue> {
        self.items(all)
            .map(|(_, song)| Enqueue::File {
                path: song.file.clone(),
            })
            .collect()
    }

    fn items(&self, all: bool) -> impl Iterator<Item = (usize, &Song)> {
        super::song_items(&self.queue, all)
    }

    fn files<C: FromIterator<String>>(&self, all: bool) -> C {
        self.items(all).map(|(_, song)| song.file.clone()).collect()
    }

    fn refresh_queue(&mut self, ctx: &Ctx) {
        let queue = &mut self.queue;
        let order_changed = !queue
            .items
            .iter()
            .map(|song| song.id)
            .eq(ctx.queue.iter().map(|song| song.id));
        if order_changed {
            let selected_id = queue.selected().map(|song| song.id);
            let previous_index = queue.state.get_selected().unwrap_or_default();
            let marked_ids: HashSet<_> = queue.marked_items().map(|song| song.id).collect();
            *queue.marked_mut() = ctx
                .queue
                .iter()
                .enumerate()
                .filter_map(|(index, song)| marked_ids.contains(&song.id).then_some(index))
                .collect();
            let selection = if ctx.queue.is_empty() {
                None
            } else {
                selected_id
                    .and_then(|id| ctx.queue.iter().position(|song| song.id == id))
                    .or(Some(previous_index.min(ctx.queue.len() - 1)))
            };
            queue.state.set_content_len(Some(ctx.queue.len()));
            queue.select_idx_opt(selection, ctx.config.scrolloff);
        }
        queue.items.clone_from(&ctx.queue);
    }

    fn open_context_menu(&mut self, ctx: &Ctx) {
        let selected_song = self.queue.selected().cloned();
        let selected_song_id = selected_song.as_ref().map(|s| s.id);

        let modal = MenuModal::new(ctx)
            .list_section(ctx, |mut section| {
                section.add_item("Play", move |ctx| {
                    if let Some(id) = selected_song_id {
                        ctx.command(move |client| {
                            client.play_id(id)?;
                            Ok(())
                        });
                    }
                    Ok(())
                });
                section.add_item("Show info", move |ctx| {
                    if let Some(song) = selected_song {
                        modal!(ctx, InfoListModal::for_song(&song));
                    }
                    Ok(())
                });
                Some(section)
            })
            .list_section(ctx, |mut section| {
                let selected = self.files(false);
                add_song_collection_actions(&mut section, ctx, move |_: &mut Client<'_>| {
                    Ok(selected)
                });
                let mut seen = HashSet::new();
                for (_, song) in self.items(false) {
                    if seen.insert(song.file.clone()) {
                        add_saved_library_actions(
                            &mut section,
                            ctx,
                            crate::mpd::commands::library::SelectionKind::Track,
                            song.file.clone(),
                        );
                    }
                }
                let items: Vec<String> = self.files(true);
                section.add_item("Add queue to playlist", move |ctx| {
                    crate::ui::modals::menu::open_save_modal(
                        move |_| Ok(items),
                        None,
                        crate::config::keys::actions::DuplicateStrategy::Ask,
                        ctx,
                    );
                    Ok(())
                });
                section.add_item("Save queue as playlist", move |ctx| {
                    modal!(
                        ctx,
                        InputModal::new(ctx)
                            .title("Create new playlist")
                            .confirm_label("Save")
                            .input_label("Playlist name:")
                            .on_confirm(move |ctx, value| {
                                let value = value.to_owned();
                                ctx.command(move |client| {
                                    client.save_queue_as_playlist(&value, None)?;
                                    Ok(())
                                });
                                Ok(())
                            })
                    );
                    Ok(())
                });

                Some(section)
            })
            .list_section(ctx, |section| {
                let remove_ids: Vec<u32> = self.items(false).map(|(_, song)| song.id).collect();
                let section = section
                    .item("Remove", move |ctx| {
                        if !remove_ids.is_empty() {
                            ctx.command(move |client| {
                                for id in remove_ids {
                                    client.delete_id(id)?;
                                }
                                Ok(())
                            });
                        }
                        Ok(())
                    })
                    .item("Clear queue", |ctx| {
                        ctx.command(|client| {
                            client.clear()?;
                            Ok(())
                        });
                        Ok(())
                    });
                Some(section)
            })
            .list_section(ctx, |section| {
                let section = section.item("Cancel", |_ctx| Ok(()));
                Some(section)
            })
            .build();

        modal!(ctx, modal);
    }
}

impl Pane for QueuePane {
    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> anyhow::Result<()> {
        let Ctx { config, .. } = ctx;
        self.calculate_areas(area, ctx)?;

        self.queue.state.set_content_and_viewport_len(
            self.queue.len(),
            self.areas[Areas::Table].height as usize,
        );

        let widths = Layout::horizontal(self.column_widths.as_slice())
            .flex(Flex::Start)
            .spacing(config.theme.song_table_column_spacing)
            .split(self.areas[Areas::Table]);

        let formats = &config.theme.song_table_format;

        let marker_symbol_len = config.theme.symbols.marker.width();

        let current_song_id = ctx.find_current_song_in_queue().map(|(_, song)| song.id);
        let marked = std::mem::take(&mut self.queue.state.marked);
        let filter = ctx.input.value(self.queue.filter_buffer_id);

        let table = VirtualizedTable::new(&self.queue.items)
            .column_widths(&self.column_widths)
            .column_spacing(config.theme.song_table_column_spacing)
            .row_highlight_style(config.theme.current_item_style)
            .map_fn(|idx, song| {
                let is_current = current_song_id.is_some_and(|v| v == song.id);

                let is_marked = marked.contains(&idx);
                let columns = (0..formats.len()).map(|i| {
                    let mut max_len: usize = widths[i].width.into();
                    if is_marked && i == 0 {
                        max_len = max_len.saturating_sub(marker_symbol_len);
                    }

                    let mut line = song
                        .as_line_ellipsized(
                            &formats[i].prop,
                            max_len,
                            &config.theme.symbols,
                            &config.theme.format_tag_separator,
                            config.theme.multiple_tag_resolution_strategy,
                            ctx,
                        )
                        .unwrap_or_default()
                        .alignment(formats[i].alignment.into());

                    if is_marked && i == 0 {
                        let marker_span = crate::ui::dirstack::marker_span(ctx, is_marked);
                        line.spans.splice(..0, std::iter::once(marker_span));
                    }

                    line
                });

                let mut row = QueueRow::default();
                if is_current
                    || self.queue.filter_active && song.matches(&self.column_formats, &filter, ctx)
                {
                    row.cell_style = Some(config.theme.highlighted_item_style);
                }

                let sep = ctx.config.theme.song_table_album_separator;
                if matches!(sep, AlbumSeparator::Underline)
                    && self
                        .queue
                        .items
                        .get(idx + 1)
                        .is_some_and(|next| !song.same_album(next))
                {
                    row.underlined = true;
                }

                row.into_row(columns)
            });

        frame.render_stateful_widget(table, self.areas[Areas::Table], &mut self.queue.state);

        self.queue.state.marked = marked;

        if let Some(scrollbar) = config.as_styled_scrollbar()
            && self.areas[Areas::Scrollbar].width > 0
        {
            frame.render_stateful_widget(
                scrollbar,
                self.areas[Areas::Scrollbar],
                self.queue.state.as_scrollbar_state_ref(),
            );
        }

        let filter_area = self.areas[Areas::FilterArea];
        if let Some(filter_text) = self.queue.filter_text(filter_area.width, ctx) {
            frame.render_widget(
                Line::from(filter_text).style(
                    config
                        .theme
                        .text_color
                        .map(|c| Style::default().fg(c))
                        .unwrap_or_default(),
                ),
                filter_area,
            );
        }

        Ok(())
    }

    fn calculate_areas(&mut self, area: Rect, ctx: &Ctx) -> Result<()> {
        let Ctx { config, .. } = ctx;

        let scrollbar_area_width: u16 = config.theme.scrollbar.is_some().into();

        let [table_area, scrollbar_area] = Layout::horizontal([
            Constraint::Percentage(100),
            Constraint::Length(scrollbar_area_width),
        ])
        .areas(area);

        let mut table_area = if self.queue.filter_active {
            self.areas[Areas::FilterArea] = Rect {
                height: table_area.height.min(1),
                ..table_area
            };
            table_area.shrink_from_top(1)
        } else {
            self.areas[Areas::FilterArea] = Rect::default();
            table_area
        };

        // The scrollbar needs a gutter; without it both table edges meet the
        // enclosing border with the same padding.
        if scrollbar_area_width > 0 {
            table_area.width = table_area.width.saturating_sub(1);
        }

        self.areas[Areas::Table] = table_area;
        self.areas[Areas::Scrollbar] = scrollbar_area;

        Ok(())
    }

    fn before_show(&mut self, ctx: &Ctx) -> Result<()> {
        self.queue.state.set_content_and_viewport_len(
            self.queue.len(),
            self.areas[Areas::Table].height as usize,
        );

        let playing = ctx.find_current_song_in_queue();
        let selected = self.queue.selected_with_idx();
        let to_select = if self.should_center_cursor_on_current {
            playing.or(selected)
        } else {
            selected.or(playing)
        };
        let to_select = to_select.map_or(0, |(idx, _)| idx);
        self.queue.select_idx(to_select, usize::MAX);
        self.should_center_cursor_on_current = false;

        Ok(())
    }

    fn resize(&mut self, _area: Rect, ctx: &Ctx) -> Result<()> {
        self.queue.state.set_content_and_viewport_len(
            self.queue.len(),
            self.areas[Areas::Table].height as usize,
        );
        let to_select = self
            .queue
            .selected_with_idx()
            .or(ctx.find_current_song_in_queue())
            .map_or(0, |(idx, _)| idx);
        self.queue.select_idx(to_select, ctx.config.scrolloff);
        ctx.render()?;
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::Database => {
                if !ctx.is_rspc() {
                    self.queue.filter_active = false;
                }
                self.queue.unmark_all();
                self.refresh_queue(ctx);
            }
            UiEvent::QueueChanged => {
                self.refresh_queue(ctx);
            }
            UiEvent::SongChanged => {
                if let Some((idx, _)) = ctx.find_current_song_in_queue()
                    && ctx.config.select_current_song_on_change
                {
                    let center = ctx.config.center_current_song_on_change;
                    let scrolloff = if center {
                        usize::MAX
                    } else {
                        ctx.config.scrolloff
                    };
                    self.queue.select_idx(idx, scrolloff);
                    if center && !is_visible {
                        self.should_center_cursor_on_current = true;
                    }

                    ctx.render()?;
                }
            }
            UiEvent::Reconnected => {
                self.before_show(ctx)?;
            }
            UiEvent::ConfigChanged => {
                self.column_formats = column_formats(ctx);
                self.column_widths = column_widths(ctx);
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        let position = event.into();

        if let Some(scrollbar_area) = self.scrollbar_area()
            && ctx.config.theme.scrollbar.is_some()
            && matches!(
                event.kind,
                MouseEventKind::LeftClick | MouseEventKind::Drag { .. }
            )
            && let Some(perc) = calculate_scrollbar_position(event, scrollbar_area)
        {
            self.queue.state.scroll_to(perc, ctx.config.scrolloff);
            ctx.render()?;
            return Ok(());
        }

        if !self.areas[Areas::Table].contains(position) {
            return Ok(());
        }

        let row = usize::from(event.y - self.areas[Areas::Table].y);
        let index = self.queue.state.get_at_rendered_row(row);
        match event.kind {
            MouseEventKind::LeftClick | MouseEventKind::RightClick => {
                if let Some(idx) = index {
                    self.queue.select_idx(idx, ctx.config.scrolloff);
                    ctx.render()?;
                }
                if matches!(event.kind, MouseEventKind::RightClick) {
                    self.open_context_menu(ctx);
                }
            }
            MouseEventKind::DoubleClick | MouseEventKind::MiddleClick => {
                if let Some(song) = index.and_then(|idx| self.queue.items.get(idx)) {
                    let id = song.id;
                    ctx.command(move |client| {
                        if matches!(event.kind, MouseEventKind::DoubleClick) {
                            client.play_id(id)?;
                        } else {
                            client.delete_id(id)?;
                        }
                        Ok(())
                    });
                }
            }
            MouseEventKind::ScrollDown => {
                self.queue
                    .scroll_down(ctx.config.scroll_amount, ctx.config.scrolloff);
                ctx.render()?;
            }
            MouseEventKind::ScrollUp => {
                self.queue
                    .scroll_up(ctx.config.scroll_amount, ctx.config.scrolloff);
                ctx.render()?;
            }
            MouseEventKind::Drag { .. } => {}
        }

        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        match kind {
            InputResultEvent::Push => {
                self.queue
                    .recalculate_matched_items(self.column_formats.as_slice(), ctx);
                self.queue
                    .jump_first_matching(self.column_formats.as_slice(), ctx);
            }
            InputResultEvent::Pop => {
                self.queue
                    .recalculate_matched_items(self.column_formats.as_slice(), ctx);
            }
            InputResultEvent::Confirm => {}
            InputResultEvent::Cancel => {
                self.queue.set_filter_active(false);
                ctx.input.clear_buffer(self.queue.filter_buffer_id);
            }
            InputResultEvent::NoChange => {}
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = event.claim_queue() {
            match action {
                QueueActions::Delete if !self.queue.marked().is_empty() => {
                    for range in self.queue.marked().ranges().rev() {
                        ctx.command(move |client| {
                            client.delete_from_queue(range.into())?;
                            Ok(())
                        });
                    }
                    self.queue.marked_mut().clear();
                    status_info!("Marked songs removed from queue");
                    ctx.render()?;
                }
                QueueActions::Delete => {
                    if let Some(selected_song) = self.queue.selected() {
                        let id = selected_song.id;
                        ctx.command(move |client| {
                            client.delete_id(id)?;
                            Ok(())
                        });
                    } else {
                        status_error!("No song selected");
                    }
                }
                QueueActions::DeleteAll => {
                    modal!(
                        ctx,
                        ConfirmModal::builder()
                            .ctx(ctx)
                            .message(vec![
                                "Are you sure you want to clear the queue?",
                                "This action cannot be undone."
                            ])
                            .action(Action::Single {
                                on_confirm: Box::new(|ctx| {
                                    ctx.command(|client| Ok(client.clear()?));
                                    Ok(())
                                }),
                                confirm_label: Some("Clear"),
                                cancel_label: None,
                            })
                            .size((45, 6))
                            .build()
                    );
                }
                QueueActions::Play => {
                    if let Some(selected_song) = self.queue.selected() {
                        let id = selected_song.id;
                        ctx.command(move |client| {
                            client.play_id(id)?;
                            Ok(())
                        });
                    }
                }
                QueueActions::JumpToCurrent => {
                    if let Some(idx) = ctx
                        .status
                        .songid
                        .and_then(|id| self.queue.items.iter().position(|song| song.id == id))
                    {
                        let scrolloff = if self.queue.state.get_selected() == Some(idx) {
                            usize::MAX
                        } else {
                            ctx.config.scrolloff
                        };
                        self.queue.select_idx(idx, scrolloff);
                        ctx.render()?;
                    } else {
                        status_info!("No song is currently playing");
                    }
                }
                QueueActions::Shuffle if !self.queue.marked().is_empty() => {
                    for range in self.queue.marked().ranges().rev() {
                        ctx.command(move |client| {
                            client.shuffle(Some(range.into()))?;
                            Ok(())
                        });
                    }
                    status_info!("Shuffled selected songs");
                }
                QueueActions::Shuffle => {
                    ctx.command(move |client| {
                        client.shuffle(None)?;
                        Ok(())
                    });
                    status_info!("Shuffled the queue");
                }
                QueueActions::SortByColumn(idx) => {
                    QueueHeaderPane::sort_by_column(*idx, ctx)?;
                    ctx.render()?;
                }
                QueueActions::Unused => {}
            }
        } else if let Some(action) = event.claim_common().map(|v| v.to_owned()) {
            match action {
                CommonAction::Up => {
                    self.queue
                        .prev(ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::Down => {
                    self.queue
                        .next(ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::MoveUp if !self.queue.marked().is_empty() => {
                    self.queue.state.finish_range_selection();
                    if self.queue.marked().first() == Some(&0) {
                        return Ok(());
                    }

                    let ranges = self.queue.marked().ranges().collect_vec();
                    for range in ranges {
                        for idx in range.clone() {
                            let new_idx = idx.saturating_sub(1);
                            self.queue.items.swap(idx, new_idx);
                        }

                        let new_start_idx = range.start().saturating_sub(1);
                        ctx.command(move |client| {
                            client.move_in_queue(
                                range.into(),
                                QueuePosition::Absolute(new_start_idx),
                            )?;
                            Ok(())
                        });
                    }

                    if let Some(start) = self.queue.marked().first() {
                        let new_idx = start.saturating_sub(1);
                        self.queue.select_idx(new_idx, ctx.config.scrolloff);
                    }

                    let marked = self.queue.marked_mut();
                    *marked = marked.iter().map(|i| i.saturating_sub(1)).collect();

                    ctx.render()?;
                }
                CommonAction::MoveDown if !self.queue.marked().is_empty() => {
                    self.queue.state.finish_range_selection();
                    if (self.queue.marked().last()).is_some_and(|last| last + 1 >= self.queue.len())
                    {
                        return Ok(());
                    }

                    let ranges = self.queue.marked().ranges().rev().collect_vec();
                    for range in ranges {
                        for idx in range.clone().rev() {
                            let new_idx = idx.saturating_add(1);
                            self.queue.items.swap(idx, new_idx);
                        }

                        let new_start_idx = range.start().saturating_add(1);
                        ctx.command(move |client| {
                            client.move_in_queue(
                                range.into(),
                                QueuePosition::Absolute(new_start_idx),
                            )?;
                            Ok(())
                        });
                    }

                    if let Some(start) = self.queue.marked().last() {
                        let new_idx = start.saturating_add(1);
                        self.queue.select_idx(new_idx, ctx.config.scrolloff);
                    }

                    let marked = self.queue.marked_mut();
                    *marked = marked.iter().map(|i| i.saturating_add(1)).collect();

                    ctx.render()?;
                }
                CommonAction::MoveUp => {
                    let Some((idx, selected)) = self.queue.selected_with_idx() else {
                        return Ok(());
                    };

                    let new_idx = idx.saturating_sub(1);
                    let id = selected.id;
                    ctx.command(move |client| {
                        client.move_id(id, QueuePosition::Absolute(new_idx))?;
                        Ok(())
                    });
                    self.queue.select_idx(new_idx, ctx.config.scrolloff);
                    self.queue.items.swap(idx, new_idx);
                    ctx.render()?;
                }
                CommonAction::MoveDown => {
                    let Some((idx, selected)) = self.queue.selected_with_idx() else {
                        return Ok(());
                    };

                    let new_idx = (idx + 1).min(self.queue.len() - 1);
                    let id = selected.id;
                    ctx.command(move |client| {
                        client.move_id(id, QueuePosition::Absolute(new_idx))?;
                        Ok(())
                    });
                    self.queue.select_idx(new_idx, ctx.config.scrolloff);
                    self.queue.items.swap(idx, new_idx);
                    ctx.render()?;
                }
                CommonAction::DownHalf => {
                    self.queue.next_half_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::UpHalf => {
                    self.queue.prev_half_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::PageDown => {
                    self.queue.next_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::PageUp => {
                    self.queue.prev_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.queue.last();

                    ctx.render()?;
                }
                CommonAction::Top => {
                    self.queue.first();

                    ctx.render()?;
                }
                CommonAction::Right => {}
                CommonAction::Left => {}
                CommonAction::EnterSearch => {
                    ctx.input.insert_mode(self.queue.filter_buffer_id);
                    ctx.input.clear_buffer(self.queue.filter_buffer_id);
                    self.queue.set_filter_active(true);

                    ctx.render()?;
                }
                CommonAction::NextResult => {
                    self.queue
                        .jump_next_matching(self.column_formats.as_slice(), ctx);

                    ctx.render()?;
                }
                CommonAction::PreviousResult => {
                    self.queue
                        .jump_previous_matching(self.column_formats.as_slice(), ctx);

                    ctx.render()?;
                }
                CommonAction::Select => {
                    if self.queue.selected().is_some() {
                        self.queue.toggle_mark_selected();
                        ctx.render()?;
                    }
                }
                CommonAction::SelectRange => {
                    self.queue.state.toggle_range_selection();
                    ctx.render()?;
                }
                CommonAction::InvertSelection => {
                    self.queue.invert_marked();

                    ctx.render()?;
                }
                CommonAction::Close if !self.queue.marked().is_empty() => {
                    self.queue.marked_mut().clear();
                    ctx.render()?;
                }
                CommonAction::AddOptions {
                    kind: AddKind::Action(options),
                } => {
                    let enqueue = self.enqueue_items(options.all);

                    if !enqueue.is_empty() {
                        Client::resolve_and_enqueue(
                            ctx,
                            enqueue,
                            options.position,
                            AutoplayKind::None,
                            None,
                            None,
                        );
                        self.queue.marked_mut().clear();
                    }
                }
                CommonAction::AddOptions {
                    kind: AddKind::Modal(items),
                } => {
                    let opts = items
                        .into_iter()
                        .map(|(label, mut opts)| {
                            opts.autoplay = AutoplayKind::None;
                            (label, opts, (self.enqueue_items(opts.all), None))
                        })
                        .collect_vec();

                    modal!(ctx, create_add_modal(opts, ctx));
                    self.queue.marked_mut().clear();
                }
                CommonAction::ShowInfo if !self.queue.marked().is_empty() => {
                    modal!(
                        ctx,
                        InfoListModal::for_selection(
                            crate::ui::modals::info_list_modal::KeyValues::from_songs(
                                self.queue.marked_items()
                            )
                        )
                    );
                }
                CommonAction::ShowInfo => {
                    if let Some(selected_song) = self.queue.selected() {
                        modal!(ctx, InfoListModal::for_song(selected_song));
                    } else {
                        status_error!("No song selected");
                    }
                }
                CommonAction::Delete => {}
                CommonAction::Rename => {}
                CommonAction::Close => {}
                CommonAction::FocusInput => {}
                // The queue has its own binding to play a song.
                CommonAction::Confirm => {}
                CommonAction::PaneDown => {}
                CommonAction::PaneUp => {}
                CommonAction::PaneRight => {}
                CommonAction::PaneLeft => {}
                CommonAction::ContextMenu => {
                    self.open_context_menu(ctx);
                }
                CommonAction::AddToLikedSongs { current: true } => event.abandon(),
                action @ (CommonAction::AddToLikedSongs { current: false }
                | CommonAction::ToggleLikedSongs) => {
                    let paths = self.files(false);
                    update_selected_liked_songs(
                        ctx,
                        move |_| Ok(paths),
                        matches!(action, CommonAction::ToggleLikedSongs),
                    );
                }
                CommonAction::Sort { .. } | CommonAction::ReverseSort => {
                    status_warn!("{}", crate::ui::browser::SORT_UNAVAILABLE_MSG);
                }
                CommonAction::Rate {
                    kind: RateKind::Value(value),
                    current: false,
                    min_rating: _,
                    max_rating: _,
                } => {
                    let items = self.enqueue_items(false);
                    ctx.command(move |client| {
                        client.set_sticker_multiple(RATING_STICKER, value.to_string(), items)?;
                        Ok(())
                    });
                }
                CommonAction::Rate {
                    kind:
                        RateKind::Modal {
                            values,
                            custom,
                            like,
                        },
                    current: false,
                    min_rating,
                    max_rating,
                } => {
                    let items = self.enqueue_items(false);
                    modal!(
                        ctx,
                        create_rating_modal(
                            items,
                            values.as_slice(),
                            min_rating,
                            max_rating,
                            custom,
                            like,
                            ctx
                        )
                    );
                }
                CommonAction::Rate {
                    kind: RateKind::Like(),
                    current: false,
                    ..
                } => {
                    let items = self.enqueue_items(false);
                    ctx.command(move |client| {
                        client.set_sticker_multiple(LIKE_STICKER, "2".to_string(), items)?;
                        Ok(())
                    });
                }
                CommonAction::Rate {
                    kind: RateKind::Neutral(),
                    current: false,
                    ..
                } => {
                    let items = self.enqueue_items(false);
                    ctx.command(move |client| {
                        client.set_sticker_multiple(LIKE_STICKER, "1".to_string(), items)?;
                        Ok(())
                    });
                }
                CommonAction::Rate {
                    kind: RateKind::Dislike(),
                    current: false,
                    ..
                } => {
                    let items = self.enqueue_items(false);
                    ctx.command(move |client| {
                        client.set_sticker_multiple(LIKE_STICKER, "0".to_string(), items)?;
                        Ok(())
                    });
                }
                CommonAction::Rate {
                    kind: _,
                    current: true,
                    min_rating: _,
                    max_rating: _,
                } => {
                    event.abandon();
                }
                CommonAction::Save {
                    kind:
                        SaveKind::Playlist {
                            name,
                            all,
                            duplicates_strategy,
                        },
                } => {
                    let song_paths: Vec<String> = self.files(all);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to save");
                        return Ok(());
                    }

                    add_to_playlist_or_show_modal(
                        name,
                        |_| Ok(song_paths),
                        duplicates_strategy,
                        ctx,
                    );
                }
                CommonAction::Save {
                    kind:
                        SaveKind::Modal {
                            all,
                            duplicates_strategy,
                        },
                } => {
                    let song_paths: Vec<String> = self.files(all);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to save");
                        return Ok(());
                    }
                    open_save_modal(|_| Ok(song_paths), None, duplicates_strategy, ctx);
                }
                CommonAction::DeleteFromPlaylist {
                    kind:
                        DeleteKind::Playlist {
                            name,
                            all,
                            confirmation,
                        },
                } => {
                    let song_paths: HashSet<String> = self.files(all);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to delete");
                        return Ok(());
                    }

                    delete_from_playlist_or_show_confirmation(
                        name,
                        |_| Ok(song_paths),
                        confirmation,
                        ctx,
                    );
                }
                CommonAction::DeleteFromPlaylist {
                    kind: DeleteKind::Modal { all, confirmation },
                } => {
                    let song_paths: HashSet<String> = self.files(all);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to delete");
                        return Ok(());
                    }

                    open_delete_modal(|_| Ok(song_paths), confirmation, ctx);
                }
            }
        } else if let Some(action) = event.claim_global() {
            match action {
                GlobalAction::ExternalCommand { command, .. } => {
                    let songs =
                        create_env(ctx, self.items(false).map(|(_, song)| song.file.as_str()));
                    run_external(command.clone(), songs);
                }
                _ => {
                    event.abandon();
                }
            }
        }

        Ok(())
    }
}

impl QueuePane {
    fn scrollbar_area(&self) -> Option<Rect> {
        let area = self.areas[Areas::Scrollbar];
        if area.width > 0 { Some(area) } else { None }
    }
}

#[derive(Default)]
struct QueueRow {
    cell_style: Option<Style>,
    underlined: bool,
}

impl QueueRow {
    fn into_row<'a>(self, cells: impl Iterator<Item = Line<'a>>) -> Row<'a> {
        let mut row = if let Some(style) = self.cell_style {
            Row::new(cells.map(|column| column.patch_style(style))).style(style)
        } else {
            Row::new(cells)
        };

        if self.underlined {
            row = row.style(self.cell_style.unwrap_or_default().underlined());
        }

        row
    }
}

#[cfg(test)]
mod selection_info_tests {
    use super::*;
    use crate::{
        AppEvent,
        tests::fixtures::{app_event_channel, ctx},
        ui::UiAppEvent,
    };
    use crossbeam::channel::{Receiver, Sender};
    use rstest::rstest;
    use std::sync::Arc;

    #[rstest]
    fn refreshing_queue_keeps_marks_on_surviving_song_ids(mut ctx: Ctx) {
        ctx.queue = (1..=5)
            .map(|id| Song {
                id,
                file: "same-track.flac".into(),
                ..Song::default()
            })
            .collect();
        let mut pane = QueuePane::new(&ctx);
        pane.queue.select_idx(3, 0);
        pane.queue.state.mark(1);
        pane.queue.state.mark(3);
        pane.queue.state.mark(4);

        ctx.queue.retain(|song| (2..=4).contains(&song.id));
        ctx.queue.reverse();
        pane.on_event(&mut UiEvent::QueueChanged, true, &ctx)
            .expect("refresh queue");

        assert_eq!(pane.queue.selected().map(|song| song.id), Some(4));
        assert_eq!(
            pane.items(false).map(|(_, song)| song.id).collect_vec(),
            [4, 2]
        );
    }

    #[rstest]
    fn an_active_filter_stays_inside_a_pane_without_rows(ctx: Ctx) {
        let mut pane = QueuePane::new(&ctx);
        pane.queue.set_filter_active(true);
        for height in 0..3 {
            let area = Rect::new(2, 1, 20, height);
            pane.calculate_areas(area, &ctx).expect("areas");
            let (filter, table) = (pane.areas[Areas::FilterArea], pane.areas[Areas::Table]);
            assert_eq!(filter.height + table.height, height);
            assert!(filter.bottom() <= area.bottom());
        }
    }

    #[rstest]
    #[case(false, 3)]
    #[case(true, 3)]
    #[case(true, 5)]
    fn album_separators_use_album_artists(
        mut ctx: Ctx,
        #[case] enabled: bool,
        #[case] height: u16,
    ) {
        let config = Arc::make_mut(&mut ctx.config);
        config.theme.scrollbar = None;
        config.theme.song_table_album_separator = if enabled {
            AlbumSeparator::Underline
        } else {
            AlbumSeparator::None
        };
        ctx.queue = [
            ("Shared", "First"),
            ("Shared", "First"),
            ("Shared", "Second"),
            ("Other", "Second"),
            ("Other", "Second"),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (album, artist))| Song {
            id: index as u32,
            metadata: std::collections::HashMap::from([
                ("artist".into(), artist.into()),
                ("album".into(), album.into()),
                ("albumartist".into(), artist.into()),
            ]),
            ..Song::default()
        })
        .collect();
        let mut pane = QueuePane::new(&ctx);
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, height))
            .expect("terminal");
        terminal
            .draw(|frame| pane.render(frame, frame.area(), &ctx).expect("queue"))
            .expect("draw");
        for row in 0..height {
            let underline = terminal.backend().buffer()[(0, row)]
                .modifier
                .contains(ratatui::style::Modifier::UNDERLINED);
            assert_eq!(underline, enabled && matches!(row, 1 | 2), "row {row}");
        }
    }

    #[rstest]
    fn marked_queue_songs_show_combined_info(
        mut ctx: Ctx,
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
    ) {
        ctx.app_event_sender = app_event_channel.0.clone();
        ctx.queue = (0..3)
            .map(|i| Song {
                file: format!("queue-{i}.flac"),
                duration: Some(std::time::Duration::from_secs(60)),
                ..Song::default()
            })
            .collect();
        let mut pane = QueuePane::new(&ctx);
        pane.queue.state.mark(1);
        pane.queue.state.mark(2);
        let mut action: ActionEvent = Arc::new(vec![CommonAction::ShowInfo.into()]).into();
        pane.handle_action(&mut action, &mut ctx)
            .expect("queue selection info");
        let mut modal = app_event_channel
            .1
            .try_iter()
            .find_map(|event| match event {
                AppEvent::UiEvent(UiAppEvent::Modal(modal)) => Some(modal),
                _ => None,
            })
            .expect("summary modal");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("render summary"))
            .expect("draw");
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Selection info"));
        assert!(text.contains("2:00"));
        assert!(!text.contains("queue-0"));
    }
}
