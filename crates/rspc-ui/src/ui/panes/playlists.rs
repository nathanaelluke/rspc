use std::sync::Arc;

use anyhow::{Context, Result};
use enum_map::EnumMap;
use itertools::Itertools;
use ratatui::{Frame, prelude::Rect, widgets::ListState};

use super::Pane;
use crate::{
    MpdQueryResult,
    config::tabs::PaneType,
    ctx::Ctx,
    mpd::{
        client::Client,
        commands::Song,
        errors::MpdError,
        mpd_client::{MpdClient, SingleOrRange},
    },
    shared::{
        cmp::StringCompare,
        ext::btreeset_ranges::BTreeSetRanges,
        keys::ActionEvent,
        macros::{modal, status_error, status_info},
        mouse_event::MouseEvent,
        mpd_client_ext::MpdDelete,
    },
    status_warn,
    ui::{
        UiEvent,
        browser::{BrowserPane, MoveDirection},
        dir_or_song::DirOrSong,
        dirstack::{DirStack, DirStackItem, Path},
        input::InputResultEvent,
        modals::input_modal::InputModal,
        widgets::browser::{Browser, BrowserArea},
    },
};

#[cfg(test)]
mod tests;

#[derive(Debug)]
pub struct PlaylistsPane {
    stack: DirStack<DirOrSong, ListState>,
    browser: Browser<DirOrSong>,
    initialized: bool,
    /// Counts the moves inside playlists that were sent.
    moves: u64,
}

const INIT: &str = "init";
const REINIT: &str = "reinit";
const FETCH_DATA: &str = "fetch_data";

/// The playlists together with the songs of the one that is open.
#[derive(Debug)]
pub(crate) struct Refreshed {
    playlists: Vec<DirOrSong>,
    path: Path,
    songs: Vec<Song>,
    /// How many times songs had been moved when this was requested.
    moves: u64,
}

impl PlaylistsPane {
    pub fn new() -> Self {
        Self {
            stack: DirStack::default(),
            browser: Browser::new(),
            initialized: false,
            moves: 0,
        }
    }

    /// Shows changed playlists and keeps the place. An open playlist is only
    /// replaced once its songs are there too.
    fn refresh(
        &mut self,
        data: Vec<DirOrSong>,
        songs: Option<(Path, Vec<Song>)>,
        ctx: &Ctx,
    ) -> Result<()> {
        let previous = self.stack.previous();
        let root = previous.unwrap_or_else(|| self.stack.current());
        let mut new_stack = DirStack::new(data);
        new_stack
            .current_mut()
            .restore_selection(root, ctx.config.scrolloff);

        if previous.is_some()
            && let Some(path) = new_stack.next_path()
        {
            let songs = songs.filter(|(of, _)| *of == path).map(|(_, songs)| songs);
            let Some(songs) = songs else {
                let playlists = std::mem::take(&mut new_stack.current_mut().items);
                self.request_open_playlist(playlists, path, ctx);
                return Ok(());
            };
            let sort = ctx
                .collection_sorts
                .borrow()
                .get(&format!("playlist:{path}"));
            new_stack.insert(path, songs.into_iter().map(DirOrSong::Song).collect());
            new_stack.enter();
            new_stack.current_mut().sort_songs(
                sort,
                ctx.config.scrolloff,
                ctx.config.browser_song_sort.ignore_leading_the,
            );
            new_stack
                .current_mut()
                .restore_selection(self.stack.current(), ctx.config.scrolloff);
        }

        self.stack = new_stack;
        if self.stack.path().is_empty()
            && let Some(sel) = self.stack.current().selected()
        {
            self.fetch_data(sel, ctx)?;
        }
        ctx.render()?;
        Ok(())
    }

    fn request_open_playlist(&self, playlists: Vec<DirOrSong>, path: Path, ctx: &Ctx) {
        let moves = self.moves;
        ctx.query()
            .id(REINIT)
            .replace_id("open_playlist")
            .target(PaneType::Playlists)
            .query(move |client| {
                let songs = client.list_playlist_info(&path.to_string(), None)?;
                Ok(MpdQueryResult::PlaylistsRefreshed(Refreshed {
                    playlists,
                    path,
                    songs,
                    moves,
                }))
            });
    }

