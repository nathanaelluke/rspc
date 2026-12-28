use std::collections::HashSet;

use anyhow::Result;
use enum_map::EnumMap;
use itertools::Itertools;
use ratatui::{
    layout::{Constraint, Layout, Margin, Rect},
    style::Stylize,
    text::Span,
    widgets::{Block, Borders, List, ListItem, ListState, Padding},
};

use super::{Pane, create_playlist_from};
use crate::{
    MpdQueryResult,
    config::{
        keys::{
            CommonAction, GlobalAction,
            actions::{AddKind, AutoplayKind, DeleteKind, Position, RateKind, SaveKind},
        },
        tabs::PaneType,
    },
    core::command::{create_env, run_external},
    ctx::{Ctx, LIKE_STICKER, RATING_STICKER},
    mpd::{
        client::Client,
        commands::Song,
        mpd_client::{Filter, FilterKind, MpdClient, MpdCommand, StickerFilter},
        proto_client::ProtoClient,
        version::Version,
    },
    shared::{
        keys::ActionEvent,
        macros::{modal, status_error, status_info, status_warn},
        mouse_event::{MouseEvent, MouseEventKind, calculate_scrollbar_position},
        mpd_client_ext::{Enqueue, MpdClientExt},
    },
    ui::{
        UiEvent,
        dirstack::Dir,
        input::{BufferId, InputResultEvent},
        modals::{
            info_list_modal::InfoListModal,
            menu::{
                add_saved_library_actions, add_song_collection_actions,
                add_to_playlist_or_show_modal, create_add_modal, create_rating_modal,
                delete_from_playlist_or_show_confirmation, modal::MenuModal, open_delete_modal,
                open_save_modal, update_selected_liked_songs,
            },
        },
        panes::search::inputs::{ActionResult, InputGroups, InputType, TextboxInput},
        widgets::browser::BrowserArea,
    },
};

mod inputs;

#[derive(Debug)]
pub struct SearchPane {
    inputs: InputGroups,
    phase: Phase,
    songs_dir: Dir<Song, ListState>,
    column_areas: EnumMap<BrowserArea, Rect>,
    pending_search: Option<crate::shared::id::Id>,
}

const SEARCH: &str = "search";

/// The songs that fit every sticker filter, or None if there is no filter.
fn files_with_stickers(
    client: &mut Client<'_>,
    filters: [(&str, Option<StickerFilter>); 2],
) -> Result<Option<HashSet<String>>> {
    let mut wanted: Option<HashSet<String>> = None;
    for (sticker, filter) in filters {
        if filter.is_none() {
            continue;
        }
        // An empty URI finds all songs with the sticker.
        let files: HashSet<String> = client
            .find_stickers("", sticker, filter)?
            .into_iter()
            .map(|found| found.file)
            .collect();
        match &mut wanted {
            Some(wanted) => wanted.retain(|file| files.contains(file)),
            None => wanted = Some(files),
        }
    }
    Ok(wanted)
}

impl SearchPane {
    pub fn owns_input_buffer(&self, id: BufferId) -> bool {
        self.songs_dir.filter_buffer_id == id
            || self
                .inputs
                .inputs
                .iter()
                .any(|input| matches!(input, InputType::Textbox(input) if input.buffer_id == id))
    }

    pub fn new(ctx: &Ctx) -> Self {
        let config = &ctx.config;

        let inputs = InputGroups::builder()
            .ctx(ctx)
            .search_config(&config.search)
            .initial_fold_case(!config.search.case_sensitive)
            .initial_strip_diacritics(config.search.ignore_diacritics)
            .search_button(config.search.search_button)
            .text_style(config.as_text_style())
            .separator_style(config.theme.borders_style)
            .current_item_style(config.theme.current_item_style)
            .highlight_item_style(config.theme.highlighted_item_style)
            .stickers_supported(ctx.stickers_supported.into())
            .strip_diacritics_supported(ctx.mpd_version >= Version::new(0, 25, 0))
            .custom_query(config.search.custom_query)
            .build();

        Self {
            phase: Phase::Search,
            songs_dir: Dir::default(),
            inputs,
            column_areas: EnumMap::default(),
            pending_search: None,
        }
    }

    fn show_song_info(&self, ctx: &Ctx) {
        if !self.songs_dir.marked().is_empty() {
            modal!(
                ctx,
                InfoListModal::for_selection(
                    crate::ui::modals::info_list_modal::KeyValues::from_songs(
                        self.songs_dir.marked_items()
                    )
                )
            );
        } else if let Some(song) = self.songs_dir.selected() {
            modal!(ctx, InfoListModal::for_song(song));
        } else {
            status_warn!("Select a search result to view song info");
        }
    }

    fn items(&self, all: bool) -> impl Iterator<Item = (usize, &Song)> {
        super::song_items(&self.songs_dir, all)
    }

    fn files<C: FromIterator<String>>(&self, all: bool) -> C {
        self.items(all).map(|(_, song)| song.file.clone()).collect()
    }

    /// Adds the marked or selected songs to the end of the queue.
    fn add_to_queue(&self, ctx: &Ctx) {
        let (_, items) = self.enqueue(false);
        if !items.is_empty() {
            ctx.command(move |client| {
                client.enqueue_multiple(items, None, None, false)?;
                Ok(())
            });
        }
    }

