use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use bon::bon;
use crossbeam::channel::{SendError, Sender};

use crate::{
    AppEvent, MpdCommand, MpdQuery, MpdQueryResult, WorkRequest,
    config::{
        Config,
        album_art::ImageMethod,
        tabs::{PaneType, TabName},
    },
    core::scheduler::{Scheduler, time_provider::DefaultTimeProvider},
    mpd::{
        client::Client,
        commands::{Song, State, Status},
        mpd_client::MpdClient,
        version::Version,
    },
    shared::{
        events::ClientRequest,
        keys::KeyResolver,
        lrc::{Lrc, LrcIndex},
        macros::{status_error, status_warn},
        mpd_client_ext::MpdClientExt,
        mpd_query::{Continuation, MpdQueryThen},
        ring_vec::RingVec,
        ytdlp::YtDlpManager,
    },
    ui::{StatusMessage, input::InputManager},
};

pub const FETCH_SONG_STICKERS: &str = "fetch_song_stickers";
pub const LIKE_STICKER: &str = "like";
pub const RATING_STICKER: &str = "rating";

#[derive(derive_more::Debug)]
pub struct Ctx {
    pub(crate) mpd_version: Version,
    pub(crate) config: Arc<Config>,
    pub(crate) status: Status,
    pub(crate) queue: Vec<Song>,
    pub(crate) stickers: HashMap<String, HashMap<String, String>>,
    pub(crate) active_tab: TabName,
    pub(crate) supported_commands: HashSet<String>,
    pub(crate) db_update_start: Option<Instant>,
    #[debug(skip)]
    pub(crate) app_event_sender: Sender<AppEvent>,
    #[cfg(test)]
    #[debug(skip)]
    pub(crate) _fixture_receiver: Option<crossbeam::channel::Receiver<AppEvent>>,
    #[debug(skip)]
    pub(crate) work_sender: Sender<WorkRequest>,
    #[debug(skip)]
    pub(crate) client_request_sender: Sender<ClientRequest>,
    pub(crate) needs_render: Cell<bool>,
    pub(crate) stickers_to_fetch: RefCell<HashSet<String>>,
    #[debug(skip)]
    pub(crate) lrc_index: LrcIndex,
    pub(crate) rendered_frames: u64,
    #[debug(skip)]
    pub(crate) scheduler: Scheduler<(Sender<AppEvent>, Sender<ClientRequest>), DefaultTimeProvider>,
    pub(crate) messages: RingVec<10, StatusMessage>,
    pub(crate) last_status_update: Instant,
    pub(crate) song_played: Option<Duration>,
    pub(crate) stickers_supported: StickersSupport,
    pub(crate) input: InputManager,
    pub(crate) key_resolver: KeyResolver,
    pub(crate) ytdlp_manager: YtDlpManager,
    pub(crate) cached_queue_time_total: Duration,
    pub(crate) collection_sorts: RefCell<crate::shared::collection_sort::CollectionSorts>,
    #[debug(skip)]
    pub(crate) liked_song_uris: RefCell<Option<Arc<HashSet<String>>>>,
}

#[bon]
impl Ctx {
    pub(crate) fn try_new(
        client: &mut Client<'_>,
        mut config: Config,
        app_event_sender: Sender<AppEvent>,
        work_sender: Sender<WorkRequest>,
        client_request_sender: Sender<ClientRequest>,
        mut scheduler: Scheduler<(Sender<AppEvent>, Sender<ClientRequest>), DefaultTimeProvider>,
    ) -> Result<Self> {
        let supported_commands: HashSet<String> = client.supported_commands.clone();
        let stickers_supported = StickersSupport::of_server(&supported_commands);
        log::info!(supported_commands:? = supported_commands; "Supported commands by server");

        let status = client.get_status()?;
        let queue = client.playlist_info()?.unwrap_or_default();
        let cached_queue_time_total = queue.iter().filter_map(|s| s.duration).sum();

        if !supported_commands.contains("albumart") || !supported_commands.contains("readpicture") {
            config.album_art.method = ImageMethod::None;
            status_warn!("Album art is disabled because it is not supported by MPD");
        }

        log::info!(config:? = config; "Resolved config");

        let key_resolver = KeyResolver::new(&config);

        let active_tab = config
            .tabs
            .names
            .first()
            .context("Expected at least one tab")?
            .clone();
        scheduler.start();
        let collection_sorts =
            crate::shared::collection_sort::CollectionSorts::load(config.address.storage_key());
        Ok(Self {
            ytdlp_manager: YtDlpManager::new(work_sender.clone()),
            mpd_version: client.version(),
            lrc_index: LrcIndex::default(),
            config: Arc::new(config),
            status,
            queue,
            stickers: HashMap::new(),
            active_tab,
            supported_commands,
            db_update_start: None,
            app_event_sender,
            #[cfg(test)]
            _fixture_receiver: None,
            work_sender,
            scheduler,
            client_request_sender,
            needs_render: Cell::new(false),
            stickers_to_fetch: RefCell::new(HashSet::new()),
            rendered_frames: 0,
            messages: RingVec::default(),
            song_played: None,
            last_status_update: Instant::now(),
            stickers_supported,
            input: InputManager::default(),
            key_resolver,
            cached_queue_time_total,
            collection_sorts: RefCell::new(collection_sorts),
            liked_song_uris: RefCell::new(None),
        })
    }