    /// The new order is shown right away. It is only loaded again if the player
    /// refuses it.
    fn send_moves(&mut self, playlist: String, moves: Vec<(SingleOrRange, usize)>, ctx: &Ctx) {
        self.moves += 1;
        let compare = StringCompare::from(ctx.config.browser_song_sort.as_ref());
        ctx.query()
            .id(REINIT)
            .target(PaneType::Playlists)
            .query(move |client| {
                for (from, to) in moves {
                    match client.move_in_playlist(&playlist, &from, to) {
                        Ok(()) => {}
                        Err(err @ MpdError::Mpd(_)) => {
                            status_error!("Cannot move songs: {}", err.detail_or_display());
                            return list_playlists(client, &compare);
                        }
                        Err(err) => return Err(err.into()),
                    }
                }
                Ok(MpdQueryResult::None)
            });
    }

    fn request_playlists(ctx: &Ctx, id: &'static str) {
        let compare = StringCompare::from(ctx.config.browser_song_sort.as_ref());
        ctx.query()
            .id(id)
            .target(PaneType::Playlists)
            .replace_id(id)
            .query(move |client| list_playlists(client, &compare));
    }
}

fn list_playlists(client: &mut Client<'_>, compare: &StringCompare) -> Result<MpdQueryResult> {
    let data = client
        .list_playlists()
        .context("Cannot list playlists")?
        .into_iter()
        .sorted_by(|a, b| compare.compare(&a.name, &b.name))
        .map(|playlist| DirOrSong::playlist_name_only(playlist.name))
        .collect();
    Ok(MpdQueryResult::DirOrSong { data, path: None })
}

impl Pane for PlaylistsPane {
    fn owns_input_buffer(&self, id: crate::ui::input::BufferId) -> bool {
        self.stack.filter_buffer_ids().any(|buffer| buffer == id)
    }

    fn prefetch(&mut self, _area: Rect, ctx: &Ctx) -> Result<()> {
        self.before_show(ctx)
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> Result<()> {
        self.restore_sort(ctx);
        self.browser
            .render(area, frame.buffer_mut(), &mut self.stack, ctx);

        Ok(())
    }

    fn before_show(&mut self, ctx: &Ctx) -> Result<()> {
        if !self.initialized {
            Self::request_playlists(ctx, INIT);
            self.initialized = true;
        }
        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, _is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::Reconnected => Self::request_playlists(ctx, INIT),
            UiEvent::Database | UiEvent::StoredPlaylist => Self::request_playlists(ctx, REINIT),
            _ => return Ok(()),
        }
        self.initialized = true;
        Ok(())
    }

    fn handle_mouse_event(&mut self, event: MouseEvent, ctx: &Ctx) -> Result<()> {
        self.handle_mouse_action(event, ctx)
    }

    fn handle_insert_mode(&mut self, kind: InputResultEvent, ctx: &mut Ctx) -> Result<()> {
        BrowserPane::handle_insert_mode(self, kind, ctx)?;
        Ok(())
    }

    fn handle_action(&mut self, event: &mut ActionEvent, ctx: &mut Ctx) -> Result<()> {
        self.handle_common_action(event, ctx)?;
        self.handle_global_action(event, ctx)?;
        Ok(())
    }

