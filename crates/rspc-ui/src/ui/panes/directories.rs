use anyhow::{Context, Result};
use enum_map::EnumMap;
use itertools::Itertools;
use ratatui::{Frame, prelude::Rect, widgets::ListState};

use super::Pane;
use crate::{
    MpdQueryResult,
    config::{keys::CommonAction, tabs::PaneType},
    ctx::Ctx,
    mpd::{
        client::Client,
        commands::Song,
        mpd_client::{Filter, FilterKind, MpdClient, Tag},
    },
    shared::{keys::ActionEvent, mouse_event::MouseEvent, mpd_client_ext::Enqueue},
    ui::{
        UiEvent,
        browser::BrowserPane,
        dir_or_song::DirOrSong,
        dirstack::{DirStack, DirStackItem},
        input::InputResultEvent,
        modals::menu::remove_from_liked_songs,
        widgets::browser::{Browser, BrowserArea},
    },
};

#[derive(Debug)]
pub struct DirectoriesPane {
    stack: DirStack<DirOrSong, ListState>,
    browser: Browser<DirOrSong>,
    initialized: bool,
    rspc: bool,
    root: Option<&'static str>,
    target: PaneType,
}

const INIT: &str = "init";
const FETCH_DATA: &str = "fetch_data";
const LIKED_SONGS: &str = "Liked Songs";
const PLAYLISTS: &str = "Playlists";
const ALBUMS: &str = "Albums";
const ARTISTS: &str = "Artists";
const PEOPLE: &str = "People";
const LOCAL_PLAYLISTS: &str = "Local Playlists";
const PEOPLE_PROFILE_PREFIX: &str = "People/profile/";

impl DirectoriesPane {
    pub fn new(ctx: &Ctx) -> Self {
        Self {
            stack: DirStack::default(),
            browser: Browser::new(),
            initialized: false,
            rspc: ctx.is_rspc(),
            root: None,
            target: PaneType::Directories,
        }
    }

    pub fn liked_songs(ctx: &Ctx) -> Self {
        Self {
            root: Some(LIKED_SONGS),
            target: PaneType::LikedSongs,
            ..Self::new(ctx)
        }
    }

    fn is_liked_songs(&self) -> bool {
        self.root == Some(LIKED_SONGS)
            || self.rspc && matches!(self.stack.path().as_slice(), [root] if root == LIKED_SONGS)
    }

    fn request_library(&self, ctx: &Ctx) {
        // Plain MPD has no Liked Songs and would answer with an error.
        if self.root == Some(LIKED_SONGS) && !self.rspc {
            return;
        }
        let sort = ctx.config.directories_sort.clone();
        let playlist_display_mode = ctx.config.show_playlists_in_browser;
        if self.root.is_none() && self.rspc && !self.stack.path().is_empty() {
            // Keep the open folder in place instead of jumping back to root on every like/unlike.
            let path = self.stack.path().clone();
            let (request_path, is_playlist) = match self.stack.previous().and_then(|d| d.selected())
            {
                Some(DirOrSong::Dir {
                    full_path,
                    playlist,
                    ..
                }) if !full_path.is_empty() => (full_path.clone(), *playlist),
                _ => (path.to_string(), false),
            };
            let keep_server_order = request_path == LIKED_SONGS;
            ctx.query()
                .id(FETCH_DATA)
                .replace_id(INIT)
                .target(self.target.clone())
                .query(move |client| {
                    let mut data: Vec<_> = if is_playlist {
                        client
                            .list_playlist_info(&request_path, None)?
                            .into_iter()
                            .map(DirOrSong::Song)
                            .collect()
                    } else {
                        client
                            .lsinfo(Some(&request_path))?
                            .into_iter()
                            .filter_map(|value| value.into_dir_or_song(playlist_display_mode))
                            .collect()
                    };
                    if !is_playlist && !keep_server_order {
                        data.sort_by(|a, b| {
                            a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort))
                        });
                    }
                    Ok(MpdQueryResult::DirOrSong {
                        data,
                        path: Some(path),
                    })
                });
            return;
        }
        let root = self.root;
        ctx.query()
            .id(INIT)
            .replace_id(INIT)
            .target(self.target.clone())
            .query(move |client| {
                let mut data = client
                    .lsinfo(root)?
                    .into_iter()
                    .filter_map(|value| value.into_dir_or_song(playlist_display_mode))
                    .collect::<Vec<_>>();
                if root.is_none() {
                    data.sort_by(|a, b| a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort)));
                }
                Ok(MpdQueryResult::DirOrSong { data, path: None })
            });
    }

    fn request_path(&self, full_path: &str, next_path: &str) -> String {
        if self.rspc && !full_path.is_empty() {
            full_path.to_owned()
        } else {
            next_path.to_owned()
        }
    }
}

