use std::{borrow::Cow, fmt::Write, ops::Range, sync::Arc};

use anyhow::{Context, bail};
use itertools::Itertools;
use strum::{Display, EnumDiscriminants, VariantArray};

use super::ToDescription;
use crate::{
    config::{tabs::TabName, utils::tilde_expand},
    mpd::{QueuePosition, commands::Song},
    shared::song_ext::SongsExt,
};

// Global actions

#[derive(Debug, Display, Clone, EnumDiscriminants, PartialEq, Eq)]
#[strum_discriminants(derive(VariantArray))]
pub enum GlobalAction {
    Quit,
    ShowHelp,
    ShowCurrentSongInfo,
    ShowOutputs,
    ShowDecoders,
    ShowDownloads,
    #[strum(to_string = "Partition({name:?})")]
    Partition {
        name: Option<String>,
        autocreate: bool,
    },
    AddRandom,
    NextTrack,
    PreviousTrack,
    Stop,
    ToggleRepeat,
    ToggleSingle,
    ToggleRandom,
    ToggleConsume,
    ToggleSingleOnOff,
    ToggleConsumeOnOff,
    TogglePause,
    VolumeUp,
    VolumeDown,
    CrossfadeUp,
    CrossfadeDown,
    SeekForward,
    SeekBack,
    SeekToStart,
    Update,
    Rescan,
    CommandMode,
    NextTab,
    PreviousTab,
    #[strum(to_string = "SwitchToTab({0})")]
    SwitchToTab(TabName),
    #[strum(to_string = "SwitchToTabIndex({0})")]
    SwitchToTabIndex(std::num::NonZeroUsize),
    Command {
        command: String,
        description: Option<String>,
    },
    ExternalCommand {
        command: Arc<Vec<String>>,
        description: Option<String>,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum GlobalActionFile {
    Quit,
    ShowHelp,
    ShowCurrentSongInfo,
    ShowOutputs,
    ShowDecoders,
    ShowDownloads,
    Partition {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        autocreate: bool,
    },
    NextTrack,
    PreviousTrack,
    Stop,
    ToggleRepeat,
    ToggleSingle,
    ToggleRandom,
    ToggleConsume,
    ToggleSingleOnOff,
    ToggleConsumeOnOff,
    TogglePause,
    VolumeUp,
    VolumeDown,
    CrossfadeUp,
    CrossfadeDown,
    SeekForward,
    SeekBack,
    SeekToStart,
    Update,
    Rescan,
    NextTab,
    PreviousTab,
    SwitchToTab(String),
    SwitchToTabIndex(std::num::NonZeroUsize),
    QueueTab,
    DirectoriesTab,
    ArtistsTab,
    AlbumsTab,
    PlaylistsTab,
    SearchTab,
    CommandMode,
    Command {
        command: String,
        description: Option<String>,
    },
    ExternalCommand {
        command: Vec<String>,
        description: Option<String>,
    },
    AddRandom,
}

impl From<GlobalActionFile> for GlobalAction {
    fn from(value: GlobalActionFile) -> Self {
        match value {
            GlobalActionFile::Quit => GlobalAction::Quit,
            GlobalActionFile::ShowOutputs => GlobalAction::ShowOutputs,
            GlobalActionFile::ShowDecoders => GlobalAction::ShowDecoders,
            GlobalActionFile::ShowCurrentSongInfo => GlobalAction::ShowCurrentSongInfo,
            GlobalActionFile::ShowDownloads => GlobalAction::ShowDownloads,
            GlobalActionFile::CommandMode => GlobalAction::CommandMode,
            GlobalActionFile::Command {
                command,
                description,
            } => GlobalAction::Command {
                command,
                description,
            },
            GlobalActionFile::ShowHelp => GlobalAction::ShowHelp,
            GlobalActionFile::NextTrack => GlobalAction::NextTrack,
            GlobalActionFile::PreviousTrack => GlobalAction::PreviousTrack,
            GlobalActionFile::Stop => GlobalAction::Stop,
            GlobalActionFile::ToggleRepeat => GlobalAction::ToggleRepeat,
            GlobalActionFile::ToggleRandom => GlobalAction::ToggleRandom,
            GlobalActionFile::ToggleSingle => GlobalAction::ToggleSingle,
            GlobalActionFile::TogglePause => GlobalAction::TogglePause,
            GlobalActionFile::SeekForward => GlobalAction::SeekForward,
            GlobalActionFile::SeekBack => GlobalAction::SeekBack,
            GlobalActionFile::SeekToStart => GlobalAction::SeekToStart,
            GlobalActionFile::Update => GlobalAction::Update,
            GlobalActionFile::Rescan => GlobalAction::Rescan,
            GlobalActionFile::VolumeDown => GlobalAction::VolumeDown,
            GlobalActionFile::VolumeUp => GlobalAction::VolumeUp,
            GlobalActionFile::CrossfadeDown => GlobalAction::CrossfadeDown,
            GlobalActionFile::CrossfadeUp => GlobalAction::CrossfadeUp,
            GlobalActionFile::PreviousTab => GlobalAction::PreviousTab,
            GlobalActionFile::NextTab => GlobalAction::NextTab,
            GlobalActionFile::ToggleConsume => GlobalAction::ToggleConsume,
            GlobalActionFile::SwitchToTab(name) => GlobalAction::SwitchToTab(name.into()),
            GlobalActionFile::SwitchToTabIndex(position) => {
                GlobalAction::SwitchToTabIndex(position)
            }
            GlobalActionFile::QueueTab => GlobalAction::SwitchToTab("Queue".into()),
            GlobalActionFile::DirectoriesTab => GlobalAction::SwitchToTab("Directories".into()),
            GlobalActionFile::ArtistsTab => GlobalAction::SwitchToTab("Artists".into()),
            GlobalActionFile::AlbumsTab => GlobalAction::SwitchToTab("Albums".into()),
            GlobalActionFile::PlaylistsTab => GlobalAction::SwitchToTab("Playlists".into()),
            GlobalActionFile::SearchTab => GlobalAction::SwitchToTab("Search".into()),
            GlobalActionFile::ExternalCommand {
                command,
                description,
            } => GlobalAction::ExternalCommand {
                command: Arc::new(
                    command
                        .into_iter()
                        .map(|v| tilde_expand(&v).into_owned())
                        .collect_vec(),
                ),
                description,
            },
            GlobalActionFile::AddRandom => GlobalAction::AddRandom,
            GlobalActionFile::ToggleSingleOnOff => GlobalAction::ToggleSingleOnOff,
            GlobalActionFile::ToggleConsumeOnOff => GlobalAction::ToggleConsumeOnOff,
            GlobalActionFile::Partition { name, autocreate } => {
                GlobalAction::Partition { name, autocreate }
            }
        }
    }
}

impl ToDescription for GlobalAction {
    fn to_description(&self) -> Cow<'static, str> {
        match self {
            GlobalAction::Quit => "Exit rspc".into(),
            GlobalAction::ShowOutputs => "Show MPD outputs config".into(),
            GlobalAction::ShowDecoders => "Show MPD decoder plugins".into(),
            GlobalAction::ShowCurrentSongInfo => {
                "Show metadata of the currently playing song in a modal popup".into()
            }
            GlobalAction::ShowDownloads => "Show current downloads".into(),
            GlobalAction::ToggleRepeat => "Toggle repeat".into(),
            GlobalAction::ToggleSingle => {
                "Whether to stop playing after single track or repeat track/playlist when repeat is on".into()
            }
            GlobalAction::ToggleRandom => "Toggles random playback".into(),
            GlobalAction::ToggleConsume => "Remove song from the queue after playing".into(),
            GlobalAction::TogglePause => "Pause/Unpause playback".into(),
            GlobalAction::Stop => "Stop playback".into(),
            GlobalAction::VolumeUp => "Raise volume".into(),
            GlobalAction::VolumeDown => "Lower volume".into(),
            GlobalAction::CrossfadeUp => "Increase crossfade duration".into(),
            GlobalAction::CrossfadeDown => "Decrease crossfade duration".into(),
            GlobalAction::NextTrack => "Play next track in the queue".into(),
            GlobalAction::PreviousTrack => "Play previous track in the queue".into(),
            GlobalAction::SeekForward => "Seek currently playing track forwards".into(),
            GlobalAction::SeekBack => "Seek currently playing track backwards".into(),
            GlobalAction::SeekToStart => "Seek to the beginning of the currently playing track".into(),
            GlobalAction::Update => "Update music library".into(),
            GlobalAction::Rescan => "Rescan music library (incl. unmodified files)".into(),
            GlobalAction::NextTab => "Switch to next tab".into(),
            GlobalAction::PreviousTab => "Switch to previous tab".into(),
            GlobalAction::SwitchToTab(name) => Cow::Owned(format!("Switch directly to {name} tab")),
            GlobalAction::SwitchToTabIndex(position) => format!("Switch to tab at position {position}").into(),
            GlobalAction::ShowHelp => "Show keybinds".into(),
            GlobalAction::CommandMode => "Enter command mode".into(),
            GlobalAction::Command { description: None, .. } => "Execute a command".into(),
            GlobalAction::Command { description: Some(desc), .. } => Cow::Owned(desc.to_owned()),
            GlobalAction::ExternalCommand { description: None, .. } => {
                "Execute an external command".into()
            }
            GlobalAction::ExternalCommand { description: Some(desc), .. } => Cow::Owned(desc.clone()),
            GlobalAction::AddRandom => "Add random songs to the queue".into(),
            GlobalAction::ToggleSingleOnOff => "Toggle single mode on or off, skipping oneshot".into(),
            GlobalAction::ToggleConsumeOnOff => "Toggle consume mode on or off, skipping oneshot".into(),
            GlobalAction::Partition { name: Some(name), .. }=> format!("Switch to '{name}' partition").into(),
            GlobalAction::Partition { name: None, .. }=> "Open partition management modal".into(),
        }
    }
}

// Logs actions
#[cfg(debug_assertions)]
#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum LogsActionsFile {
    Clear,
    ToggleScroll,
}

