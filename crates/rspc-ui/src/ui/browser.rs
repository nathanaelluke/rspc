use anyhow::Result;
use enum_map::EnumMap;
use itertools::Itertools;
use ratatui::{prelude::Rect, widgets::ListState};

use crate::{
    MpdQueryResult,
    config::{
        keys::{
            CommonAction, GlobalAction,
            actions::{AddKind, AutoplayKind, DeleteKind, Position, RateKind, SaveKind},
        },
        sort_mode::{SongSort, SongSortKey},
    },
    ctx::{Ctx, LIKE_STICKER, RATING_STICKER},
    mpd::{client::Client, commands::Song, mpd_client::MpdClient},
    shared::{
        keys::ActionEvent,
        macros::{modal, status_info, status_warn},
        mouse_event::{MouseEvent, MouseEventKind, calculate_scrollbar_position},
        mpd_client_ext::{Enqueue, MpdClientExt, MpdDelete},
        mpd_query::EXTERNAL_COMMAND,
    },
    ui::{
        dirstack::{DirStack, DirStackItem},
        input::InputResultEvent,
        modals::{
            confirm_modal::{Action, ConfirmModal},
            info_list_modal::{InfoListModal, KeyValues},
            input_modal::InputModal,
            menu::{
                add_saved_library_actions, add_song_collection_actions,
                add_to_playlist_or_show_modal, create_add_modal, create_rating_modal,
                delete_from_playlist_or_show_confirmation, modal::MenuModal, open_delete_modal,
                open_save_modal, song_sort_modal, update_selected_liked_songs,
            },
        },
        panes::Pane,
        widgets::browser::BrowserArea,
    },
};

pub const SORT_UNAVAILABLE_MSG: &str = "Open a playlist or album to sort its songs";

#[derive(Debug, Clone, Copy)]
pub enum MoveDirection {
    Up,
    Down,
}