    fn on_query_finished(
        &mut self,
        id: &'static str,
        mpd_command: MpdQueryResult,
        _is_visible: bool,
        ctx: &Ctx,
    ) -> Result<()> {
        match (id, mpd_command) {
            (
                FETCH_DATA,
                MpdQueryResult::DirOrSong {
                    data,
                    path: Some(path),
                },
            ) => {
                self.stack_mut().insert(path, data);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            (INIT, MpdQueryResult::DirOrSong { data, .. }) => {
                self.stack = DirStack::new(data);
                if let Some(sel) = self.stack.current().selected() {
                    self.fetch_data(sel, ctx)?;
                }
                ctx.render()?;
            }
            (REINIT, MpdQueryResult::DirOrSong { data, .. }) => self.refresh(data, None, ctx)?,
            (REINIT, MpdQueryResult::PlaylistsRefreshed(answer)) => {
                let Refreshed {
                    playlists,
                    path,
                    songs,
                    moves,
                } = answer;
                // An older order would make the next move hit another song.
                let songs = (moves == self.moves).then_some((path, songs));
                self.refresh(playlists, songs, ctx)?;
            }
            _ => {}
        }
        self.restore_sort(ctx);
        Ok(())
    }
}

impl BrowserPane<DirOrSong> for PlaylistsPane {
    fn preview_sort_context(&self) -> Option<String> {
        if self.stack.path().is_empty() {
            self.stack
                .current()
                .selected()
                .map(|item| format!("playlist:{}", item.as_path()))
        } else {
            None
        }
    }
    fn sort_context(&self) -> Option<String> {
        match self.stack.path().as_slice() {
            [playlist] => Some(format!("playlist:{playlist}")),
            _ => None,
        }
    }
    fn stack(&self) -> &DirStack<DirOrSong, ListState> {
        &self.stack
    }

    fn stack_mut(&mut self) -> &mut DirStack<DirOrSong, ListState> {
        &mut self.stack
    }

    fn browser_areas(&self) -> EnumMap<BrowserArea, Rect> {
        self.browser.areas
    }

    fn info_target(
        &self,
        item: &DirOrSong,
    ) -> Option<(crate::mpd::commands::library::SelectionKind, String)> {
        match item {
            DirOrSong::Dir { name, .. } => Some((
                crate::mpd::commands::library::SelectionKind::Playlist,
                name.clone(),
            )),
            DirOrSong::Song(_) => None,
        }
    }

    fn list_songs_in_item(
        &self,
        item: DirOrSong,
    ) -> impl FnOnce(&mut Client<'_>) -> Result<Vec<Song>> + Clone + 'static {
        move |client| {
            Ok(match item {
                DirOrSong::Dir { name, .. } => client.list_playlist_info(&name, None)?,
                DirOrSong::Song(song) => vec![song],
            })
        }
    }

    fn fetch_data(&self, selected: &DirOrSong, ctx: &Ctx) -> Result<()> {
        match self.stack.path().as_slice() {
            [] => {
                let DirOrSong::Dir { name: playlist, .. } = selected else {
                    log::error!(selected:? = selected; "Expected playlist to be selected");
                    return Ok(());
                };
                let path = self.stack.next_path();
                let playlist = playlist.to_owned();
                ctx.query()
                    .id(FETCH_DATA)
                    .replace_id("playlists_data")
                    .target(PaneType::Playlists)
                    .query(move |client| {
                        let data = client
                            .list_playlist_info(&playlist, None)?
                            .into_iter()
                            .map(DirOrSong::Song)
                            .collect_vec();
                        Ok(MpdQueryResult::DirOrSong { data, path })
                    });
            }
            _ => {}
        }

        Ok(())
    }

    fn delete<'a>(&self, items: impl Iterator<Item = (usize, &'a DirOrSong)>) -> Vec<MpdDelete> {
        match self.stack().path().as_slice() {
            [playlist] => {
                let playlist: Arc<str> = Arc::from(playlist.as_str());
                items
                    // The client deletes from last to first, using backend positions.
                    .map(|(idx, item)| (self.stack.current().source_index(idx), item))
                    .sorted_by_key(|(idx, _)| *idx)
                    .filter_map(|(idx, item)| match item {
                        DirOrSong::Dir { .. } => None,
                        DirOrSong::Song(_) => Some(MpdDelete::SongInPlaylist {
                            playlist: Arc::clone(&playlist),
                            range: SingleOrRange::single(idx),
                        }),
                    })
                    .collect_vec()
            }
            [] => items
                .filter_map(|(_, item)| match item {
                    DirOrSong::Dir { name, .. } => Some(MpdDelete::Playlist { name: name.clone() }),
                    DirOrSong::Song(_) => None,
                })
                .collect_vec(),
            _ => Vec::new(),
        }
    }