#[cfg(debug_assertions)]
#[derive(Debug, Display, Clone, Copy, PartialEq, Eq)]
pub enum LogsActions {
    Clear,
    ToggleScroll,
}

#[cfg(debug_assertions)]
impl From<LogsActionsFile> for LogsActions {
    fn from(value: LogsActionsFile) -> Self {
        match value {
            LogsActionsFile::Clear => LogsActions::Clear,
            LogsActionsFile::ToggleScroll => LogsActions::ToggleScroll,
        }
    }
}

#[cfg(debug_assertions)]
impl ToDescription for LogsActions {
    fn to_description(&self) -> Cow<'static, str> {
        match self {
            LogsActions::Clear => "Clear logs",
            LogsActions::ToggleScroll => "Toggle automatic scrolling when log gets added",
        }
        .into()
    }
}

// Queue actions

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum QueueActionsFile {
    Delete,
    DeleteAll,
    Play,
    #[deprecated(since = "0.1.0")]
    Save,
    #[deprecated(since = "0.1.0")]
    AddToPlaylist,
    #[deprecated(since = "0.1.0")]
    ShowInfo,
    JumpToCurrent,
    Shuffle,
    SortByColumn(usize),
}

#[derive(Debug, Display, Clone, Copy, EnumDiscriminants, PartialEq, Eq)]
#[strum_discriminants(derive(VariantArray))]
pub enum QueueActions {
    Delete,
    DeleteAll,
    Play,
    JumpToCurrent,
    Shuffle,
    Unused,
    SortByColumn(usize),
}