    pub(crate) fn update_server_capabilities(
        &mut self,
        version: Version,
        commands: HashSet<String>,
    ) {
        self.mpd_version = version;
        self.stickers_supported = StickersSupport::of_server(&commands);
        self.supported_commands = commands;
        self.stickers.clear();
        self.stickers_to_fetch.borrow_mut().clear();
        self.liked_song_uris.borrow_mut().take();
    }

    pub(crate) fn is_rspc(&self) -> bool {
        crate::mpd::rspc::is_rspc(&self.supported_commands)
    }

    pub(crate) fn supports_gx(&self) -> bool {
        crate::mpd::rspc::supports_gx(&self.supported_commands)
    }

    pub(crate) fn supports_artist_albums(&self) -> bool {
        crate::mpd::rspc::supports_artist_albums(&self.supported_commands)
    }

    pub(crate) fn supports_selection_info(&self) -> bool {
        crate::mpd::rspc::supports_selection_info(&self.supported_commands)
    }

    pub(crate) fn supports_liked_songs(&self) -> bool {
        crate::mpd::rspc::supports_liked_songs(&self.supported_commands)
    }

    pub(crate) fn supports_liked_song_add(&self) -> bool {
        crate::mpd::rspc::supports_liked_song_add(&self.supported_commands)
    }

    pub(crate) fn supports_liked_song_remove(&self) -> bool {
        crate::mpd::rspc::supports_liked_song_remove(&self.supported_commands)
    }

    pub(crate) fn supports_saved_library(&self) -> bool {
        crate::mpd::rspc::supports_saved_library(&self.supported_commands)
    }

    #[allow(
        clippy::result_large_err,
        reason = "crossbeam returns the unsent event"
    )]
    pub(crate) fn render(&self) -> Result<(), SendError<AppEvent>> {
        if self.needs_render.get() {
            return Ok(());
        }

        self.needs_render.set(true);
        self.app_event_sender.send(AppEvent::RequestRender)
    }

    pub(crate) fn finish_frame(&mut self) {
        self.needs_render.set(false);
        self.rendered_frames += 1;

        let stickers = self.stickers_to_fetch.take();
        if !stickers.is_empty() {
            match self.stickers_supported {
                StickersSupport::Unsupported => {
                    self.stickers_supported = StickersSupport::UnsupportedAndChecked;
                    // Shoot a dummy sticker request to MPD to see what error we get to determine
                    // what exactly is wrong.
                    self.command(|client| {
                        if let Err(err) = client.sticker("", "test") {
                            status_error!(
                                "Stickers are not supported by MPD server: '{}'",
                                err.detail_or_display()
                            );
                        } else {
                            status_error!("Stickers are not supported by MPD server");
                        }
                        Ok(())
                    });
                }
                StickersSupport::UnsupportedAndChecked => {}
                StickersSupport::Supported => {
                    let uris = stickers.into_iter().collect();
                    log::debug!(uris:?; "Fetching stickers after frame");
                    self.query()
                        .id(FETCH_SONG_STICKERS)
                        .replace_id(FETCH_SONG_STICKERS)
                        .query(|client| {
                            let stickers = client.fetch_song_stickers(uris)?;
                            Ok(MpdQueryResult::SongStickers(stickers))
                        });
                }
            }
        }
    }

    /// Asks the player and goes on with its answer once it is there. Never
    /// waits, so the interface stays usable while the player is busy.
    pub(crate) fn query_then<T: Send + Sync + 'static>(
        &self,
        query: impl FnOnce(&mut Client<'_>) -> Result<T> + Send + 'static,
        then: impl FnOnce(&Ctx, T) -> Result<()> + Send + Sync + 'static,
    ) {
        let query = MpdQueryThen {
            callback: Box::new(|client| {
                let answer = query(client)?;
                Ok(Continuation(Box::new(|ctx| then(ctx, answer))))
            }),
        };
        if let Err(err) = self
            .client_request_sender
            .send(ClientRequest::QueryThen(query))
        {
            log::error!(error:? = err; "Failed to send query request");
        }
    }

    #[builder(finish_fn(name = query))]
    pub(crate) fn query(
        &self,
        #[builder(finish_fn)] on_done: impl FnOnce(&mut Client<'_>) -> Result<MpdQueryResult>
        + Send
        + 'static,
        id: &'static str,
        target: Option<PaneType>,
        replace_id: Option<&'static str>,
    ) {
        let query = MpdQuery {
            id,
            target,
            replace_id,
            callback: Box::new(on_done),
        };
        if let Err(err) = self.client_request_sender.send(ClientRequest::Query(query)) {
            log::error!(error:? = err; "Failed to send query request");
        }
    }

    pub(crate) fn command(
        &self,
        callback: impl FnOnce(&mut Client<'_>) -> Result<()> + Send + 'static,
    ) {
        if let Err(err) = self
            .client_request_sender
            .send(ClientRequest::Command(MpdCommand {
                callback: Box::new(callback),
            }))
        {
            log::error!(error:? = err; "Failed to send command request");
        }
    }

    pub(crate) fn find_current_song_in_queue(&self) -> Option<(usize, &Song)> {
        if self.status.state == State::Stop {
            return None;
        }

        let id = self.status.songid?;
        if let Some(index) = self.status.song
            && let Some(song) = self.queue.get(index)
            && song.id == id
        {
            return Some((index, song));
        }
        self.queue
            .iter()
            .enumerate()
            .find(|(_, song)| song.id == id)
    }

    pub(crate) fn find_current_lyrics_path(&self) -> Option<PathBuf> {
        let (_, song) = self.find_current_song_in_queue()?;
        let lyrics_dir = self.config.lyrics_dir.as_ref()?;
        let path = crate::shared::lrc::get_lrc_path(lyrics_dir, &song.file)
            .ok()
            .filter(|p| p.is_file())
            .or_else(|| {
                self.lrc_index
                    .find_entry(song)
                    .map(|(path, _)| path.to_path_buf())
            });

        match &path {
            Some(path) => log::debug!(song:?; "Lyrics found at {}", path.display()),
            None => log::debug!(song:?; "No lyrics found"),
        }

        path
    }

    pub(crate) fn find_lrc(&self) -> Result<Option<(PathBuf, Lrc)>> {
        let Some(path) = self.find_current_lyrics_path() else {
            return Ok(None);
        };
        let lrc = std::fs::read_to_string(&path)?.parse()?;
        Ok(Some((path, lrc)))
    }

    pub(crate) fn song_stickers(&self, uri: &str) -> Option<&HashMap<String, String>> {
        if matches!(
            self.stickers_supported,
            StickersSupport::UnsupportedAndChecked
        ) {
            return None;
        }
        let stickers = self.stickers.get(uri);

        if stickers.is_none() {
            self.stickers_to_fetch.borrow_mut().insert(uri.to_owned());
        }

        stickers
    }

    /// Search for song stickers only if they are supported, does not trigger
    /// check for reason.
    pub(crate) fn song_stickers_if_supported(&self, uri: &str) -> Option<&HashMap<String, String>> {
        if !matches!(self.stickers_supported, StickersSupport::Supported) {
            return None;
        }
        self.song_stickers(uri)
    }

    pub(crate) fn set_song_stickers(&mut self, uri: String, stickers: HashMap<String, String>) {
        self.stickers.insert(uri, stickers);
    }
}