    fn can_rename(&self, item: &DirOrSong) -> bool {
        matches!(item, DirOrSong::Dir { .. })
    }

    fn rename(item: &DirOrSong, ctx: &Ctx) -> Result<()> {
        match item {
            DirOrSong::Dir { name: d, .. } => {
                let current_name = d.clone();
                modal!(
                    ctx,
                    InputModal::with_value(ctx, &current_name)
                        .title("Rename playlist")
                        .confirm_label("Rename")
                        .input_label("New name:")
                        .on_confirm(move |ctx, new_value| {
                            if current_name != new_value {
                                let current_name = current_name.clone();
                                let new_value = new_value.to_owned();
                                ctx.command(move |client| {
                                    client.rename_playlist(&current_name, &new_value)?;
                                    status_info!(
                                        "Playlist '{}' renamed to '{}'",
                                        current_name,
                                        new_value
                                    );
                                    Ok(())
                                });
                            }
                            Ok(())
                        })
                );
            }
            DirOrSong::Song(_) => {}
        }

        Ok(())
    }

    fn move_selected(&mut self, direction: MoveDirection, ctx: &Ctx) -> Result<()> {
        if self.stack.current().has_sort() {
            status_warn!("Restore the playlist's original order before moving songs");
            return Ok(());
        }
        let Some(DirOrSong::Dir { name: playlist, .. }) =
            self.stack.previous().and_then(|p| p.selected())
        else {
            return Ok(());
        };

        if self.stack().current().marked().is_empty() {
            let Some(idx) = self
                .stack()
                .current()
                .selected_with_idx()
                .map(|(idx, _)| idx)
            else {
                status_warn!("Cannot move because no item is selected");
                return Ok(());
            };

            let new_idx = match direction {
                MoveDirection::Up => idx.saturating_sub(1),
                MoveDirection::Down => (idx + 1).min(self.stack().current().items.len() - 1),
            };

            if new_idx == idx {
                return Ok(());
            }
            let playlist = playlist.clone();
            self.send_moves(playlist, vec![(SingleOrRange::single(idx), new_idx)], ctx);
            self.stack_mut().current_mut().items.swap(idx, new_idx);
            self.stack_mut()
                .current_mut()
                .select_idx(new_idx, ctx.config.scrolloff);
        } else {
            match direction {
                MoveDirection::Up => {
                    if let Some(0) = self.stack().current().marked().first() {
                        return Ok(());
                    }
                }
                MoveDirection::Down => {
                    if let Some(last_idx) = self.stack().current().marked().last()
                        && *last_idx == self.stack().current().items.len() - 1
                    {
                        return Ok(());
                    }
                }
            }

            let playlist = playlist.clone();
            let ranges = self.stack().current().marked().ranges().collect_vec();
            let items = &mut self.stack.current_mut().items;
            for range in &ranges {
                let (first, last) = (*range.start(), *range.end());
                match direction {
                    MoveDirection::Up => items[first - 1..=last].rotate_left(1),
                    MoveDirection::Down => items[first..=last + 1].rotate_right(1),
                }
            }
            let moves = ranges
                .into_iter()
                .map(|range| {
                    let to = match direction {
                        MoveDirection::Up => range.start() - 1,
                        MoveDirection::Down => range.start() + 1,
                    };
                    (range.into(), to)
                })
                .collect();
            self.send_moves(playlist, moves, ctx);

            let marked = self.stack.current_mut().marked_mut();
            *marked = marked
                .iter()
                .map(|index| match direction {
                    MoveDirection::Up => index.saturating_sub(1),
                    MoveDirection::Down => index + 1,
                })
                .collect();
        }
        ctx.render()?;

        Ok(())
    }
}