impl TryFrom<QueueActionsFile> for QueueActions {
    type Error = anyhow::Error;

    fn try_from(value: QueueActionsFile) -> Result<Self, Self::Error> {
        match value {
            QueueActionsFile::Delete => Ok(QueueActions::Delete),
            QueueActionsFile::DeleteAll => Ok(QueueActions::DeleteAll),
            QueueActionsFile::Play => Ok(QueueActions::Play),
            QueueActionsFile::Save => Ok(QueueActions::Unused),
            QueueActionsFile::AddToPlaylist => Ok(QueueActions::Unused),
            QueueActionsFile::ShowInfo => Ok(QueueActions::Unused),
            QueueActionsFile::JumpToCurrent => Ok(QueueActions::JumpToCurrent),
            QueueActionsFile::Shuffle => Ok(QueueActions::Shuffle),
            QueueActionsFile::SortByColumn(idx) => {
                let idx = idx.checked_sub(1);
                let idx = idx.ok_or_else(|| {
                    anyhow::anyhow!("Column index for SortByColumn must be 1 or higher")
                })?;

                Ok(QueueActions::SortByColumn(idx))
            }
        }
    }
}

impl ToDescription for QueueActions {
    fn to_description(&self) -> Cow<'static, str> {
        match self {
            QueueActions::Delete => "Remove song under cursor from the queue".into(),
            QueueActions::DeleteAll => "Clear current queue".into(),
            QueueActions::Play => "Play song under cursor".into(),
            QueueActions::Unused => "unused".into(),
            QueueActions::JumpToCurrent => {
                "Moves the cursor in Queue table to the currently playing song".into()
            }
            QueueActions::Shuffle => "Shuffles the current queue".into(),
            QueueActions::SortByColumn(idx) => {
                format!("Sort the queue by column {}", idx + 1).into()
            }
        }
    }
}