#[derive(Debug, Clone, Copy)]
pub enum StickersSupport {
    Supported,
    Unsupported,
    UnsupportedAndChecked,
}

impl StickersSupport {
    fn of_server(commands: &HashSet<String>) -> Self {
        if commands.contains("sticker") {
            Self::Supported
        } else {
            Self::Unsupported
        }
    }
}

impl From<StickersSupport> for bool {
    fn from(value: StickersSupport) -> Self {
        matches!(value, StickersSupport::Supported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixtures::ctx;
    use rstest::rstest;

    #[rstest]
    #[case(3)]
    #[case(3_001)]
    fn current_song_survives_stale_or_missing_queue_positions(mut ctx: Ctx, #[case] len: usize) {
        ctx.queue = (0..len)
            .map(|index| Song {
                id: index as u32 + 1,
                ..Song::default()
            })
            .collect();
        for state in [State::Play, State::Pause] {
            ctx.status.state = state;
            ctx.status.songid = Some(2);
            for position in [Some(1), Some(0), Some(len), None] {
                ctx.status.song = position;
                assert_eq!(
                    ctx.find_current_song_in_queue()
                        .map(|(index, song)| (index, song.id)),
                    Some((1, 2))
                );
            }
        }
        ctx.status.song = Some(1);
        for id in [None, Some(len as u32 + 1)] {
            ctx.status.songid = id;
            assert!(ctx.find_current_song_in_queue().is_none());
        }
        ctx.status.state = State::Stop;
        ctx.status.songid = Some(2);
        assert!(ctx.find_current_song_in_queue().is_none());
    }

    #[rstest]
    fn untagged_songs_have_lyrics_too(mut ctx: Ctx) {
        let lyrics = tempfile::tempdir().expect("lyrics directory");
        std::fs::write(lyrics.path().join("song.lrc"), "[00:01.00]line").expect("write lyrics");
        ctx.config = Arc::new(Config {
            lyrics_dir: Some(format!("{}/", lyrics.path().display())),
            ..Config::default()
        });
        ctx.queue = vec![Song {
            id: 1,
            file: "song.flac".into(),
            ..Song::default()
        }];
        ctx.status.state = State::Play;
        ctx.status.songid = Some(1);
        assert_eq!(
            ctx.find_current_lyrics_path(),
            Some(lyrics.path().join("song.lrc"))
        );
    }
}