pub(in crate::ui) trait BrowserPane<T>: Pane
where
    T: DirStackItem + std::fmt::Debug + Clone + Send + Sync + 'static,
{
    fn stack(&self) -> &DirStack<T, ListState>;
    fn stack_mut(&mut self) -> &mut DirStack<T, ListState>;
    fn sort_context(&self) -> Option<String> {
        None
    }
    fn preview_sort_context(&self) -> Option<String> {
        None
    }

    fn restore_sort(&mut self, ctx: &Ctx) {
        let revision = ctx.collection_sorts.borrow().revision();
        let ignore_the = ctx.config.browser_song_sort.ignore_leading_the;
        if !self.stack().current().is_sort_current(revision, ignore_the) {
            if let Some(context) = self.sort_context() {
                let sort = ctx.collection_sorts.borrow().get(&context);
                self.stack_mut()
                    .current_mut()
                    .sort_songs(sort, ctx.config.scrolloff, ignore_the);
            }
            self.stack_mut()
                .current_mut()
                .mark_sort_state(revision, ignore_the);
        }
        if self
            .stack()
            .next()
            .is_some_and(|preview| !preview.is_sort_current(revision, ignore_the))
        {
            if let Some(context) = self.preview_sort_context() {
                let sort = ctx.collection_sorts.borrow().get(&context);
                if let Some(preview) = self.stack_mut().next_mut() {
                    preview.sort_songs(sort, ctx.config.scrolloff, ignore_the);
                }
            }
            if let Some(preview) = self.stack_mut().next_mut() {
                preview.mark_sort_state(revision, ignore_the);
            }
        }
    }

    fn change_sort(&mut self, by: Option<SongSortKey>, ctx: &Ctx) -> Result<()> {
        let Some(context) = self.sort_context() else {
            status_warn!("{SORT_UNAVAILABLE_MSG}");
            return Ok(());
        };
        if by == Some(SongSortKey::Recent)
            && self.stack().current().loaded
            && !self.stack().current().items.is_empty()
            && self
                .stack()
                .current()
                .items
                .iter()
                .all(|item| item.as_song().is_none_or(|song| song.added.is_none()))
        {
            status_warn!("Addition dates are unavailable for these songs");
            return Ok(());
        }
        let mut sorts = ctx.collection_sorts.borrow_mut();
        let sort = by.map_or_else(
            || {
                let mut sort = sorts.get(&context);
                sort.reverse = !sort.reverse;
                sort
            },
            SongSort::new,
        );
        sorts.set(&context, sort)?;
        drop(sorts);
        self.restore_sort(ctx);
        if let Some(by) = by {
            status_info!("Songs sorted by {by}");
        } else {
            status_info!("Song sort direction reversed");
        }
        ctx.render()?;
        Ok(())
    }
    fn browser_areas(&self) -> EnumMap<BrowserArea, Rect>;
    fn scrollbar_area(&self) -> Option<Rect> {
        let scrollbar = self.browser_areas()[BrowserArea::Scrollbar];
        (scrollbar.width > 0).then_some(scrollbar)
    }
    fn open(&mut self, autoplay: bool, ctx: &Ctx) -> Result<()> {
        let Some(selected) = self.stack().current().selected() else {
            log::error!("Failed to move deeper inside dir. Current value is None");
            return Ok(());
        };

        if selected.is_file() {
            let (items, hovered_song_idx) = self.enqueue(
                self.stack()
                    .current()
                    .items
                    .iter()
                    // Only add songs here in case the directory contains combination of
                    // directories, playlists and songs to be able to use autoplay from the
                    // hovered song properly.
                    .filter(|item| item.is_file()),
            );
            if !items.is_empty() {
                let (position, autoplay) = if autoplay {
                    (Position::Replace, AutoplayKind::Hovered)
                } else {
                    (Position::EndOfQueue, AutoplayKind::None)
                };

                Client::resolve_and_enqueue(ctx, items, position, autoplay, None, hovered_song_idx);
            }
        } else {
            self.stack_mut().enter();
            ctx.render()?;
        }

        Ok(())
    }
    fn list_songs_in_item(
        &self,
        item: T,
    ) -> impl FnOnce(&mut Client<'_>) -> Result<Vec<Song>> + Send + Sync + Clone + 'static;
    fn list_songs_in_items(
        &self,
        all: bool,
    ) -> impl FnOnce(&mut Client<'_>) -> Result<Vec<Song>> + Send + Sync + Clone + 'static {
        let list_songs_fns = self
            .items(all)
            .map(|(_, item)| self.list_songs_in_item(item.to_owned()))
            .collect_vec();
        |client| {
            let song_paths: Vec<_> = list_songs_fns
                .into_iter()
                .map(|cb| -> Result<_> { cb(client) })
                .collect::<Result<Vec<Vec<_>>>>()?
                .into_iter()
                .flatten()
                .collect();

            Ok(song_paths)
        }
    }
    fn fetch_data(&self, selected: &T, ctx: &Ctx) -> Result<()>;
    fn fetch_data_internal(&mut self, ctx: &Ctx) -> Result<()> {
        // An empty response is a completed directory, not another cache miss.
        if self.stack().next().is_none_or(|dir| !dir.loaded)
            && let Some(selected) = self.stack().current().selected()
            && !selected.is_file()
        {
            self.fetch_data(selected, ctx)
        } else {
            Ok(())
        }
    }
    fn enqueue<'a>(&self, items: impl Iterator<Item = &'a T>) -> (Vec<Enqueue>, Option<usize>) {
        self.enqueue_cached(items)
    }

    fn enqueue_cached<'a>(
        &self,
        items: impl Iterator<Item = &'a T>,
    ) -> (Vec<Enqueue>, Option<usize>) {
        let hovered = self.stack().current().selected();
        let mut hovered_idx = None;
        let items = items
            .flat_map(|item| self.stack().walk(item))
            .enumerate()
            .map(|(idx, item)| {
                // The same song can be listed more than once.
                if hovered.is_some_and(|hovered| std::ptr::eq(hovered, item)) {
                    hovered_idx = Some(idx);
                }
                Enqueue::File {
                    path: item.as_path().to_owned(),
                }
            })
            .collect();

        (items, hovered_idx)
    }
    fn info_target(
        &self,
        _item: &T,
    ) -> Option<(crate::mpd::commands::library::SelectionKind, String)> {
        None
    }

    fn library_targets(
        &self,
        item: &T,
    ) -> Vec<(crate::mpd::commands::library::SelectionKind, String)> {
        item.as_song()
            .map(|song| {
                (
                    crate::mpd::commands::library::SelectionKind::Track,
                    song.file.clone(),
                )
            })
            .or_else(|| self.info_target(item))
            .into_iter()
            .collect()
    }

    fn cached_info(&self, item: &T) -> Option<KeyValues> {
        self.cached_song_info(item)
    }

    fn cached_song_info(&self, item: &T) -> Option<KeyValues> {
        let dir = self
            .stack()
            .get(&self.stack().path().join(item.as_path()))?;
        (dir.loaded && dir.items.iter().all(DirStackItem::is_file))
            .then(|| KeyValues::from_songs(dir.items.iter().filter_map(DirStackItem::as_song)))
    }

    fn show_info(&self, item: &T, ctx: &Ctx) -> Result<()> {
        if let Some(song) = item.as_song() {
            modal!(ctx, InfoListModal::for_song(song));
        } else if let Some(items) = self.cached_info(item) {
            modal!(ctx, InfoListModal::for_selection(items));
        } else if let Some((kind, value)) = self.info_target(item)
            && ctx.supports_selection_info()
        {
            modal!(
                ctx,
                InfoListModal::loading(move |client| Ok(client
                    .selection_info(kind, &value)?
                    .into()))
            );
        } else {
            let songs = self.list_songs_in_item(item.clone());
            modal!(
                ctx,
                InfoListModal::loading(move |client| Ok(songs(client)?.into()))
            );
        }
        Ok(())
    }

    fn initial_playlist_name(&self, all: bool) -> Option<String> {
        if all {
            return self.stack().path().current_dir().map(|v| v.to_owned());
        }

        if !self.stack().current().marked().is_empty() {
            None
        } else if let Some(selected) = self.stack().current().selected()
            && !selected.is_file()
        {
            Some(selected.as_path().to_owned())
        } else {
            None
        }
    }

    fn delete<'a>(&self, _items: impl Iterator<Item = (usize, &'a T)>) -> Vec<MpdDelete> {
        Vec::new()
    }

    fn can_rename(&self, _item: &T) -> bool {
        false
    }
    fn rename(_item: &T, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }
    fn move_selected(&mut self, _direction: MoveDirection, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        let song_format = ctx.config.theme.browser_song_format.0.as_slice();
        match kind {
            InputResultEvent::Push => {
                self.stack_mut()
                    .current_mut()
                    .jump_first_matching(song_format, ctx);
                self.stack_mut()
                    .current_mut()
                    .recalculate_matched_items(song_format, ctx);
                self.fetch_data_internal(ctx)?;
            }
            InputResultEvent::Pop => {
                self.stack_mut()
                    .current_mut()
                    .recalculate_matched_items(song_format, ctx);
            }
            InputResultEvent::Confirm | InputResultEvent::NoChange => {}
            InputResultEvent::Cancel => {
                self.stack_mut().current_mut().set_filter_active(false);
                ctx.input
                    .clear_buffer(self.stack().current().filter_buffer_id);
                self.fetch_data_internal(ctx)?;
            }
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_global_action(&mut self, event: &mut ActionEvent, ctx: &Ctx) -> Result<()> {
        let Some(action) = event.claim_global() else {
            return Ok(());
        };

        match &action {
            GlobalAction::ExternalCommand { command, .. } if self.items(false).next().is_some() => {
                let songs = self.list_songs_in_items(false);
                let command = std::sync::Arc::clone(command);
                ctx.query().id(EXTERNAL_COMMAND).query(move |client| {
                    Ok(MpdQueryResult::ExternalCommand(command, songs(client)?))
                });
            }
            GlobalAction::ExternalCommand { .. } => {}
            _ => {
                event.abandon();
            }
        }

        Ok(())
    }

    /// checks if a mouse click is on the scrollbar area and also handles
    /// scrollbar interactions
    fn handle_scrollbar_interaction(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<bool> {
        let Some(scrollbar_area) = self.scrollbar_area() else {
            return Ok(false);
        };

        if !matches!(
            event.kind,
            MouseEventKind::LeftClick | MouseEventKind::Drag { .. }
        ) {
            return Ok(false);
        }

        if let Some(perc) = calculate_scrollbar_position(event, scrollbar_area) {
            let selected = self.stack().current().state.get_selected();
            self.stack_mut()
                .current_mut()
                .scroll_to(perc, ctx.config.scrolloff);
            if selected != self.stack().current().state.get_selected() {
                self.fetch_data_internal(ctx)?;
            }
            ctx.render()?;
            return Ok(true);
        }

        Ok(false)
    }

    fn handle_mouse_action(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        self.restore_sort(ctx);
        if self.handle_scrollbar_interaction(event, ctx)? {
            return Ok(());
        }

        let areas = self.browser_areas();
        let prev_area = areas[BrowserArea::Previous];
        let current_area = areas[BrowserArea::Current];
        let preview_area = areas[BrowserArea::Preview];

        let position = event.into();
        match event.kind {
            MouseEventKind::LeftClick | MouseEventKind::DoubleClick
                if prev_area.contains(position) =>
            {
                let clicked_row: usize = event.y.saturating_sub(prev_area.y).into();
                if let Some(prev_stack) = self.stack_mut().previous_mut() {
                    if let Some(idx_to_select) = prev_stack.state.get_at_rendered_row(clicked_row) {
                        prev_stack.select_idx(idx_to_select, ctx.config.scrolloff);
                    }
                    self.stack_mut().leave();
                    self.fetch_data_internal(ctx)?;
                }
            }
            MouseEventKind::DoubleClick if current_area.contains(position) => {
                let clicked_row: usize = event.y.saturating_sub(current_area.y).into();

                if self
                    .stack()
                    .current()
                    .state
                    .get_at_rendered_row(clicked_row)
                    .is_some()
                {
                    self.open(false, ctx)?;
                    self.fetch_data_internal(ctx)?;
                }
            }
            MouseEventKind::MiddleClick if current_area.contains(position) => {
                let clicked_row: usize = event.y.saturating_sub(current_area.y).into();

                if let Some(idx_to_select) = self
                    .stack()
                    .current()
                    .state
                    .get_at_rendered_row(clicked_row)
                {
                    self.stack_mut()
                        .current_mut()
                        .select_idx(idx_to_select, ctx.config.scrolloff);
                    if let Some(item) = self.stack().current().selected() {
                        let (items, _) = self.enqueue(std::iter::once(item));
                        if !items.is_empty() {
                            ctx.command(move |client| {
                                client.enqueue_multiple(items, None, None, false)?;
                                Ok(())
                            });
                        }
                    }

                    self.fetch_data_internal(ctx)?;
                }
            }
            MouseEventKind::LeftClick if current_area.contains(position) => {
                let clicked_row: usize = event.y.saturating_sub(current_area.y).into();

                if let Some(idx_to_select) = self
                    .stack()
                    .current()
                    .state
                    .get_at_rendered_row(clicked_row)
                {
                    self.stack_mut()
                        .current_mut()
                        .select_idx(idx_to_select, ctx.config.scrolloff);
                    self.fetch_data_internal(ctx)?;
                }
            }
            MouseEventKind::LeftClick | MouseEventKind::DoubleClick
                if preview_area.contains(position) =>
            {
                let clicked_row: usize = event.y.saturating_sub(preview_area.y).into();
                // Offset does not need to be accounted for since it is always
                // scrolled all the way to the top when going
                // deeper
                let idx_to_select = self
                    .stack()
                    .next_dir_items()
                    .filter(|preview| clicked_row < preview.len())
                    .map_or(0, |_| clicked_row);
                let previews_dir = self
                    .stack()
                    .current()
                    .selected()
                    .is_some_and(|item| !item.is_file());

                self.open(false, ctx)?;
                if previews_dir {
                    self.stack_mut().current_mut().select_idx(idx_to_select, 0);
                }

                self.fetch_data_internal(ctx)?;
            }
            MouseEventKind::ScrollUp if current_area.contains(position) => {
                self.stack_mut()
                    .current_mut()
                    .scroll_up(ctx.config.scroll_amount, ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            MouseEventKind::ScrollDown if current_area.contains(position) => {
                self.stack_mut()
                    .current_mut()
                    .scroll_down(ctx.config.scroll_amount, ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            MouseEventKind::RightClick => {
                let clicked_row: usize = event.y.saturating_sub(current_area.y).into();

                if current_area.contains(position)
                    && let Some(idx_to_select) = self
                        .stack()
                        .current()
                        .state
                        .get_at_rendered_row(clicked_row)
                {
                    self.stack_mut()
                        .current_mut()
                        .select_idx(idx_to_select, ctx.config.scrolloff);
                    self.fetch_data_internal(ctx)?;
                }

                self.open_context_menu(ctx)?;
            }
            _ => {}
        }

        Ok(())
    }

    fn handle_common_action(&mut self, event: &mut ActionEvent, ctx: &Ctx) -> Result<()> {
        self.restore_sort(ctx);
        let Some(action) = event.claim_common() else {
            return Ok(());
        };
        let config = &ctx.config;

        match action.to_owned() {
            CommonAction::AddToLikedSongs { current: true } => event.abandon(),
            action @ (CommonAction::AddToLikedSongs { current: false }
            | CommonAction::ToggleLikedSongs) => {
                let songs = self.list_songs_in_items(false);
                update_selected_liked_songs(
                    ctx,
                    move |client| Ok(songs(client)?.into_iter().map(|song| song.file).collect()),
                    matches!(action, CommonAction::ToggleLikedSongs),
                );
            }
            CommonAction::Sort { by } => self.change_sort(Some(by), ctx)?,
            CommonAction::ReverseSort => self.change_sort(None, ctx)?,
            CommonAction::Up => {
                self.stack_mut()
                    .current_mut()
                    .prev(config.scrolloff, config.wrap_navigation);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::Down => {
                self.stack_mut()
                    .current_mut()
                    .next(config.scrolloff, config.wrap_navigation);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::MoveUp => {
                self.stack_mut()
                    .current_mut()
                    .state
                    .finish_range_selection();
                self.move_selected(MoveDirection::Up, ctx)?;
            }
            CommonAction::MoveDown => {
                self.stack_mut()
                    .current_mut()
                    .state
                    .finish_range_selection();
                self.move_selected(MoveDirection::Down, ctx)?;
            }
            CommonAction::DownHalf => {
                self.stack_mut()
                    .current_mut()
                    .next_half_viewport(ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::UpHalf => {
                self.stack_mut()
                    .current_mut()
                    .prev_half_viewport(ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::PageUp => {
                self.stack_mut()
                    .current_mut()
                    .prev_viewport(ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::PageDown => {
                self.stack_mut()
                    .current_mut()
                    .next_viewport(ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::Bottom => {
                self.stack_mut().current_mut().last();
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::Top => {
                self.stack_mut().current_mut().first();
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::Right => {
                self.open(false, ctx)?;
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::Left => {
                self.stack_mut().leave();
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::EnterSearch => {
                ctx.input
                    .insert_mode(self.stack().current().filter_buffer_id);
                ctx.input
                    .clear_buffer(self.stack().current().filter_buffer_id);
                self.stack_mut().current_mut().set_filter_active(true);
                ctx.render()?;
            }
            CommonAction::NextResult => {
                self.stack_mut()
                    .current_mut()
                    .jump_next_matching(ctx.config.theme.browser_song_format.0.as_slice(), ctx);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::PreviousResult => {
                self.stack_mut()
                    .current_mut()
                    .jump_previous_matching(ctx.config.theme.browser_song_format.0.as_slice(), ctx);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::InvertSelection => {
                self.stack_mut().current_mut().invert_marked();

                ctx.render()?;
            }
            CommonAction::Select => {
                self.stack_mut().current_mut().toggle_mark_selected();
                ctx.render()?;
            }
            CommonAction::SelectRange => {
                self.stack_mut()
                    .current_mut()
                    .state
                    .toggle_range_selection();
                ctx.render()?;
            }
            CommonAction::Close if !self.stack().current().marked().is_empty() => {
                self.stack_mut().current_mut().marked_mut().clear();
                ctx.render()?;
            }
            CommonAction::Delete => {
                let items = self.delete_items(false);
                if !items.is_empty() {
                    let len = items.len();
                    modal!(
                        ctx,
                        ConfirmModal::builder()
                            .ctx(ctx)
                            .message(vec![
                                format!("Are you sure you want to delete {len} items?"),
                                "This action cannot be undone.".into()
                            ])
                            .action(Action::Single {
                                confirm_label: Some("Delete"),
                                cancel_label: None,
                                on_confirm: Box::new(move |ctx| {
                                    ctx.command(move |client| {
                                        client.delete_multiple(items)?;
                                        status_info!("Deleted {len} items");
                                        Ok(())
                                    });
                                    Ok(())
                                }),
                            })
                            .size((45, 6))
                            .build()
                    );
                    self.stack_mut().current_mut().marked_mut().clear();
                }
            }
            CommonAction::Rename => {
                if let Some(item) = self.stack().current().selected() {
                    Self::rename(item, ctx)?;
                }
            }
            CommonAction::Confirm if self.stack().current().marked().is_empty() => {
                self.open(true, ctx)?;
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            CommonAction::ShowInfo if !self.stack().current().marked().is_empty() => {
                let items = self.stack().current().marked_items().collect_vec();
                if items.iter().all(|item| item.is_file()) {
                    modal!(
                        ctx,
                        InfoListModal::for_selection(KeyValues::from_songs(
                            items.into_iter().filter_map(|item| item.as_song())
                        ))
                    );
                } else {
                    let songs = self.list_songs_in_items(false);
                    modal!(
                        ctx,
                        InfoListModal::loading(move |client| Ok(songs(client)?.into()))
                    );
                }
            }
            CommonAction::ShowInfo => {
                if let Some(item) = self.stack().current().selected() {
                    self.show_info(item, ctx)?;
                }
            }
            CommonAction::Confirm
            | CommonAction::FocusInput
            | CommonAction::Close
            | CommonAction::PaneDown
            | CommonAction::PaneUp
            | CommonAction::PaneRight
            | CommonAction::PaneLeft => {}
            CommonAction::AddOptions {
                kind: AddKind::Action(options),
            } => {
                let (enqueue, hovered_idx) = self.enqueue_items(options.all);
                if !enqueue.is_empty() {
                    let current_song_idx = ctx.find_current_song_in_queue().map(|(i, _)| i);

                    Client::resolve_and_enqueue(
                        ctx,
                        enqueue,
                        options.position,
                        options.autoplay,
                        current_song_idx,
                        hovered_idx,
                    );
                }
            }
            CommonAction::AddOptions {
                kind: AddKind::Modal(items),
            } => {
                let opts = items
                    .iter()
                    .map(|(label, opts)| {
                        let enqueue = self.enqueue_items(opts.all);
                        (label.to_owned(), *opts, enqueue)
                    })
                    .collect_vec();

                modal!(ctx, create_add_modal(opts, ctx));
            }
            CommonAction::ContextMenu => {
                self.open_context_menu(ctx)?;
            }
            CommonAction::Rate {
                kind: RateKind::Value(value),
                current: false,
                min_rating: _,
                max_rating: _,
            } => {
                self.set_sticker(RATING_STICKER, value.to_string(), ctx);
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
                let (items, _) = self.enqueue_items(false);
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
            } => self.set_sticker(LIKE_STICKER, "2".to_owned(), ctx),
            CommonAction::Rate {
                kind: RateKind::Neutral(),
                current: false,
                ..
            } => self.set_sticker(LIKE_STICKER, "1".to_owned(), ctx),
            CommonAction::Rate {
                kind: RateKind::Dislike(),
                current: false,
                ..
            } => self.set_sticker(LIKE_STICKER, "0".to_owned(), ctx),
            CommonAction::Rate { current: true, .. } => {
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
                add_to_playlist_or_show_modal(name, self.song_paths(all), duplicates_strategy, ctx);
            }
            CommonAction::Save {
                kind:
                    SaveKind::Modal {
                        all,
                        duplicates_strategy,
                    },
            } => {
                open_save_modal(
                    self.song_paths(all),
                    self.initial_playlist_name(all),
                    duplicates_strategy,
                    ctx,
                );
            }
            CommonAction::DeleteFromPlaylist {
                kind:
                    DeleteKind::Playlist {
                        name,
                        all,
                        confirmation,
                    },
            } => {
                let songs = self.song_paths(all);
                delete_from_playlist_or_show_confirmation(
                    name,
                    |client| Ok(songs(client)?.into_iter().collect()),
                    confirmation,
                    ctx,
                );
            }
            CommonAction::DeleteFromPlaylist {
                kind: DeleteKind::Modal { all, confirmation },
            } => {
                let songs = self.song_paths(all);
                open_delete_modal(
                    |client| Ok(songs(client)?.into_iter().collect()),
                    confirmation,
                    ctx,
                );
            }
        }

        Ok(())
    }

    fn set_sticker(&self, sticker: &'static str, value: String, ctx: &Ctx) {
        let (items, _) = self.enqueue_items(false);
        ctx.command(move |client| Ok(client.set_sticker_multiple(sticker, value, items)?));
    }

    fn song_paths(
        &self,
        all: bool,
    ) -> impl FnOnce(&mut Client<'_>) -> Result<Vec<String>> + Send + 'static {
        let list_songs = self.list_songs_in_items(all);
        move |client| {
            let songs = list_songs(client)?;
            Ok(songs.into_iter().map(|song| song.file).collect())
        }
    }

    fn items<'a>(&'a self, all: bool) -> Box<dyn Iterator<Item = (usize, &'a T)> + 'a> {
        let dir = self.stack().current();
        if all {
            Box::new(dir.items.iter().enumerate())
        } else if dir.marked().is_empty() {
            Box::new(dir.selected_with_idx().into_iter())
        } else {
            Box::new(
                dir.marked()
                    .iter()
                    .filter_map(|&idx| Some((idx, dir.items.get(idx)?))),
            )
        }
    }

    fn delete_items(&self, all: bool) -> Vec<MpdDelete> {
        self.delete(self.items(all))
    }

    /// If `all` is true, returns `Enqueue` for all items in the current stack
    /// dir. Otherwise returns `Enqueue` for the currently hovered item if no
    /// items are marked or a list of `Enqueue` for all marked items.
    fn enqueue_items(&self, all: bool) -> (Vec<Enqueue>, Option<usize>) {
        self.enqueue(self.items(all).map(|(_, item)| item))
    }

    fn open_context_menu(&mut self, ctx: &Ctx) -> Result<()> {
        let context = self.sort_context();
        let list_songs = self.list_songs_in_items(false);

        let modal = MenuModal::new(ctx)
            .list_section(ctx, |mut section| {
                let (current_items, _) = self.enqueue_items(false);
                if !current_items.is_empty() {
                    let cloned_items = current_items.clone();
                    section.add_item("Add to queue", move |ctx| {
                        ctx.command(move |client| {
                            client.enqueue_multiple(cloned_items, None, None, false)?;
                            Ok(())
                        });
                        Ok(())
                    });
                    let cloned_items = current_items.clone();
                    section.add_item("Replace queue", move |ctx| {
                        ctx.command(move |client| {
                            client.enqueue_multiple(cloned_items, None, None, true)?;
                            Ok(())
                        });
                        Ok(())
                    });
                }

                let playlist_songs = list_songs.clone();
                let initial_playlist_name = self.initial_playlist_name(false);
                section.add_item("Create playlist", move |ctx| {
                    modal!(
                        ctx,
                        InputModal::with_value(
                            ctx,
                            initial_playlist_name.as_deref().unwrap_or_default()
                        )
                        .title("Create new playlist")
                        .confirm_label("Save")
                        .input_label("Playlist name:")
                        .on_confirm(move |ctx, value| {
                            let value = value.to_owned();
                            ctx.command(move |client| {
                                let items = playlist_songs(client)?;
                                client.create_playlist(
                                    &value,
                                    items.into_iter().map(|s| s.file).collect(),
                                )?;

                                Ok(())
                            });
                            Ok(())
                        })
                    );
                    Ok(())
                });

                add_song_collection_actions(&mut section, ctx, move |client: &mut Client<'_>| {
                    let items = list_songs(client)?;
                    Ok(items.into_iter().map(|song| song.file).collect())
                });

                let mut targets = Vec::new();
                for (_, item) in self.items(false) {
                    for target in self.library_targets(item) {
                        if !targets.contains(&target) {
                            targets.push(target);
                        }
                    }
                }
                for (kind, value) in targets {
                    add_saved_library_actions(&mut section, ctx, kind, value);
                }

                Some(section)
            })
            .list_section(ctx, |section| {
                let item = self.stack().current().selected()?.clone();
                self.can_rename(&item)
                    .then(|| section.item("Rename", move |ctx| Self::rename(&item, ctx)))
            })
            .list_section(ctx, move |mut section| {
                let context = context?;
                let to_sort = context.clone();
                let current = self.stack().current();
                let has_added_dates = !current.loaded
                    || current.items.is_empty()
                    || current
                        .items
                        .iter()
                        .any(|item| item.as_song().is_some_and(|song| song.added.is_some()));
                section.add_item("Sort songs", move |ctx| {
                    modal!(ctx, song_sort_modal(to_sort, has_added_dates, ctx));
                    Ok(())
                });
                section.add_item("Reverse sort", move |ctx| {
                    let mut sorts = ctx.collection_sorts.borrow_mut();
                    let mut sort = sorts.get(&context);
                    sort.reverse = !sort.reverse;
                    sorts.set(&context, sort)?;
                    status_info!("Song sort direction reversed");
                    ctx.render()?;
                    Ok(())
                });
                Some(section)
            })
            .list_section(ctx, |section| Some(section.item("Cancel", |_ctx| Ok(()))))
            .build();

        modal!(ctx, modal);
        Ok(())
    }
}