// GX actions

#[derive(
    Debug,
    Display,
    serde::Serialize,
    serde::Deserialize,
    Clone,
    Copy,
    EnumDiscriminants,
    PartialEq,
    Eq,
)]
#[strum_discriminants(derive(VariantArray))]
pub enum GxActions {
    // The first beta called these by other names.
    #[serde(alias = "NextMap", alias = "NextDimension")]
    NextView,
    #[serde(alias = "PreviousMap", alias = "NextUpDimension")]
    PreviousView,
    Reset,
}

impl ToDescription for GxActions {
    fn to_description(&self) -> Cow<'static, str> {
        match self {
            GxActions::NextView => "Arrange the galaxy by something else",
            GxActions::Reset => "Clear all GX boxes",
            GxActions::PreviousView => "Arrange the galaxy by the previous thing",
        }
        .into()
    }
}

#[derive(
    Debug,
    Display,
    Default,
    serde::Serialize,
    serde::Deserialize,
    PartialEq,
    Eq,
    Clone,
    Copy,
    Ord,
    PartialOrd,
)]
pub enum Position {
    AfterCurrentSong,
    BeforeCurrentSong,
    AfterCurrentAlbum,
    BeforeCurrentAlbum,
    StartOfQueue,
    #[default]
    EndOfQueue,
    Replace,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq, Eq)]
pub enum AddKind {
    Modal(Vec<(String, AddOpts)>),
    Action(AddOpts),
}

impl std::fmt::Display for AddKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddKind::Modal(modal) => write!(f, "Modal with {} options", modal.len()),
            AddKind::Action(opts) => write!(
                f,
                "position: {}, autoplay: {}, all: {}",
                opts.position, opts.autoplay, opts.all
            ),
        }
    }
}

impl Default for AddKind {
    fn default() -> Self {
        let option = |label: &str, position, autoplay| {
            let options = AddOpts {
                autoplay,
                position,
                all: false,
            };
            (label.to_owned(), options)
        };
        AddKind::Modal(vec![
            option(
                "At the end of queue",
                Position::EndOfQueue,
                AutoplayKind::None,
            ),
            option(
                "At the start of queue",
                Position::StartOfQueue,
                AutoplayKind::None,
            ),
            option(
                "After the current song",
                Position::AfterCurrentSong,
                AutoplayKind::None,
            ),
            option("Replace the queue", Position::Replace, AutoplayKind::None),
            option(
                "Replace the queue and play",
                Position::Replace,
                AutoplayKind::First,
            ),
        ])
    }
}

#[derive(
    Debug,
    Default,
    Display,
    serde::Serialize,
    serde::Deserialize,
    PartialEq,
    Eq,
    Clone,
    Copy,
    Ord,
    PartialOrd,
)]
pub enum AutoplayKind {
    First,
    #[default]
    Hovered,
    HoveredOrFirst,
    None,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(default)]
pub struct AddOpts {
    pub autoplay: AutoplayKind,
    pub all: bool,
    pub position: Position,
}

impl AddOpts {
    pub fn autoplay_idx_and_queue_position(
        self,
        queue: &[Song],
        current_song_idx: Option<usize>,
        hovered_song_idx: Option<usize>,
    ) -> anyhow::Result<(Option<usize>, Option<QueuePosition>)> {
        Ok((
            self.autoplay_idx(queue, current_song_idx, hovered_song_idx)?,
            self.queue_position(queue, current_song_idx)?,
        ))
    }

    fn queue_position(
        self,
        queue: &[Song],
        current_song_idx: Option<usize>,
    ) -> anyhow::Result<Option<QueuePosition>> {
        Ok(match self.position {
            Position::AfterCurrentSong => Some(QueuePosition::RelativeAdd(0)),
            Position::BeforeCurrentSong => Some(QueuePosition::RelativeSub(0)),
            Position::AfterCurrentAlbum => Some(QueuePosition::Absolute(
                current_album(queue, current_song_idx)?.end,
            )),
            Position::BeforeCurrentAlbum => Some(QueuePosition::Absolute(
                current_album(queue, current_song_idx)?.start,
            )),
            Position::StartOfQueue => Some(QueuePosition::Absolute(0)),
            Position::EndOfQueue | Position::Replace => None,
        })
    }