    /// The result at this position, if the results have the focus.
    fn result_at(&self, event: MouseEvent) -> Option<usize> {
        let area = self.column_areas[BrowserArea::Current];
        if !matches!(self.phase, Phase::BrowseResults) || !area.contains(event.into()) {
            return None;
        }
        self.songs_dir
            .state
            .get_at_rendered_row((event.y - area.y).into())
    }

    fn activate_input(&mut self, ctx: &Ctx) {
        if matches!(
            self.inputs.focused(),
            InputType::Spinner(_) | InputType::Button(_)
        ) {
            self.pending_search = None;
        }
        match self.inputs.activate_focused(ctx) {
            ActionResult::Search => self.search(ctx),
            ActionResult::Reset => self.songs_dir = Dir::default(),
            ActionResult::None => {}
        }
    }

    /// End typing because the user went somewhere else.
    fn leave_input(&mut self, ctx: &Ctx) {
        if ctx.input.is_insert_mode() {
            ctx.input.normal_mode();
            self.maybe_search_on_change(ctx);
        }
    }

    fn enqueue(&self, all: bool) -> (Option<usize>, Vec<Enqueue>) {
        let selected = self.songs_dir.state.get_selected();
        let mut hovered = None;
        let items = self
            .items(all)
            .enumerate()
            .map(|(position, (index, song))| {
                if selected == Some(index) {
                    hovered = Some(position);
                }
                Enqueue::File {
                    path: song.file.clone(),
                }
            })
            .collect();
        (hovered, items)
    }

    fn render_song_column(
        &mut self,
        frame: &mut ratatui::prelude::Frame<'_>,
        area: ratatui::prelude::Rect,
        ctx: &Ctx,
    ) {
        let config = &ctx.config;
        let column_right_padding: u16 = config.theme.scrollbar.is_some().into();
        let title = self.songs_dir.filter_text(area.width, ctx);

        let block = {
            let mut b = Block::default();
            if let Some(title) = title {
                b = b.title(title);
            }
            b.padding(Padding::new(0, column_right_padding, 0, 0))
        };
        let inner_block = block.inner(area);

        self.column_areas[BrowserArea::Current] = inner_block;
        self.column_areas[BrowserArea::Scrollbar] = if config.theme.scrollbar.is_some() {
            area
        } else {
            Rect::default()
        };
        frame.render_widget(block, area);
        crate::ui::widgets::browser::render_directory(
            &mut self.songs_dir,
            inner_block,
            frame.buffer_mut(),
            ctx,
        );
        if let Some(scrollbar) = config.as_styled_scrollbar() {
            frame.render_stateful_widget(
                scrollbar,
                self.column_areas[BrowserArea::Scrollbar],
                self.songs_dir.state.as_scrollbar_state_ref(),
            );
        }
    }

    /// Trigger search if search should be done on any change. Does nothing when
    /// a dedicated search button is used.
    fn maybe_search_on_change(&mut self, ctx: &Ctx) {
        if !ctx.config.search.search_button {
            self.search(ctx);
        }
    }