impl Pane for DirectoriesPane {
    fn owns_input_buffer(&self, id: crate::ui::input::BufferId) -> bool {
        self.stack.filter_buffer_ids().any(|buffer| buffer == id)
    }

    fn prefetch(&mut self, _area: Rect, ctx: &Ctx) -> Result<()> {
        self.before_show(ctx)
    }

    fn render(&mut self, frame: &mut Frame, area: Rect, ctx: &Ctx) -> anyhow::Result<()> {
        self.restore_sort(ctx);
        self.browser
            .render(area, frame.buffer_mut(), &mut self.stack, ctx);

        Ok(())
    }

    fn before_show(&mut self, ctx: &Ctx) -> Result<()> {
        if !self.initialized {
            self.rspc = ctx.is_rspc();
            self.request_library(ctx);
            self.initialized = true;
        }

        Ok(())
    }

    fn on_event(&mut self, event: &mut UiEvent, _is_visible: bool, ctx: &Ctx) -> Result<()> {
        match event {
            UiEvent::Database => {
                self.stack.invalidate_other_dirs();
                self.request_library(ctx);
            }
            UiEvent::Reconnected => {
                self.initialized = false;
                self.before_show(ctx)?;
            }
            _ => {}
        }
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
        if self.is_liked_songs() {
            match event.claim_common() {
                Some(CommonAction::Delete) => {
                    let paths = self
                        .items(false)
                        .filter_map(|(_, item)| item.as_song().map(|song| song.file.clone()))
                        .collect();
                    remove_from_liked_songs(ctx, paths)?;
                    return Ok(());
                }
                Some(_) => event.abandon(),
                None => {}
            }
        }
        self.handle_common_action(event, ctx)?;
        self.handle_global_action(event, ctx)?;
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
            (
                FETCH_DATA,
                MpdQueryResult::DirOrSong {
                    data,
                    path: Some(path),
                },
            ) => {
                self.stack_mut()
                    .replace_preserving_selection(path, data, ctx.config.scrolloff);
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            (INIT, MpdQueryResult::DirOrSong { data, path: _ }) => {
                let current = self.stack.current();
                let at_default_top = current.state.get_selected() == Some(0)
                    && current.state.offset() == 0
                    && current.marked().is_empty()
                    && !current.filter_active;
                if self.root.is_some() && !at_default_top && self.stack.path().is_empty() {
                    let root = self.stack.path().clone();
                    self.stack
                        .replace_preserving_selection(root, data, ctx.config.scrolloff);
                } else {
                    self.stack = DirStack::new(data);
                }
                self.fetch_data_internal(ctx)?;
                ctx.render()?;
            }
            _ => {}
        }
        self.restore_sort(ctx);
        Ok(())
    }
}