    fn autoplay_idx(
        self,
        queue: &[Song],
        current_song_idx: Option<usize>,
        hovered_song_idx: Option<usize>,
    ) -> anyhow::Result<Option<usize>> {
        let offset = match self.autoplay {
            AutoplayKind::First => Some(0),
            AutoplayKind::Hovered => hovered_song_idx,
            AutoplayKind::HoveredOrFirst => Some(hovered_song_idx.unwrap_or(0)),
            AutoplayKind::None => return Ok(None),
        };
        let first_added = match self.position {
            Position::AfterCurrentSong => {
                current_song_idx.context("No current song to queue after")? + 1
            }
            Position::BeforeCurrentSong => {
                current_song_idx.context("No current song to queue before")?
            }
            Position::AfterCurrentAlbum => current_album(queue, current_song_idx)?.end,
            Position::BeforeCurrentAlbum => current_album(queue, current_song_idx)?.start,
            Position::StartOfQueue | Position::Replace => 0,
            Position::EndOfQueue => queue.len(),
        };
        Ok(offset.map(|offset| first_added + offset))
    }
}

/// The queue positions of the album that the current song is part of.
fn current_album(queue: &[Song], current_song_idx: Option<usize>) -> anyhow::Result<Range<usize>> {
    let current = current_song_idx.context("No current song to queue around its album")?;
    queue
        .to_album_ranges()
        .find(|range| range.contains(&current))
        .context("Current song's album range not found")
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum RateKind {
    Modal {
        #[serde(default = "crate::config::defaults::rating_options")]
        values: Vec<i32>,
        #[serde(default = "crate::config::defaults::bool::<true>")]
        custom: bool,
        #[serde(default = "crate::config::defaults::bool::<true>")]
        like: bool,
    },
    Value(i32),
    Like(),
    Dislike(),
    Neutral(),
}

impl Default for RateKind {
    fn default() -> Self {
        RateKind::Modal {
            values: crate::config::defaults::rating_options(),
            custom: true,
            like: true,
        }
    }
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq)]
pub enum DuplicateStrategy {
    All,
    None,
    NonDuplicate,
    #[default]
    Ask,
}

