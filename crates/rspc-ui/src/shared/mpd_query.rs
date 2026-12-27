use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use crossbeam::channel::Sender;
use ratatui::{style::Style, widgets::ListItem};

use super::{events::AppEvent, mpd_client_ext::PartitionedOutput};
use crate::{
    config::tabs::PaneType,
    ctx::Ctx,
    mpd::{
        client::Client,
        commands::{Decoder, IdleEvent, Song, Status, Volume},
        mpd_client::MpdClient,
    },
    shared::{events::ClientRequest, macros::try_skip},
    ui::{dir_or_song::DirOrSong, dirstack::Path},
};

pub const EXTERNAL_COMMAND: &str = "external_command";
pub const GLOBAL_STATUS_UPDATE: &str = "global_status_update";
pub const GLOBAL_VOLUME_UPDATE: &str = "global_volume_update";
pub const GLOBAL_QUEUE_UPDATE: &str = "global_queue_update";
pub const GLOBAL_STICKERS_UPDATE: &str = "global_stickers_update";

#[derive(derive_more::Debug)]
pub(crate) struct MpdQuery {
    pub id: &'static str,
    pub replace_id: Option<&'static str>,
    pub target: Option<PaneType>,
    #[debug(skip)]
    pub callback: Box<dyn FnOnce(&mut Client<'_>) -> Result<MpdQueryResult> + Send>,
}

#[derive(derive_more::Debug)]
pub(crate) struct MpdQueryThen {
    #[debug(skip)]
    pub callback: Box<dyn FnOnce(&mut Client<'_>) -> Result<Continuation> + Send>,
}

/// What the interface does with an answer.
#[derive(derive_more::Debug)]
#[debug("Continuation")]
pub(crate) struct Continuation(pub Box<dyn FnOnce(&Ctx) -> Result<()> + Send + Sync>);

#[derive(derive_more::Debug)]
pub struct MpdCommand {
    #[debug(skip)]
    pub callback: Box<dyn FnOnce(&mut Client<'_>) -> Result<()> + Send>,
}

impl MpdQuery {
    /// Whether the newer query asks for the same data.
    pub(crate) fn should_be_skipped(&self, newer: &Self) -> bool {
        self.replace_id.is_some()
            && self.replace_id == newer.replace_id
            && self.id == newer.id
            && self.target == newer.target
    }
}

#[derive(Debug, Clone, Default)]
pub struct PreviewGroup {
    pub name: Option<&'static str>,
    pub items: Vec<ListItem<'static>>,
    pub header_style: Option<Style>,
}

impl PreviewGroup {
    pub fn new(name: Option<&'static str>, header_style: Option<Style>) -> Self {
        Self {
            name,
            items: Vec::new(),
            header_style,
        }
    }

    pub fn push(&mut self, item: ListItem<'static>) {
        self.items.push(item);
    }
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum MpdQueryResult {
    SelectionInfo {
        modal: crate::shared::id::Id,
        items: crate::ui::modals::info_list_modal::KeyValues,
    },
    SongsList {
        data: Vec<Song>,
        path: Option<Path>,
    },
    ArtistAlbums {
        artist: String,
        offset: usize,
        page: crate::mpd::commands::artist_albums::ArtistAlbumPage,
    },
    Catalog {
        modal: crate::shared::id::Id,
        data: Vec<DirOrSong>,
        path: Option<Path>,
    },
    DirOrSong {
        data: Vec<DirOrSong>,
        path: Option<Path>,
    },
    GxSession(crate::mpd::commands::gx::GxSession),
    GxMap(crate::mpd::commands::gx::GxMap),
    LibraryMenu(crate::ui::modals::menu::LibraryData),
    PlaylistsRefreshed(crate::ui::panes::playlists::Refreshed),
    None,
    SearchResult {
        request_id: crate::shared::id::Id,
        data: Vec<Song>,
    },
    AlbumArt {
        song: String,
        data: Option<Vec<u8>>,
    },
    Status {
        data: Status,
        source_event: Option<IdleEvent>,
    },
    Queue(Option<Vec<Song>>),
    Volume(Volume),
    Outputs(Vec<PartitionedOutput>),
    Decoders(Vec<Decoder>),
    ExternalCommand(Arc<Vec<String>>, Vec<Song>),
    SongStickers(HashMap<String, HashMap<String, String>>),
}

// Is used as a scheduled function and thus needs the -> Result<()>
#[allow(clippy::unnecessary_wraps)]
pub fn run_status_update((_, client_tx): &(Sender<AppEvent>, Sender<ClientRequest>)) -> Result<()> {
    try_skip!(
        client_tx.send(ClientRequest::Query(MpdQuery {
            id: GLOBAL_STATUS_UPDATE,
            target: None,
            replace_id: Some("status"),
            callback: Box::new(move |client| Ok(MpdQueryResult::Status {
                data: client.get_status()?,
                source_event: None
            })),
        })),
        "Failed to send status update query"
    );
    Ok(())
}