impl BrowserPane<DirOrSong> for DirectoriesPane {
    fn sort_context(&self) -> Option<String> {
        if self.root.is_some() {
            return Some("library:liked".into());
        }
        match self.stack.path().as_slice() {
            [root, playlist] if root == PLAYLISTS => Some(format!("playlist:{playlist}")),
            [root, album] if root == ALBUMS => Some(format!("album:{album}")),
            [root] if root == LIKED_SONGS => Some("library:liked".into()),
            _ => None,
        }
    }
    fn preview_sort_context(&self) -> Option<String> {
        let selected = self.stack.current().selected()?;
        match self.stack.path().as_slice() {
            [root] if root == PLAYLISTS => Some(format!("playlist:{}", selected.as_path())),
            [root] if root == ALBUMS => Some(format!("album:{}", selected.as_path())),
            [] if selected.as_path() == LIKED_SONGS => Some("library:liked".into()),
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

    fn cached_info(
        &self,
        item: &DirOrSong,
    ) -> Option<crate::ui::modals::info_list_modal::KeyValues> {
        if self.rspc
            && let DirOrSong::Dir { full_path, .. } = item
            && (matches!(
                full_path.as_str(),
                ALBUMS | ARTISTS | PLAYLISTS | PEOPLE | LOCAL_PLAYLISTS
            ) || full_path.starts_with(PEOPLE_PROFILE_PREFIX))
        {
            return None;
        }
        self.cached_song_info(item)
    }

    fn info_target(
        &self,
        item: &DirOrSong,
    ) -> Option<(crate::mpd::commands::library::SelectionKind, String)> {
        use crate::mpd::commands::library::SelectionKind;
        match item {
            DirOrSong::Dir {
                name,
                full_path,
                playlist,
                ..
            } => Some((
                if *playlist {
                    SelectionKind::Playlist
                } else {
                    SelectionKind::Path
                },
                if full_path.is_empty() {
                    name.clone()
                } else {
                    full_path.clone()
                },
            )),
            DirOrSong::Song(_) => None,
        }
    }

    fn list_songs_in_item(
        &self,
        item: DirOrSong,
    ) -> impl FnOnce(&mut Client<'_>) -> Result<Vec<Song>> + Clone + 'static {
        let rspc = self.rspc;
        move |client| {
            Ok(match item {
                DirOrSong::Dir {
                    full_path,
                    playlist: false,
                    ..
                } if rspc => client.selection_songs(&full_path)?,
                DirOrSong::Dir {
                    full_path,
                    playlist: false,
                    ..
                } => client.find(&[Filter::new_with_kind(
                    Tag::File,
                    &full_path,
                    FilterKind::StartsWith,
                )])?,
                DirOrSong::Dir {
                    full_path,
                    playlist: true,
                    ..
                } => client.list_playlist_info(&full_path, None)?,
                DirOrSong::Song(song) => vec![song],
            })
        }
    }

    fn fetch_data(&self, selected: &DirOrSong, ctx: &Ctx) -> Result<()> {
        match selected {
            DirOrSong::Dir {
                playlist: is_playlist,
                full_path,
                ..
            } => {
                let Some(next_path) = self.stack.next_path() else {
                    log::error!("Failed to move deeper inside dir. Next path is None");
                    return Ok(());
                };

                let is_playlist = *is_playlist;
                let request_path = self.request_path(full_path, &next_path.to_string());
                let keep_server_order = self.rspc && request_path == LIKED_SONGS;
                let playlist_display_mode = ctx.config.show_playlists_in_browser;

                let sort = ctx.config.directories_sort.clone();
                ctx.query()
                    .id(FETCH_DATA)
                    .replace_id("directories_data")
                    .target(self.target.clone())
                    .query(move |client| {
                        let mut data: Vec<_> = if is_playlist {
                            client
                                .list_playlist_info(&request_path, None)?
                                .into_iter()
                                .map(DirOrSong::Song)
                                .collect()
                        } else {
                            client
                                .lsinfo(Some(&request_path))
                                .context("Cannot list the directory")?
                                .into_iter()
                                .filter_map(|v| v.into_dir_or_song(playlist_display_mode))
                                .collect()
                        };
                        if !is_playlist && !keep_server_order {
                            data.sort_by(|a, b| {
                                a.with_custom_sort(&sort).cmp(&b.with_custom_sort(&sort))
                            });
                        }

                        Ok(MpdQueryResult::DirOrSong {
                            data,
                            path: Some(next_path),
                        })
                    });
            }
            DirOrSong::Song(_) => {}
        }
        Ok(())
    }

    fn enqueue<'a>(
        &self,
        items: impl Iterator<Item = &'a DirOrSong>,
    ) -> (Vec<Enqueue>, Option<usize>) {
        let hovered = self.stack.current().selected();
        let mut dir_or_playlist_found = false;
        let mut hovered_idx = None;
        let items = items
            .enumerate()
            .map(|(idx, item)| {
                if hovered.is_some_and(|selected| std::ptr::eq(selected, item)) {
                    hovered_idx = Some(idx);
                }
                match item {
                    DirOrSong::Dir {
                        full_path,
                        playlist: true,
                        ..
                    } => {
                        dir_or_playlist_found = true;
                        Enqueue::Playlist {
                            name: full_path.to_owned(),
                        }
                    }
                    DirOrSong::Dir {
                        full_path,
                        playlist: false,
                        ..
                    } => {
                        dir_or_playlist_found = true;
                        Enqueue::File {
                            path: full_path.to_owned(),
                        }
                    }
                    DirOrSong::Song(song) => Enqueue::File {
                        path: song.file.clone(),
                    },
                }
            })
            .collect_vec();

        // Playlists and directories become many songs, so a position in this list
        // would not be that of the hovered song.
        (
            items,
            (!dir_or_playlist_found).then_some(hovered_idx).flatten(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixtures::ctx;
    use rstest::rstest;

    #[rstest]
    fn people_paths_are_special_only_on_rspc_connections(mut ctx: Ctx) {
        let opaque = "People/profile/user/Alice";
        let display = "People/Alice";
        assert_eq!(
            DirectoriesPane::new(&ctx).request_path(opaque, display),
            display
        );
        ctx.supported_commands.insert("rspc_identity".into());
        assert_eq!(
            DirectoriesPane::new(&ctx).request_path(opaque, display),
            opaque
        );
    }

    /// Answers one request with this text and returns the request.
    fn answer(
        reply: &'static str,
        request: impl FnOnce(&mut Client<'_>) -> Result<Vec<Song>>,
    ) -> (String, Vec<Song>) {
        use std::{
            io::{BufRead, BufReader, Write},
            os::unix::net::UnixListener,
            time::Duration,
        };

        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("mpd");
        let listener = UnixListener::bind(&path).expect("listen");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("client");
            stream.write_all(b"OK MPD 0.24.0\n").expect("greeting");
            let mut lines = BufReader::new(stream.try_clone().expect("stream")).lines();
            loop {
                let line = lines.next().expect("request").expect("line");
                if line.starts_with("listplaylistinfo") {
                    stream.write_all(reply.as_bytes()).expect("reply");
                    return line;
                }
                stream.write_all(b"OK\n").expect("reply");
            }
        });
        let mut client = Client::init(
            crate::config::address::MpdAddress::SocketPath(path.display().to_string()),
            None,
            "",
            None,
            false,
            (Duration::from_secs(5), Duration::from_secs(5)),
        )
        .expect("connect");
        let songs = request(&mut client).expect("songs");
        (server.join().expect("server"), songs)
    }

    #[rstest]
    fn songs_of_a_playlist_file_in_a_folder_are_listed_by_its_path(ctx: Ctx) {
        let playlist = DirOrSong::Dir {
            name: "mix.m3u".into(),
            full_path: "folder/mix.m3u".into(),
            last_modified: chrono::Utc::now(),
            playlist: true,
        };
        let songs = DirectoriesPane::new(&ctx).list_songs_in_item(playlist);
        let (request, songs) = answer("file: song.flac\nOK\n", songs);
        assert!(request.contains("folder/mix.m3u"), "{request}");
        assert_eq!(songs[0].file, "song.flac");
    }
}