impl DuplicateStrategy {
    fn description(self) -> &'static str {
        match self {
            Self::All => "All songs will be added if any already exist in the target playlist.",
            Self::None => "No songs will be added if any already exist in the target playlist.",
            Self::NonDuplicate => {
                "Only non-duplicate songs will be added if any already exist in the target playlist."
            }
            Self::Ask => {
                "A modal asking what to do will be shown if any songs already exist in the target playlist."
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum SaveKind {
    Modal {
        #[serde(default)]
        all: bool,
        #[serde(default)]
        duplicates_strategy: DuplicateStrategy,
    },
    Playlist {
        name: String,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        duplicates_strategy: DuplicateStrategy,
    },
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum DeleteKind {
    Modal {
        #[serde(default)]
        all: bool,
        #[serde(default = "crate::config::defaults::bool::<true>")]
        confirmation: bool,
    },
    Playlist {
        name: String,
        #[serde(default)]
        all: bool,
        #[serde(default = "crate::config::defaults::bool::<true>")]
        confirmation: bool,
    },
}

impl Default for SaveKind {
    fn default() -> Self {
        SaveKind::Modal {
            all: false,
            duplicates_strategy: DuplicateStrategy::default(),
        }
    }
}

impl Default for DeleteKind {
    fn default() -> Self {
        DeleteKind::Modal {
            all: false,
            confirmation: true,
        }
    }
}

// Common actions

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone, PartialEq)]
pub enum CommonActionFile {
    ToggleLikedSongs,
    AddToLikedSongs {
        #[serde(default)]
        current: bool,
    },
    Sort {
        by: crate::config::sort_mode::SongSortKey,
    },
    ReverseSort,
    Down,
    Up,
    Right,
    Left,
    PaneDown,
    PaneUp,
    PaneRight,
    PaneLeft,
    MoveDown,
    MoveUp,
    DownHalf,
    UpHalf,
    PageUp,
    PageDown,
    Top,
    Bottom,
    EnterSearch,
    NextResult,
    PreviousResult,
    Select,
    SelectRange,
    InvertSelection,
    Delete,
    Rename,
    Close,
    Confirm,
    FocusInput,
    Add,
    AddAll,
    AddReplace,
    AddAllReplace,
    Insert,
    InsertAll,
    AddOptions {
        #[serde(default)]
        kind: AddKind,
    },
    ShowInfo,
    ContextMenu {},
    Rate {
        #[serde(default)]
        kind: RateKind,
        #[serde(default)]
        current: bool,
        #[serde(default = "crate::config::defaults::i32::<0>")]
        min_rating: i32,
        #[serde(default = "crate::config::defaults::i32::<10>")]
        max_rating: i32,
    },
    Save {
        #[serde(default)]
        kind: SaveKind,
    },
    DeleteFromPlaylist {
        #[serde(default)]
        kind: DeleteKind,
    },
}

#[derive(Debug, Display, Clone, EnumDiscriminants, PartialEq)]
#[strum_discriminants(derive(VariantArray))]
pub enum CommonAction {
    ToggleLikedSongs,
    AddToLikedSongs {
        current: bool,
    },
    Sort {
        by: crate::config::sort_mode::SongSortKey,
    },
    ReverseSort,
    Down,
    Up,
    Right,
    Left,
    PaneDown,
    PaneUp,
    PaneRight,
    PaneLeft,
    MoveDown,
    MoveUp,
    DownHalf,
    UpHalf,
    PageUp,
    PageDown,
    Top,
    Bottom,
    EnterSearch,
    NextResult,
    PreviousResult,
    Select,
    SelectRange,
    InvertSelection,
    Delete,
    Rename,
    Close,
    Confirm,
    FocusInput,
    #[strum(to_string = "AddOptions({kind})")]
    AddOptions {
        kind: AddKind,
    },
    ShowInfo,
    ContextMenu,
    Rate {
        kind: RateKind,
        current: bool,
        min_rating: i32,
        max_rating: i32,
    },
    Save {
        kind: SaveKind,
    },
    DeleteFromPlaylist {
        kind: DeleteKind,
    },
}

fn like_description(current: bool, state: &str) -> Cow<'static, str> {
    let song = if current {
        "the currently playing song"
    } else {
        "the song under the cursor"
    };
    format!("Set the like state of {song} to {state}").into()
}

impl ToDescription for CommonAction {
    fn to_description(&self) -> Cow<'static, str> {
        match self {
            CommonAction::Sort { by } => format!("Sort songs by {by}").into(),
            CommonAction::ReverseSort => "Reverse the song view order".into(),
            CommonAction::ToggleLikedSongs => "Toggle Spotify Liked Songs for selected or marked songs".into(),
            CommonAction::AddToLikedSongs { current: false } => "Add selected or marked songs to Spotify Liked Songs".into(),
            CommonAction::AddToLikedSongs { current: true } => "Add the currently playing song to Spotify Liked Songs".into(),
            CommonAction::Up => "Go up".into(),
            CommonAction::Down => "Go down".into(),
            CommonAction::UpHalf => "Jump by half a screen up".into(),
            CommonAction::DownHalf => "Jump by half a screen down".into(),
            CommonAction::PageUp => "Jump a screen up".into(),
            CommonAction::PageDown => "Jump a screen down".into(),
            CommonAction::MoveUp => "Move current item up, for example song in a queue".into(),
            CommonAction::MoveDown => "Move current item down, for example song in a queue".into(),
            CommonAction::Right => "Go right".into(),
            CommonAction::Left => "Go left".into(),
            CommonAction::Top => "Jump all the way to the top".into(),
            CommonAction::Bottom => "Jump all the way to the bottom".into(),
            CommonAction::EnterSearch => "Enter search mode".into(),
            CommonAction::NextResult => "When a filter is active, jump to the next result".into(),
            CommonAction::PreviousResult => "When a filter is active, jump to the previous result".into(),
            CommonAction::Select => {
                "Mark current item as selected in the browser, useful for example when you want to add multiple songs to a playlist".into()
            }
            CommonAction::SelectRange => "Start or finish a contiguous selection; move the cursor to extend it".into(),
            CommonAction::InvertSelection => "Inverts the current selected items".into(),
            CommonAction::Delete => {
                "Delete selected items. In Liked Songs, remove selected or marked songs from Spotify Liked Songs".into()
            }
            CommonAction::Rename => "Rename. Currently only for playlists".into(),
            CommonAction::Close => {
                "Close/Stop whatever action is currently going on. Cancel filter, close a modal, etc.".into()
            }
            CommonAction::Confirm => {
                "Confirm whatever action is currently going on. In browser panes it either enters a directory or replaces the queue with the songs in the list and plays from the one under cursor".into()
            }
            CommonAction::FocusInput => {
                "Focuses textbox if any is on the screen and is not focused".into()
            }
            CommonAction::PaneDown => "Focus the pane below the current one".into(),
            CommonAction::PaneUp => "Focus the pane above the current one".into(),
            CommonAction::PaneRight => "Focus the pane to the right of the current one".into(),
            CommonAction::PaneLeft => "Focus the pane to the left of the current one".into(),
            CommonAction::AddOptions { kind: AddKind::Modal(items) } => format!("Open add menu modal with {} options", items.len()).into(),
            CommonAction::AddOptions { kind: AddKind::Action(opts) } => {
                let mut buf = String::from("Add");
                if opts.all {
                    buf.push_str(" all items");
                } else {
                    buf.push_str(" item");
                }
                buf.push_str(match opts.position {
                    Position::AfterCurrentSong => " after the current song",
                    Position::BeforeCurrentSong => " before the current song",
                    Position::AfterCurrentAlbum => " after the current album",
                    Position::BeforeCurrentAlbum => " before the current album",
                    Position::StartOfQueue => " at the start of the queue",
                    Position::EndOfQueue => " at the end of the queue",
                    Position::Replace => " and replace the queue",
                });

                buf.push_str(match opts.autoplay {
                    AutoplayKind::First => " and play the first item",
                    AutoplayKind::Hovered => " and play the hovered item",
                    AutoplayKind::HoveredOrFirst => " and play hovered item or first if no song is hovered",
                    AutoplayKind::None => "",
                });

                buf.into()
            },
            CommonAction::ShowInfo => "Show info about item under cursor in a modal popup".into(),
            CommonAction::ContextMenu => "Show context menu".into(),
            CommonAction::Rate { kind: RateKind::Modal { .. }, current, .. } => {
                let mut buf = String::from("Open a modal popup with song rating options");
                if *current {
                    buf.push_str(" for the currently playing song");
                }
                buf.into()
            },
            CommonAction::Rate { kind: RateKind::Value(val), current, ..  } => {
                if *current {
                    format!("Set currently playing song's rating to {val}")
                } else {
                    format!("Set song rating to {val}")
                }.into()
            }
            CommonAction::Rate { kind: RateKind::Like(), current, .. } => like_description(*current, "like"),
            CommonAction::Rate { kind: RateKind::Dislike(), current, .. } => like_description(*current, "dislike"),
            CommonAction::Rate { kind: RateKind::Neutral(), current, .. } => like_description(*current, "neutral"),
            CommonAction::Save { kind: SaveKind::Modal { all, duplicates_strategy } } => {
                let mut buf = String::from("Open a modal popup with options to save ");
                if *all {
                    buf.push_str("all items");
                } else {
                    buf.push_str("the item under cursor");
                }
                buf.push_str(" to either a new or existing playlist. ");

                buf.push_str(duplicates_strategy.description());

                buf.into()
            },
            CommonAction::Save { kind: SaveKind::Playlist { name, all, duplicates_strategy } } => {
                let mut buf = String::from("Save ");
                if *all {
                    buf.push_str("all items");
                } else {
                    buf.push_str("the item under cursor");
                }

                write!(buf, " to playlist '{name}'. ").expect("Write to string buf should never fail.");

                buf.push_str(duplicates_strategy.description());

                buf.into()
            }
            CommonAction::DeleteFromPlaylist { kind: DeleteKind::Modal { all, confirmation } } => {
                let mut buf = String::from("Open a modal popup to delete ");
                if *all {
                    buf.push_str("all items");
                } else {
                    buf.push_str("the item under cursor");
                }
                if *confirmation {
                    buf.push_str(" with a confirmation");
                } else {
                    buf.push_str(" without confirmation");
                }
                buf.push_str(" from the selected playlist.");

                buf.into()
            }
            CommonAction::DeleteFromPlaylist { kind: DeleteKind::Playlist { name ,all, confirmation } } => {
                let mut buf = String::from("Delete ");
                if *all {
                    buf.push_str("all items");
                } else {
                    buf.push_str("the item under cursor");
                }

                write!(buf, " from playlist '{name}'. ").expect("Write to string buf should never fail.");

                if *confirmation {
                    buf.push_str("With a confirmation.");
                } else {
                    buf.push_str("Without confirmation.");
                }

                buf.into()
            }
        }
    }
}