    fn search(&mut self, ctx: &Ctx) {
        self.pending_search = None;
        let request_id = crate::shared::id::new();
        let search_mode = self.inputs.search_mode();
        let filter = if let Some(custom_query) = self.inputs.custom_query(ctx)
            && !custom_query.is_empty()
        {
            vec![Filter::new(String::new(), "").with_type(FilterKind::CustomQuery(custom_query))]
        } else {
            self.inputs
                .inputs
                .iter()
                .filter_map(|input| match &input {
                    InputType::Textbox(TextboxInput {
                        buffer_id,
                        filter_key: Some(key),
                        ..
                    }) => {
                        let value = ctx.input.value(*buffer_id).trim().to_owned();
                        if !value.is_empty() && !key.is_empty() {
                            Some(Filter::new(key.to_owned(), value).with_type(search_mode.into()))
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .collect_vec()
        };

        let Ok(rating_filter) = self.inputs.rating_filter(ctx) else {
            status_error!(
                "Rating must be a valid integer {:?}",
                self.inputs.rating_value(ctx)
            );
            return;
        };
        let stickers = if ctx.stickers_supported.into() {
            [
                (RATING_STICKER, rating_filter),
                (LIKE_STICKER, self.inputs.liked_filter()),
            ]
        } else {
            [(RATING_STICKER, None), (LIKE_STICKER, None)]
        };
        if filter.is_empty() && stickers.iter().all(|(_, filter)| filter.is_none()) {
            self.songs_dir = Dir::default();
            return;
        }

        let fold_case = self.inputs.fold_case();
        let strip_diacritics = self.inputs.strip_diacritics();
        self.pending_search = Some(request_id);
        ctx.query()
            .id(SEARCH)
            .replace_id(SEARCH)
            .target(PaneType::Search)
            .query(move |client| {
                let wanted = files_with_stickers(client, stickers)?;
                let data = if filter.is_empty() {
                    client.send_start_cmd_list()?;
                    for uri in wanted.unwrap_or_default() {
                        client.send_lsinfo(Some(&uri))?;
                    }
                    client.send_execute_cmd_list()?;
                    client.read_response()?
                } else {
                    let mut songs = if fold_case {
                        client.search(&filter, strip_diacritics)
                    } else {
                        client.find(&filter)
                    }?;
                    if let Some(wanted) = wanted {
                        songs.retain(|song| wanted.contains(&song.file));
                    }
                    songs
                };
                Ok(MpdQueryResult::SearchResult { request_id, data })
            });
    }

    fn handle_search_phase_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        let config = &ctx.config;
        if let Some(action) = event.claim_global() {
            if let GlobalAction::ExternalCommand { command, .. } = action {
                let songs = self.songs_dir.items.iter().map(|song| song.file.as_str());
                run_external(command.clone(), create_env(ctx, songs));
            } else {
                event.abandon();
            }
        } else if let Some(action) = event.claim_common() {
            match action.to_owned() {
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
                CommonAction::Down => {
                    if config.wrap_navigation {
                        self.inputs.next();
                    } else {
                        self.inputs.next_non_wrapping();
                    }

                    ctx.render()?;
                }
                CommonAction::Up => {
                    if config.wrap_navigation {
                        self.inputs.prev();
                    } else {
                        self.inputs.prev_non_wrapping();
                    }

                    ctx.render()?;
                }
                CommonAction::MoveDown => {}
                CommonAction::MoveUp => {}
                CommonAction::DownHalf => {}
                CommonAction::UpHalf => {}
                CommonAction::PageDown => {}
                CommonAction::PageUp => {}
                CommonAction::Right if !self.songs_dir.items.is_empty() => {
                    self.phase = Phase::BrowseResults;

                    ctx.render()?;
                }
                CommonAction::Right => {}
                CommonAction::Left => {}
                CommonAction::Top => {
                    self.inputs.first();

                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.inputs.last();

                    ctx.render()?;
                }
                CommonAction::EnterSearch => {}
                CommonAction::NextResult => {}
                CommonAction::PreviousResult => {}
                CommonAction::Select => {}
                CommonAction::SelectRange => {}
                CommonAction::InvertSelection => {}
                CommonAction::Rename => {}
                CommonAction::Close => {}
                CommonAction::Confirm => {
                    self.activate_input(ctx);
                    ctx.render()?;
                }
                CommonAction::FocusInput => {
                    self.inputs.enter_insert_mode(ctx);
                    ctx.render()?;
                }
                // Modal while we are on search column does not support all options. It can
                // be implemented later.
                CommonAction::AddOptions {
                    kind: AddKind::Modal(_),
                } => {}
                CommonAction::AddOptions {
                    kind: AddKind::Action(opts),
                } if opts.all => {
                    let (_, enqueue) = self.enqueue(opts.all);
                    if !enqueue.is_empty() {
                        let current_song_idx = ctx.find_current_song_in_queue().map(|(i, _)| i);
                        Client::resolve_and_enqueue(
                            ctx,
                            enqueue,
                            opts.position,
                            opts.autoplay,
                            current_song_idx,
                            None,
                        );
                    }
                }
                // This action only makes sense when opts.all is true while we are on the
                // search column.
                CommonAction::AddOptions {
                    kind: AddKind::Action(_),
                } => {}
                CommonAction::Delete => {
                    self.pending_search = None;
                    self.inputs.reset_focused(ctx);
                    self.songs_dir = Dir::default();
                    ctx.render()?;
                }
                CommonAction::PaneDown => {}
                CommonAction::PaneUp => {}
                CommonAction::PaneRight => {}
                CommonAction::PaneLeft => {}
                CommonAction::ShowInfo => self.show_song_info(ctx),
                CommonAction::ContextMenu => {}
                CommonAction::Rate {
                    kind: _,
                    min_rating: _,
                    max_rating: _,
                    current: true,
                } => {
                    event.abandon();
                }
                CommonAction::Rate { .. } => {}
                CommonAction::Save {
                    kind:
                        SaveKind::Playlist {
                            name,
                            all: true,
                            duplicates_strategy,
                        },
                } => {
                    let song_paths: Vec<String> = self.files(true);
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
                            all: true,
                            duplicates_strategy,
                        },
                } => {
                    let song_paths: Vec<String> = self.files(true);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to save");
                        return Ok(());
                    }

                    open_save_modal(|_| Ok(song_paths), None, duplicates_strategy, ctx);
                }
                CommonAction::Save { .. } => {}
                CommonAction::DeleteFromPlaylist {
                    kind:
                        DeleteKind::Playlist {
                            name,
                            all: true,
                            confirmation,
                        },
                } => {
                    let song_paths: HashSet<String> = self.files(true);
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
                    kind:
                        DeleteKind::Modal {
                            all: true,
                            confirmation,
                        },
                } => {
                    let song_paths: HashSet<_> = self.files(true);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to delete");
                        return Ok(());
                    }

                    open_delete_modal(|_| Ok(song_paths), confirmation, ctx);
                }
                CommonAction::DeleteFromPlaylist { .. } => {}
            }
        }

        Ok(())
    }

