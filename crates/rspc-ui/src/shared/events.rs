use std::{collections::HashSet, path::PathBuf, time::Duration};

use anyhow::Result;
use crossterm::event::KeyEvent;
use serde::{Deserialize, Serialize};

use super::{
    ipc::ipc_stream::IpcStream,
    lrc::LrcIndex,
    mouse_event::MouseEvent,
    mpd_query::{Continuation, MpdCommand, MpdQuery, MpdQueryResult, MpdQueryThen},
};
use crate::{
    config::{
        Config, Size,
        cli::{Command, RemoteCommandQuery},
        keys::Key,
        tabs::PaneType,
        theme::UiConfig,
    },
    mpd::{QueuePosition, commands::IdleEvent, version::Version},
    shared::{
        keys::ActionEvent,
        lrc::LrcMetadata,
        mpd_client_ext::QueuePlace,
        ytdlp::{
            DownloadId, YtDlpDownloadError, YtDlpDownloadResult, YtDlpHost, YtDlpItem,
            YtDlpPlaylist, YtDlpSearchItem,
        },
    },
    ui::{UiAppEvent, image::facade::EncodeData},
};

#[derive(Debug)]
pub(crate) enum ClientRequest {
    Query(MpdQuery),
    QueryThen(MpdQueryThen),
    Command(MpdCommand),
}

pub(crate) enum WorkRequest {
    IndexLyrics {
        lyrics_dir: String,
    },
    IndexSingleLrc {
        /// Absolute path to the lrc file
        path: PathBuf,
    },
    SearchYt {
        query: String,
        kind: YtDlpHost,
        limit: usize,
        interactive: bool,
        position: Option<QueuePosition>,
    },
    YtDlpDownload {
        id: DownloadId,
        url: YtDlpItem,
    },
    YtDlpResolvePlaylist {
        playlist: YtDlpPlaylist,
        place: QueuePlace,
    },
    Command(Command),
    ResizeImage(Box<dyn FnOnce() -> Result<EncodeData> + Send + Sync>),
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // the instances are short lived events, its fine.
pub(crate) enum WorkDone {
    LyricsIndexed {
        index: LrcIndex,
    },
    SingleLrcIndexed {
        path: PathBuf,
        metadata: Option<LrcMetadata>,
    },
    MpdCommandFinished {
        id: &'static str,
        target: Option<PaneType>,
        data: MpdQueryResult,
    },
    Continue(Continuation),
    ImageResized {
        data: Result<EncodeData>,
    },
    SearchYtResults {
        items: Vec<YtDlpSearchItem>,
        position: Option<QueuePosition>,
        interactive: bool,
    },
    YtDlpPlaylistResolved {
        urls: Vec<YtDlpItem>,
        place: QueuePlace,
    },
    YtDlpDownloaded {
        id: DownloadId,
        result: Result<YtDlpDownloadResult, YtDlpDownloadError>,
    },
    None,
}

// The instances are short lived events, boxing would most likely only hurt
// here.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub(crate) enum AppEvent {
    UserKeyInput(KeyEvent),
    UserMouseInput(MouseEvent),
    KeyTimeout,
    ActionResolved(ActionEvent),
    InsertModeFlush((Option<ActionEvent>, Vec<Key>)),
    Status(String, Level, Duration),
    InfoModal {
        message: Vec<String>,
        title: Option<String>,
        size: Option<Size>,
        replacement_id: Option<String>,
    },
    #[cfg(debug_assertions)]
    Log(Vec<u8>),
    IdleEvent(IdleEvent),
    RequestRender,
    Resized {
        columns: u16,
        rows: u16,
    },
    ResizedDebounced {
        columns: u16,
        rows: u16,
    },
    WorkDone(Result<WorkDone>),
    UiEvent(UiAppEvent),
    Reconnected {
        version: Version,
        commands: HashSet<String>,
    },
    LostConnection,
    TmuxHook {
        hook: String,
    },
    ConfigChanged {
        config: Box<Config>,
        keep_old_theme: bool,
    },
    ThemeChanged {
        theme: Box<UiConfig>,
    },
    RemoteSwitchTab {
        tab_name: String,
    },
    IpcQuery {
        stream: IpcStream,
        targets: Vec<RemoteCommandQuery>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Copy, Eq, Hash, PartialEq)]
pub enum Level {
    Trace,
    Debug,
    Warn,
    Error,
    Info,
}