impl TryFrom<CommonActionFile> for CommonAction {
    type Error = anyhow::Error;

    fn try_from(value: CommonActionFile) -> Result<Self, Self::Error> {
        let add = |position, all| CommonAction::AddOptions {
            kind: AddKind::Action(AddOpts {
                autoplay: AutoplayKind::None,
                position,
                all,
            }),
        };
        Ok(match value {
            CommonActionFile::ToggleLikedSongs => CommonAction::ToggleLikedSongs,
            CommonActionFile::AddToLikedSongs { current } => {
                CommonAction::AddToLikedSongs { current }
            }
            CommonActionFile::Sort { by } => CommonAction::Sort { by },
            CommonActionFile::ReverseSort => CommonAction::ReverseSort,
            CommonActionFile::Up => CommonAction::Up,
            CommonActionFile::Down => CommonAction::Down,
            CommonActionFile::UpHalf => CommonAction::UpHalf,
            CommonActionFile::DownHalf => CommonAction::DownHalf,
            CommonActionFile::PageUp => CommonAction::PageUp,
            CommonActionFile::PageDown => CommonAction::PageDown,
            CommonActionFile::MoveUp => CommonAction::MoveUp,
            CommonActionFile::MoveDown => CommonAction::MoveDown,
            CommonActionFile::Right => CommonAction::Right,
            CommonActionFile::Left => CommonAction::Left,
            CommonActionFile::Top => CommonAction::Top,
            CommonActionFile::Bottom => CommonAction::Bottom,
            CommonActionFile::EnterSearch => CommonAction::EnterSearch,
            CommonActionFile::NextResult => CommonAction::NextResult,
            CommonActionFile::PreviousResult => CommonAction::PreviousResult,
            CommonActionFile::Select => CommonAction::Select,
            CommonActionFile::SelectRange => CommonAction::SelectRange,
            CommonActionFile::InvertSelection => CommonAction::InvertSelection,
            CommonActionFile::Add => add(Position::EndOfQueue, false),
            CommonActionFile::AddReplace => add(Position::Replace, false),
            CommonActionFile::Insert => add(Position::AfterCurrentSong, false),
            CommonActionFile::InsertAll => add(Position::AfterCurrentSong, true),
            CommonActionFile::AddAll => add(Position::EndOfQueue, true),
            CommonActionFile::AddAllReplace => add(Position::Replace, true),
            CommonActionFile::Delete => CommonAction::Delete,
            CommonActionFile::Rename => CommonAction::Rename,
            CommonActionFile::Close => CommonAction::Close,
            CommonActionFile::Confirm => CommonAction::Confirm,
            CommonActionFile::FocusInput => CommonAction::FocusInput,
            CommonActionFile::PaneUp => CommonAction::PaneUp,
            CommonActionFile::PaneDown => CommonAction::PaneDown,
            CommonActionFile::PaneLeft => CommonAction::PaneLeft,
            CommonActionFile::PaneRight => CommonAction::PaneRight,
            CommonActionFile::ShowInfo => CommonAction::ShowInfo,
            CommonActionFile::AddOptions { kind } => CommonAction::AddOptions { kind },
            CommonActionFile::ContextMenu {} => CommonAction::ContextMenu,
            CommonActionFile::Rate {
                kind,
                current,
                min_rating,
                max_rating,
            } => {
                match &kind {
                    RateKind::Modal {
                        values,
                        custom,
                        like,
                    } => {
                        if values.is_empty() && !custom && !like {
                            bail!(
                                "At least one of 'values', 'custom' or 'like' must be set for rating modal"
                            );
                        }

                        if values.iter().any(|value| *value < min_rating) {
                            bail!("Rating must be at least {min_rating}");
                        }
                        if values.iter().any(|value| *value > max_rating) {
                            bail!("Rating must be at most {max_rating}");
                        }
                    }
                    RateKind::Value(v) if *v < min_rating || *v > max_rating => {
                        bail!("Rating must be between {min_rating} and {max_rating}");
                    }
                    _ => {}
                }
                CommonAction::Rate {
                    kind,
                    current,
                    min_rating,
                    max_rating,
                }
            }
            CommonActionFile::Save { kind } => CommonAction::Save { kind },
            CommonActionFile::DeleteFromPlaylist { kind } => {
                CommonAction::DeleteFromPlaylist { kind }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{QueueActions, QueueActionsFile, ToDescription};

    #[test]
    fn sort_by_column_is_described_with_the_configured_number() {
        let action = QueueActions::try_from(QueueActionsFile::SortByColumn(1)).expect("column 1");
        assert_eq!(action, QueueActions::SortByColumn(0));
        assert_eq!(action.to_description(), "Sort the queue by column 1");
        assert!(QueueActions::try_from(QueueActionsFile::SortByColumn(0)).is_err());
    }
}