    fn handle_result_phase_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        if let Some(action) = event.claim_global() {
            match action {
                GlobalAction::ExternalCommand { command, .. }
                    if !self.songs_dir.marked().is_empty() =>
                {
                    let songs = self.songs_dir.marked_items().map(|song| song.file.as_str());
                    run_external(command.clone(), create_env(ctx, songs));
                }
                GlobalAction::ExternalCommand { command, .. } => {
                    let selected = self.songs_dir.selected().map(|s| s.file.as_str());
                    run_external(command.clone(), create_env(ctx, selected));
                }
                _ => {
                    event.abandon();
                }
            }
        } else if let Some(action) = event.claim_common() {
            match action.to_owned() {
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
                CommonAction::Down => {
                    self.songs_dir
                        .next(ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::Up => {
                    self.songs_dir
                        .prev(ctx.config.scrolloff, ctx.config.wrap_navigation);

                    ctx.render()?;
                }
                CommonAction::MoveDown => {}
                CommonAction::MoveUp => {}
                CommonAction::DownHalf => {
                    self.songs_dir.next_half_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::UpHalf => {
                    self.songs_dir.prev_half_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::PageDown => {
                    self.songs_dir.next_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::PageUp => {
                    self.songs_dir.prev_viewport(ctx.config.scrolloff);

                    ctx.render()?;
                }
                CommonAction::Right => {
                    if let Some(song) = self.songs_dir.selected() {
                        let items = vec![Enqueue::File {
                            path: song.file.clone(),
                        }];
                        ctx.command(move |client| {
                            client.enqueue_multiple(items, None, None, false)?;
                            Ok(())
                        });
                    }
                }
                CommonAction::Left => {
                    self.phase = Phase::Search;

                    ctx.render()?;
                }
                CommonAction::Top => {
                    self.songs_dir.first();

                    ctx.render()?;
                }
                CommonAction::Bottom => {
                    self.songs_dir.last();

                    ctx.render()?;
                }
                CommonAction::EnterSearch => {
                    self.songs_dir.set_filter_active(true);
                    ctx.input.insert_mode(self.songs_dir.filter_buffer_id);
                    ctx.input.clear_buffer(self.songs_dir.filter_buffer_id);

                    ctx.render()?;
                }
                CommonAction::NextResult => {
                    self.songs_dir
                        .jump_next_matching(ctx.config.theme.browser_song_format.0.as_slice(), ctx);

                    ctx.render()?;
                }
                CommonAction::PreviousResult => {
                    self.songs_dir.jump_previous_matching(
                        ctx.config.theme.browser_song_format.0.as_slice(),
                        ctx,
                    );

                    ctx.render()?;
                }
                CommonAction::Select => {
                    self.songs_dir.toggle_mark_selected();
                    ctx.render()?;
                }
                CommonAction::SelectRange => {
                    self.songs_dir.state.toggle_range_selection();
                    ctx.render()?;
                }
                CommonAction::InvertSelection => {
                    self.songs_dir.invert_marked();

                    ctx.render()?;
                }
                CommonAction::Close if !self.songs_dir.marked().is_empty() => {
                    self.songs_dir.marked_mut().clear();
                    ctx.render()?;
                }
                CommonAction::Rename => {}
                CommonAction::Close => {}
                CommonAction::Confirm if self.songs_dir.marked().is_empty() => {
                    let (hovered_song_idx, items) = self.enqueue(true);
                    let current_song_idx = ctx.find_current_song_in_queue().map(|(i, _)| i);

                    if !items.is_empty() {
                        Client::resolve_and_enqueue(
                            ctx,
                            items,
                            Position::Replace,
                            AutoplayKind::Hovered,
                            current_song_idx,
                            hovered_song_idx,
                        );
                    }

                    ctx.render()?;
                }
                CommonAction::Confirm => {}
                CommonAction::FocusInput => {}
                CommonAction::AddOptions {
                    kind: AddKind::Action(opts),
                } => {
                    let (hovered_song_idx, enqueue) = self.enqueue(opts.all);

                    if !enqueue.is_empty() {
                        let current_song_idx = ctx.find_current_song_in_queue().map(|(i, _)| i);

                        Client::resolve_and_enqueue(
                            ctx,
                            enqueue,
                            opts.position,
                            opts.autoplay,
                            current_song_idx,
                            hovered_song_idx,
                        );
                    }
                }
                CommonAction::AddOptions {
                    kind: AddKind::Modal(opts),
                } => {
                    let opts = opts
                        .iter()
                        .map(|(label, opts)| {
                            let (hovered_song_idx, enqueue) = self.enqueue(opts.all);

                            (label.to_owned(), *opts, (enqueue, hovered_song_idx))
                        })
                        .collect_vec();

                    modal!(ctx, create_add_modal(opts, ctx));
                }
                CommonAction::Delete => {}
                CommonAction::PaneDown => {}
                CommonAction::PaneUp => {}
                CommonAction::PaneRight => {}
                CommonAction::PaneLeft => {}
                CommonAction::ShowInfo => self.show_song_info(ctx),
                CommonAction::ContextMenu => {
                    self.open_result_phase_context_menu(ctx);
                }
                CommonAction::Rate {
                    kind: RateKind::Value(value),
                    current: false,
                    min_rating: _,
                    max_rating: _,
                } => {
                    let items = self.enqueue(false).1;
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
                    let items = self.enqueue(false).1;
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
                    let items = self.enqueue(false).1;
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
                    let items = self.enqueue(false).1;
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
                    let items = self.enqueue(false).1;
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
                    let song_paths: Vec<_> = self.files(all);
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
                    let song_paths: HashSet<_> = self.files(all);
                    if song_paths.is_empty() {
                        status_warn!("No songs selected to delete");
                        return Ok(());
                    }

                    open_delete_modal(|_| Ok(song_paths), confirmation, ctx);
                }
            }
        }

        Ok(())
    }

    fn open_result_phase_context_menu(&self, ctx: &Ctx) {
        let modal = MenuModal::new(ctx)
            .list_section(ctx, move |mut section| {
                let (_, enqueue) = self.enqueue(true);
                if !enqueue.is_empty() {
                    let enqueue_clone = enqueue.clone();
                    section.add_item("Add all to queue", move |ctx| {
                        ctx.command(move |client| {
                            client.enqueue_multiple(enqueue_clone, None, None, false)?;
                            Ok(())
                        });
                        Ok(())
                    });
                    section.add_item("Replace queue with all", move |ctx| {
                        ctx.command(move |client| {
                            client.enqueue_multiple(enqueue, None, None, true)?;
                            Ok(())
                        });
                        Ok(())
                    });

                    let song_files = self.files(true);
                    section.add_item("Create playlist from all", move |ctx| {
                        create_playlist_from(song_files, ctx);
                        Ok(())
                    });

                    let song_files: Vec<String> = self.files(true);
                    section.add_item("Add all to playlist", move |ctx| {
                        crate::ui::modals::menu::open_save_modal(
                            move |_| Ok(song_files),
                            None,
                            crate::config::keys::actions::DuplicateStrategy::Ask,
                            ctx,
                        );
                        Ok(())
                    });
                }
                Some(section)
            })
            .list_section(ctx, |mut section| {
                let song_files = self.files(false);
                section.add_item("Create playlist", move |ctx| {
                    create_playlist_from(song_files, ctx);
                    Ok(())
                });

                let song_files = self.files(false);
                add_song_collection_actions(&mut section, ctx, move |_: &mut Client<'_>| {
                    Ok(song_files)
                });
                let mut seen = std::collections::HashSet::new();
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
                Some(section)
            })
            .list_section(ctx, |mut section| {
                section.add_item("Cancel", |_| Ok(()));
                Some(section)
            })
            .build();
        modal!(ctx, modal);
    }

    fn handle_scrollbar_interaction(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<bool> {
        let scrollbar_area = self.column_areas[BrowserArea::Scrollbar];
        if !matches!(self.phase, Phase::BrowseResults)
            || !matches!(
                event.kind,
                MouseEventKind::LeftClick | MouseEventKind::Drag { .. }
            )
        {
            return Ok(false);
        }

        if let Some(perc) = calculate_scrollbar_position(event, scrollbar_area) {
            self.songs_dir.scroll_to(perc, ctx.config.scrolloff);
            ctx.render()?;
            return Ok(true);
        }

        Ok(false)
    }
}

impl Pane for SearchPane {
    fn render(
        &mut self,
        frame: &mut ratatui::prelude::Frame,
        area: ratatui::prelude::Rect,
        ctx: &Ctx,
    ) -> anyhow::Result<()> {
        let widths = &ctx.config.theme.column_widths;
        let [previous_area, current_area, preview_area] = Layout::horizontal([
            Constraint::Percentage(widths[0]),
            Constraint::Percentage(widths[1]),
            Constraint::Percentage(widths[2]),
        ])
        .areas(area);

        let border = Block::default()
            .borders(Borders::RIGHT)
            .border_style(ctx.config.theme.borders_style);
        let margin = Margin::new(1, 0);
        let previous_inner = border.inner(previous_area).inner(margin);
        let current_inner = border.inner(current_area).inner(margin);
        frame.render_widget(&border, previous_area);
        frame.render_widget(&border, current_area);
        let (previous_area, current_area) = (previous_inner, current_inner);
        let preview_area = preview_area.inner(margin);

        match self.phase {
            Phase::Search => {
                self.column_areas[BrowserArea::Current] = current_area;
                self.inputs.render(current_area, frame.buffer_mut(), ctx);

                // Render only the part of the preview that is actually supposed to be shown
                let offset = self.songs_dir.state.offset();
                let items = self.songs_dir.to_list_items_range(
                    offset..offset + preview_area.height as usize,
                    ctx.config.theme.browser_song_format.0.as_slice(),
                    ctx,
                );
                let preview = List::new(items).style(ctx.config.as_text_style());
                frame.render_widget(preview, preview_area);
            }
            Phase::BrowseResults => {
                self.render_song_column(frame, current_area, ctx);
                self.inputs.render(previous_area, frame.buffer_mut(), ctx);
                if let Some(song) = self.songs_dir.selected() {
                    let preview = song.to_preview(
                        ctx.config.theme.preview_label_style,
                        ctx.config.theme.preview_metadata_group_style,
                        ctx,
                    );
                    let mut result = Vec::new();
                    for group in preview {
                        if let Some(name) = group.name {
                            result.push(ListItem::new(name).yellow().bold());
                        }
                        result.extend(group.items);
                        result.push(ListItem::new(Span::raw("")));
                    }
                    let preview = List::new(result).style(ctx.config.as_text_style());
                    frame.render_widget(preview, preview_area);
                }
            }
        }

        self.column_areas[BrowserArea::Previous] = previous_area;
        self.column_areas[BrowserArea::Preview] = preview_area;

        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, _is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::Database if !ctx.is_rspc() => {
                self.pending_search = None;
                self.songs_dir = Dir::default();
                self.phase = Phase::Search;

                status_warn!(
                    "The music database has been updated. The current tab has been reinitialized in the root directory to prevent inconsistent behaviours."
                );
            }
            UiEvent::Reconnected => {
                self.pending_search = None;
                self.phase = Phase::Search;
                self.songs_dir = Dir::default();
            }
            UiEvent::ConfigChanged => {
                self.inputs.destroy_buffers(ctx);
                ctx.input.destroy_buffer(self.songs_dir.filter_buffer_id);
                *self = Self::new(ctx);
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
        match (id, data) {
            (SEARCH, MpdQueryResult::SearchResult { request_id, data })
                if self.pending_search == Some(request_id) =>
            {
                self.pending_search = None;
                status_info!("Found {} matching songs", data.len());
                self.songs_dir = Dir::new(data);
                ctx.render()?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        if self.handle_scrollbar_interaction(event, ctx)? {
            return Ok(());
        }

        match event.kind {
            MouseEventKind::LeftClick
                if self.column_areas[BrowserArea::Previous].contains(event.into()) =>
            {
                self.phase = Phase::Search;
                self.inputs.focus_input_at(event.into());
                ctx.render()?;
            }
            MouseEventKind::LeftClick
                if self.column_areas[BrowserArea::Preview].contains(event.into()) =>
            {
                match self.phase {
                    Phase::Search => {
                        if !self.songs_dir.items.is_empty() {
                            self.phase = Phase::BrowseResults;

                            let clicked_row: usize = event
                                .y
                                .saturating_sub(self.column_areas[BrowserArea::Preview].y)
                                .into();
                            if let Some(idx_to_select) =
                                self.songs_dir.state.get_at_rendered_row(clicked_row)
                            {
                                self.songs_dir.state.set_content_and_viewport_len(
                                    self.songs_dir.items.len(),
                                    self.column_areas[BrowserArea::Preview].height as usize,
                                );
                                self.songs_dir
                                    .select_idx(idx_to_select, ctx.config.scrolloff);
                            }

                            ctx.render()?;
                        }
                    }
                    Phase::BrowseResults => self.add_to_queue(ctx),
                }
            }
            MouseEventKind::LeftClick => {
                if let Some(idx) = self.result_at(event) {
                    self.songs_dir.select_idx(idx, ctx.config.scrolloff);
                    ctx.render()?;
                } else if matches!(self.phase, Phase::Search)
                    && self.column_areas[BrowserArea::Current].contains(event.into())
                {
                    self.leave_input(ctx);
                    self.inputs.focus_input_at(event.into());
                    ctx.render()?;
                }
            }
            MouseEventKind::DoubleClick => match self.phase {
                Phase::Search => {
                    if self.inputs.focus_input_at(event.into()) {
                        self.activate_input(ctx);
                        ctx.render()?;
                    }
                }
                Phase::BrowseResults => {
                    if self.result_at(event).is_some()
                        || self.column_areas[BrowserArea::Preview].contains(event.into())
                    {
                        self.add_to_queue(ctx);
                    }
                }
            },
            MouseEventKind::MiddleClick => {
                if let Some(idx) = self.result_at(event) {
                    self.songs_dir.select_idx(idx, ctx.config.scrolloff);
                    let item = self.songs_dir.items[idx].file.clone();
                    ctx.command(move |client| {
                        client.add(&item, None)?;
                        status_info!("Added '{item}' to queue");
                        Ok(())
                    });
                    ctx.render()?;
                }
            }
            MouseEventKind::ScrollDown => match self.phase {
                Phase::Search => {
                    self.leave_input(ctx);
                    self.inputs.next_non_wrapping();
                    ctx.render()?;
                }
                Phase::BrowseResults => {
                    self.songs_dir
                        .scroll_down(ctx.config.scroll_amount, ctx.config.scrolloff);
                    ctx.render()?;
                }
            },
            MouseEventKind::ScrollUp => match self.phase {
                Phase::Search => {
                    self.leave_input(ctx);
                    self.inputs.prev_non_wrapping();
                    ctx.render()?;
                }
                Phase::BrowseResults => {
                    self.songs_dir
                        .scroll_up(ctx.config.scroll_amount, ctx.config.scrolloff);
                    ctx.render()?;
                }
            },
            MouseEventKind::RightClick => match self.phase {
                Phase::BrowseResults if !ctx.input.is_active(self.songs_dir.filter_buffer_id) => {
                    if let Some(idx) = self.result_at(event) {
                        self.songs_dir.select_idx(idx, ctx.config.scrolloff);
                        ctx.render()?;
                    }
                    self.open_result_phase_context_menu(ctx);
                }
                _ => {}
            },
            // The scrollbar handles this.
            MouseEventKind::Drag { .. } => {}
        }

        Ok(())
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        match self.phase {
            Phase::Search => match kind {
                InputResultEvent::Push | InputResultEvent::Pop => {
                    self.pending_search = None;
                }
                InputResultEvent::Confirm | InputResultEvent::Cancel => {
                    self.maybe_search_on_change(ctx);
                }
                InputResultEvent::NoChange => {}
            },
            Phase::BrowseResults => {
                let song_format = ctx.config.theme.browser_song_format.0.as_slice();
                match kind {
                    InputResultEvent::Push => {
                        self.songs_dir.recalculate_matched_items(song_format, ctx);
                        self.songs_dir.jump_first_matching(song_format, ctx);
                    }
                    InputResultEvent::Pop => {
                        self.songs_dir.recalculate_matched_items(song_format, ctx);
                    }
                    InputResultEvent::Confirm | InputResultEvent::NoChange => {}
                    InputResultEvent::Cancel => {
                        self.songs_dir.set_filter_active(false);
                        ctx.input.clear_buffer(self.songs_dir.filter_buffer_id);
                    }
                }
            }
        }
        ctx.render()?;
        Ok(())
    }

    fn handle_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        match self.phase {
            Phase::Search => {
                self.handle_search_phase_action(event, ctx)?;
            }
            Phase::BrowseResults => {
                self.handle_result_phase_action(event, ctx)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Phase {
    Search,
    BrowseResults,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AppEvent,
        shared::events::ClientRequest,
        tests::fixtures::{app_event_channel, client_request_channel, ctx},
    };
    use crossbeam::channel::{Receiver, Sender};
    use rstest::rstest;
    use std::sync::Arc;

    #[rstest]
    fn enqueue_uses_the_selected_occurrence_in_the_marked_subset(ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        pane.songs_dir = Dir::new(vec![Song::default(); 4]);
        pane.songs_dir.marked_mut().extend([1, 3]);
        pane.songs_dir.select_idx(3, 0);
        assert_eq!(pane.enqueue(true).0, Some(3));
        assert_eq!(pane.enqueue(false).0, Some(1));
        pane.songs_dir.select_idx(2, 0);
        assert_eq!(pane.enqueue(false).0, None);
    }

    #[rstest]
    fn stale_result_after_clearing_search(mut ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        let InputType::Textbox(input) = &pane.inputs.inputs[0] else {
            panic!("expected textbox")
        };
        let buffer = input.buffer_id;
        ctx.input.set_buffer("needle".into(), buffer);
        pane.search(&ctx);
        let request_id = pane.pending_search.expect("pending search");
        ctx.input.clear_buffer(buffer);
        pane.handle_insert_mode(InputResultEvent::Pop, &mut ctx)
            .expect("search fixture operation");
        pane.search(&ctx);
        pane.on_query_finished(
            SEARCH,
            MpdQueryResult::SearchResult {
                request_id,
                data: vec![Song {
                    file: "needle.flac".into(),
                    ..Song::default()
                }],
            },
            true,
            &ctx,
        )
        .expect("search fixture operation");
        assert!(
            pane.songs_dir.items.is_empty(),
            "cleared search must stay empty"
        );
    }

    fn search_input(pane: &SearchPane) -> crate::ui::input::BufferId {
        let InputType::Textbox(input) = &pane.inputs.inputs[0] else {
            panic!("expected textbox")
        };
        input.buffer_id
    }

    fn finish_search(
        pane: &mut SearchPane,
        ctx: &Ctx,
        request_id: crate::shared::id::Id,
        name: &str,
    ) {
        pane.on_query_finished(
            SEARCH,
            MpdQueryResult::SearchResult {
                request_id,
                data: vec![Song {
                    file: name.into(),
                    ..Song::default()
                }],
            },
            true,
            ctx,
        )
        .expect("search fixture operation");
    }

    #[rstest]
    fn search_results_follow_latest_request(ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        let buffer = search_input(&pane);
        ctx.input.set_buffer("old".into(), buffer);
        pane.search(&ctx);
        let old = pane.pending_search.expect("pending search");
        ctx.input.set_buffer("new".into(), buffer);
        pane.search(&ctx);
        let new = pane.pending_search.expect("pending search");
        finish_search(&mut pane, &ctx, new, "new.flac");
        finish_search(&mut pane, &ctx, old, "old.flac");
        assert_eq!(pane.songs_dir.items[0].file, "new.flac");
    }

    #[rstest]
    fn editing_before_submitting_invalidates_pending_search(mut ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        let buffer = search_input(&pane);
        ctx.input.set_buffer("old".into(), buffer);
        pane.search(&ctx);
        let old = pane.pending_search.expect("pending search");
        ctx.input.set_buffer("new".into(), buffer);
        pane.handle_insert_mode(InputResultEvent::Push, &mut ctx)
            .expect("search fixture operation");
        finish_search(&mut pane, &ctx, old, "old.flac");
        assert_eq!(pane.songs_dir.items, [] as [Song; 0]);
        pane.search(&ctx);
        let new = pane.pending_search.expect("pending search");
        finish_search(&mut pane, &ctx, new, "new.flac");
        assert_eq!(pane.songs_dir.items[0].file, "new.flac");
    }

    #[rstest]
    #[case(UiEvent::Reconnected)]
    #[case(UiEvent::Database)]
    #[case(UiEvent::ConfigChanged)]
    fn search_event_invalidates_old_result(#[case] mut event: UiEvent, ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        let buffer = search_input(&pane);
        ctx.input.set_buffer("old".into(), buffer);
        pane.search(&ctx);
        let old = pane.pending_search.expect("pending search");
        pane.on_event(&mut event, true, &ctx)
            .expect("search fixture operation");
        let buffer = search_input(&pane);
        ctx.input.set_buffer("new".into(), buffer);
        pane.search(&ctx);
        let new = pane.pending_search.expect("pending search");
        finish_search(&mut pane, &ctx, old, "old.flac");
        assert_eq!(pane.songs_dir.items, [] as [Song; 0]);
        finish_search(&mut pane, &ctx, new, "new.flac");
        assert_eq!(pane.songs_dir.items[0].file, "new.flac");
    }

    #[rstest]
    fn sticker_only_search_still_accepts_results(mut ctx: Ctx) {
        ctx.stickers_supported = crate::ctx::StickersSupport::Supported;
        let mut pane = SearchPane::new(&ctx);
        while !matches!(pane.inputs.focused(), InputType::Spinner(input) if input.key == inputs::LIKE_KEY)
        {
            pane.inputs.next_non_wrapping();
        }
        pane.inputs.activate_focused(&ctx);
        pane.search(&ctx);
        let request_id = pane.pending_search.expect("sticker-only search queued");
        finish_search(&mut pane, &ctx, request_id, "liked.flac");
        assert_eq!(pane.songs_dir.items[0].file, "liked.flac");
    }

    #[rstest]
    #[case(false, false)]
    #[case(true, false)]
    #[case(false, true)]
    #[case(true, true)]
    fn oi_opens_info_from_both_search_phases(
        #[case] browsing: bool,
        #[case] marked: bool,
        mut ctx: Ctx,
        app_event_channel: (Sender<AppEvent>, Receiver<AppEvent>),
    ) {
        ctx.app_event_sender = app_event_channel.0.clone();
        let mut pane = SearchPane::new(&ctx);
        pane.phase = if browsing {
            Phase::BrowseResults
        } else {
            Phase::Search
        };
        pane.songs_dir = Dir::new(
            (0..3)
                .map(|i| Song {
                    file: format!("search-{i}.flac"),
                    duration: Some(std::time::Duration::from_secs(60)),
                    ..Song::default()
                })
                .collect(),
        );
        if marked {
            pane.songs_dir.state.mark(1);
            pane.songs_dir.state.mark(2);
        }
        let mut action: ActionEvent = Arc::new(vec![CommonAction::ShowInfo.into()]).into();
        pane.handle_action(&mut action, &mut ctx)
            .expect("oi action");
        let mut modal = app_event_channel
            .1
            .try_iter()
            .find_map(|event| match event {
                AppEvent::UiEvent(crate::ui::UiAppEvent::Modal(modal)) => Some(modal),
                _ => None,
            })
            .expect("search info");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("terminal");
        terminal
            .draw(|frame| modal.render(frame, &mut ctx).expect("render info"))
            .expect("draw");
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        if marked {
            assert!(text.contains("Selection info"));
            assert!(text.contains("2:00"));
            assert!(!text.contains("search-0"));
        } else {
            assert!(text.contains("Song info"));
            assert!(text.contains("search-0.flac"));
        }
    }

    fn double_click(x: u16, y: u16) -> MouseEvent {
        MouseEvent {
            x,
            y,
            kind: MouseEventKind::DoubleClick,
        }
    }

    fn draw(pane: &mut SearchPane, ctx: &Ctx) {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).expect("terminal");
        terminal
            .draw(|frame| pane.render(frame, frame.area(), ctx).expect("render"))
            .expect("draw");
    }

    #[rstest]
    fn double_click_adds_only_what_was_clicked(
        mut ctx: Ctx,
        client_request_channel: (Sender<ClientRequest>, Receiver<ClientRequest>),
    ) {
        ctx.client_request_sender = client_request_channel.0.clone();
        let mut pane = SearchPane::new(&ctx);
        pane.songs_dir = Dir::new(vec![Song::default(); 2]);
        pane.phase = Phase::BrowseResults;
        draw(&mut pane, &ctx);
        let results = pane.column_areas[BrowserArea::Current];
        let form = pane.column_areas[BrowserArea::Previous];
        for (x, y, added) in [
            (results.x, results.y + 1, 1),
            (results.x, results.y + 2, 0),
            (form.x, form.y, 0),
        ] {
            pane.handle_mouse_event(double_click(x, y), &ctx)
                .expect("double click");
            assert_eq!(client_request_channel.1.try_iter().count(), added);
        }
    }

    #[rstest]
    fn double_click_below_the_form_activates_nothing(ctx: Ctx) {
        let mut pane = SearchPane::new(&ctx);
        draw(&mut pane, &ctx);
        let form = pane.column_areas[BrowserArea::Current];
        pane.handle_mouse_event(double_click(form.x, form.bottom() - 1), &ctx)
            .expect("double click");
        assert!(!ctx.input.is_insert_mode());
        pane.handle_mouse_event(double_click(form.x, form.y), &ctx)
            .expect("double click");
        assert!(ctx.input.is_insert_mode());
        // The box that was typed in is gone after this.
        pane.on_event(&mut UiEvent::ConfigChanged, true, &ctx)
            .expect("new config");
        assert!(!ctx.input.is_insert_mode());
    }
}
