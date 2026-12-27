//! Ties the queue, the players and the clients together.
mod events;
mod player;
mod shuffle;

use super::{
    catalog::Catalog,
    options::{self, Options},
    queue::{POSITION_OUT_OF_RANGE, Queue},
};
use crate::{
    playback::{AudioUpdate, Backend},
    soloist::Soloist,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock, mpsc, watch};

pub use player::Phase;
pub use player::Playback;
use player::{Player, VolumeSource};
use shuffle::Shuffle;

/// Soloist sometimes stalls for 20 seconds between songs and then continues. A
/// shorter timeout would stop playback.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// The Soloist process, once it was needed.
#[derive(Default)]
pub(super) struct SpotifyAudio {
    pub player: RwLock<Option<Arc<Soloist>>>,
    /// Held while the process is started or stopped.
    starting: Mutex<()>,
    /// Identifies the process, so that events of an earlier one are ignored.
    epoch: AtomicU64,
}

/// The connection to MPD, once it was needed.
#[derive(Default)]
struct LocalAudio {
    player: RwLock<Option<Arc<super::local::Player>>>,
    /// The number of the last request.
    request: AtomicU64,
}

/// What is already on the disk.
pub(super) struct Saved {
    pub queue_path: PathBuf,
    queue_changed: AtomicBool,
    options: parking_lot::Mutex<Options>,
}

pub struct Engine {
    pub catalog: Arc<Catalog>,
    pub player: Mutex<Player>,
    pub events: watch::Sender<HashMap<&'static str, u64>>,
    pub shutdown: watch::Sender<bool>,
    /// Number of connected frontends.
    pub clients: watch::Sender<usize>,
    announced_notice: parking_lot::Mutex<Option<String>>,
    pub(super) saved: Saved,
    pub(super) spotify: SpotifyAudio,
    local: LocalAudio,
    pub(super) control: Mutex<()>,
    pub gx: super::gx::Gx,
    tx: mpsc::UnboundedSender<AudioUpdate>,
    pub(super) crossfade: super::crossfade::Crossfade,
}

pub(super) enum PlayTarget {
    Position(usize),
    Id(u32),
    Shuffled(u32),
}

impl PlayTarget {
    fn index(&self, queue: &Queue) -> Result<usize> {
        match *self {
            Self::Position(index) => Ok(index),
            Self::Id(id) | Self::Shuffled(id) => queue.index(id),
        }
    }
}

fn seek_position_ms(seconds: f64, start_ms: u64, duration_ms: u64) -> Result<u64> {
    ensure!(seconds.is_finite(), "invalid seek position");
    ensure!(
        duration_ms > 0,
        "this source has no known seekable duration"
    );
    Ok((seconds * 1000.0 + start_ms as f64).clamp(0.0, duration_ms as f64) as u64)
}

impl Engine {
    pub async fn new(
        demo: bool,
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let mut queue = Queue::load(&queue_path)?;
        let options = Options::load(&options::path(&queue_path));
        let catalog = Arc::new(Catalog::new(demo));
        catalog
            .remember(queue.entries.iter().map(|e| e.track.clone()).collect())
            .await;
        if demo && queue.entries.is_empty() {
            queue.add(super::catalog::demo_tracks(), 0)?;
        }
        let gx = super::gx::Gx::new(demo, &queue_path);
        let (events, _) = watch::channel(HashMap::new());
        let (shutdown, _) = watch::channel(false);
        Ok(Arc::new(Self {
            catalog,
            player: Mutex::new(Player {
                queue,
                repeat: options.repeat,
                random: options.random,
                single: options.single,
                phase: Phase::Stopped,
                volume: options.volume.unwrap_or(100),
                position_ms: 0,
                last_tick: Instant::now(),
                pending_ids: Vec::new(),
                error: String::new(),
                backend: None,
                request: None,
                external: false,
                setup_time: Duration::ZERO,
                last_spotify_start: None,
                dismissed: None,
                shuffle: None,
                skipping: false,
                volume_source: match options.volume {
                    Some(level) => VolumeSource::Restored {
                        level,
                        mpd: options.mpd_volume,
                    },
                    None => VolumeSource::Unknown,
                },
            }),
            events,
            shutdown,
            clients: watch::Sender::new(0),
            announced_notice: parking_lot::Mutex::new(None),
            saved: Saved {
                queue_path,
                queue_changed: AtomicBool::new(false),
                options: parking_lot::Mutex::new(options),
            },
            spotify: Default::default(),
            local: Default::default(),
            control: Mutex::new(()),
            gx,
            tx,
            crossfade: Default::default(),
        }))
    }
    #[cfg(test)]
    pub(super) fn expect_soloist(&self, epoch: u64) {
        self.spotify.epoch.store(epoch, Ordering::Relaxed);
    }
    pub fn changed(&self, subs: Vec<&'static str>) {
        self.events.send_modify(|v| {
            for s in subs {
                let n = v.entry(s).or_default();
                *n = n.wrapping_add(1);
            }
        });
    }
    pub fn mark_dirty(&self) {
        self.saved.queue_changed.store(true, Ordering::Relaxed);
    }
    pub async fn flush(&self) -> Result<()> {
        // The queue has to be saved even if this fails.
        let gx = self.gx.flush().await;
        if self.saved.queue_changed.swap(false, Ordering::Relaxed) {
            let queue = self.player.lock().await.queue.clone();
            let path = self.saved.queue_path.clone();
            let result = tokio::task::spawn_blocking(move || queue.save(&path))
                .await
                .context("queue persistence task failed")
                .and_then(|result| result);
            if result.is_err() {
                self.saved.queue_changed.store(true, Ordering::Relaxed);
            }
            result?;
        }
        let options = self.player.lock().await.options();
        if *self.saved.options.lock() != options {
            let path = options::path(&self.saved.queue_path);
            let latest = options.clone();
            tokio::task::spawn_blocking(move || latest.save(&path))
                .await
                .context("settings persistence task failed")??;
            *self.saved.options.lock() = options;
        }
        gx
    }
    pub async fn clear_error(&self) {
        self.player.lock().await.error.clear();
        self.catalog.clear_notice();
        self.changed(vec!["player"]);
    }
    /// Bitrate and format of a local file, as fields of a status reply.
    pub fn local_format(&self) -> String {
        // Connecting or releasing an MPD output must not hold up status replies.
        self.local
            .player
            .try_read()
            .ok()
            .and_then(|local| local.as_ref().map(|l| l.format()))
            .unwrap_or_default()
    }
    pub async fn playback(&self) -> Playback {
        self.player.lock().await.playback()
    }
    async fn soloist(&self) -> Result<Arc<Soloist>> {
        if let Some(n) = self
            .spotify
            .player
            .read()
            .await
            .as_ref()
            .filter(|n| !n.invalid())
        {
            return Ok(Arc::clone(n));
        }
        let _guard = self.spotify.starting.lock().await;
        if let Some(n) = self
            .spotify
            .player
            .read()
            .await
            .as_ref()
            .filter(|n| !n.invalid())
        {
            return Ok(Arc::clone(n));
        }
        // Its files stay locked until it has exited.
        let old = self.spotify.player.write().await.take();
        if let Some(old) = old {
            old.shutdown().await;
        }
        let epoch = self.spotify.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let options = self.catalog.settings.lock().player.clone();
        let n = Arc::new(Soloist::connect(epoch, &options, self.tx.clone()).await?);
        *self.spotify.player.write().await = Some(Arc::clone(&n));
        Ok(n)
    }
    async fn local(&self) -> Result<Arc<super::local::Player>> {
        if let Some(player) = self
            .local
            .player
            .read()
            .await
            .as_ref()
            .filter(|p| !p.invalid())
        {
            return Ok(Arc::clone(player));
        }
        let mut slot = self.local.player.write().await;
        if let Some(player) = slot.as_ref().filter(|p| !p.invalid()) {
            return Ok(Arc::clone(player));
        }
        if let Some(old) = slot.take() {
            old.shutdown().await;
        }
        let player =
            super::local::Player::connect(self.catalog.local.settings(), self.tx.clone()).await?;
        *slot = Some(Arc::clone(&player));
        Ok(player)
    }
    pub async fn sync_pending(&self) {
        let mut player = self.player.lock().await;
        let p = &mut *player;
        if p.random && !p.is_stopped() && !p.external && p.queue.cursor().is_some() {
            let shuffle = p.shuffle.get_or_insert_with(Shuffle::default);
            shuffle.sync(&p.queue, p.repeat);
            if p.single == 0 {
                p.pending_ids = shuffle.pending().to_vec();
                return;
            }
        } else {
            p.shuffle = None;
        }
        let ids = match p.queue.cursor().filter(|_| !p.is_stopped()) {
            None => Vec::new(),
            Some(index) if p.single != 0 => {
                if p.repeat {
                    vec![p.queue.entries[index].id]
                } else {
                    Vec::new()
                }
            }
            Some(index) => {
                let mut ids: Vec<_> = p.queue.entries[index + 1..]
                    .iter()
                    .map(|entry| entry.id)
                    .collect();
                if p.repeat {
                    ids.extend(p.queue.entries[..=index].iter().map(|entry| entry.id));
                }
                ids
            }
        };
        p.pending_ids = ids;
    }
    pub async fn prepare_audio(&self) -> Result<String> {
        Ok(self.soloist().await?.diagnostics())
    }
    pub async fn login_spotify(&self) -> Result<String> {
        let _control = self.control.lock().await;
        ensure!(
            !self.catalog.demo,
            "Spotify login is unavailable in demo mode"
        );
        let session = crate::spotify::connection::catalog_for_pairing().await?;
        self.soloist().await?.authenticate(&session).await?;
        crate::spotify::connection::check_pairing().await?;
        Ok("spotify_login: verified\n".into())
    }
    pub async fn play(&self, index: usize) -> Result<()> {
        self.play_target(PlayTarget::Position(index)).await
    }

    pub async fn play_id(&self, id: u32) -> Result<()> {
        self.play_target(PlayTarget::Id(id)).await
    }

    async fn play_target(&self, target: PlayTarget) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.play_inner(target).await;
        self.report_control_result(result).await
    }

    async fn report_control_result(&self, result: Result<()>) -> Result<()> {
        if let Err(error) = &result {
            self.player.lock().await.error = format!("{error:#}");
            self.changed(vec!["player"]);
        }
        result
    }
    // Playback and queue mutations share the control lock. State reads only
    // need the short-lived player lock, even while a backend is connecting.
    pub(super) async fn play_inner(&self, target: PlayTarget) -> Result<()> {
        self.play_inner_at(target, 0).await
    }

    pub(super) async fn play_inner_at(&self, target: PlayTarget, position_ms: u64) -> Result<()> {
        let started = Instant::now();
        let (entry, previous_backend, backend, mut volume, restored) = {
            let p = self.player.lock().await;
            let entry = p
                .queue
                .entries
                .get(target.index(&p.queue)?)
                .context(POSITION_OUT_OF_RANGE)?
                .clone();
            let uri = entry.track.uri.as_deref().context("track has no URI")?;
            let backend = Backend::for_uri(uri)?;
            let restored = matches!(p.volume_source, VolumeSource::Restored { .. });
            (entry, p.backend, backend, p.start_volume(), restored)
        };
        let uri = entry.track.uri.as_deref().context("track has no URI")?;
        let mut soloist = None;
        let mut local = None;
        let request = if self.catalog.demo {
            None
        } else {
            Some(match backend {
                Backend::Spotify => {
                    let player = self.soloist().await?;
                    let request = player.reserve(uri, entry.track.duration_ms)?;
                    let local = self.local.player.read().await.clone();
                    if let Some(local) = local {
                        if previous_backend == Some(Backend::Mpd)
                            && let Some(latest) = local.mixer_volume().await
                        {
                            volume = Some(latest);
                        }
                        if let Err(error) = local.stop().await {
                            self.stop_inner().await;
                            return Err(error);
                        }
                    }
                    soloist = Some(player);
                    request
                }
                Backend::Mpd => {
                    let player = self.local().await?;
                    if restored && let Some(latest) = self.catalog.local.volume().await {
                        volume = volume.map(|level| level.min(latest));
                    }
                    let _setup = self.spotify.starting.lock().await;
                    let spotify = self.spotify.player.read().await.clone();
                    if let Some(spotify) = spotify
                        && let Err(error) = spotify.suspend().await
                    {
                        // It ignores the song that it still plays by now, so
                        // nothing would notice the end of that song.
                        self.stop_inner().await;
                        return Err(error);
                    }
                    local = Some(player);
                    self.local.request.fetch_add(1, Ordering::Relaxed) + 1
                }
            })
        };
        let mut left = None;
        self.gx_dry(false);
        {
            let mut p = self.player.lock().await;
            if p.is_stopped() || p.external {
                p.shuffle = None;
            } else if matches!(target, PlayTarget::Shuffled(_))
                && let Some(shuffle) = &mut p.shuffle
            {
                shuffle.advance_cycle();
            }
            // Resuming at a position continues the same play.
            if position_ms == 0 || p.queue.current != Some(entry.id) {
                left = p.leaving();
            }
            p.queue.current = Some(entry.id);
            p.phase = if self.catalog.demo {
                Phase::Playing
            } else {
                Phase::loading()
            };
            p.set_position(position_ms);
            p.setup_time = started.elapsed();
            p.error.clear();
            p.external = false;
            p.backend = Some(backend);
            p.request = request;
            if let Some(volume) = volume {
                p.set_volume(volume, Instant::now());
            }
        }
        // The selection has changed even if its player fails from here on.
        self.mark_dirty();
        // Get the next Spotify song loading before writing history to disk.
        let result = if let Some(soloist) = soloist {
            async {
                soloist.load(uri, volume).await?;
                if position_ms > 0 {
                    soloist
                        .seek(position_ms.min(u32::MAX as u64) as u32)
                        .await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await
        } else {
            Ok(())
        };
        self.record_listening(left);
        if let Err(error) = result {
            self.fail_inner(error.to_string()).await;
            return Err(error);
        }
        if let Some(local) = local {
            let request = request.context("missing local playback request")?;
            if let Err(error) = local.load(uri, request, volume, position_ms).await {
                self.fail_inner(error.to_string()).await;
                return Err(error);
            }
        }
        self.sync_pending().await;
        self.changed(vec!["player"]);
        Ok(())
    }
    pub async fn pause(&self, paused: Option<bool>) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.pause_inner(paused).await;
        self.report_control_result(result).await
    }

    async fn pause_inner(&self, paused: Option<bool>) -> Result<()> {
        let (state, index, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.queue.cursor(), p.backend, p.request)
        };
        let pause = paused.unwrap_or(state.playing);
        if state.stopped || backend.is_none() {
            if pause {
                return Ok(());
            }
            // Stopped playback has the position zero.
            return self
                .play_inner_at(PlayTarget::Position(index.unwrap_or(0)), state.position_ms)
                .await;
        }
        match backend {
            Some(Backend::Mpd) => {
                let local = self.local.player.read().await.clone();
                if let Some(local) = local {
                    local.pause(pause).await?;
                }
            }
            _ => {
                let soloist = self.spotify.player.read().await.clone();
                if let Some(n) = soloist {
                    if pause {
                        n.pause().await?
                    } else {
                        n.play().await?
                    }
                }
            }
        }
        let latest = self.playback().await;
        let mut p = self.player.lock().await;
        if p.backend == backend
            && p.request == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            p.set_position(latest.position_ms);
            p.set_playing(!pause);
        }
        drop(p);
        self.changed(vec!["player"]);
        Ok(())
    }
    pub async fn stop(&self) {
        let _control = self.control.lock().await;
        self.stop_inner().await;
        self.gx_dry(false);
    }
    // The caller serializes playback transitions with the control lock.
    async fn stop_inner(&self) {
        let left = {
            let mut p = self.player.lock().await;
            let left = p.leaving();
            if let Some(at) = p.queue.cursor() {
                p.dismissed = p.queue.entries[at].track.uri.clone();
            }
            p.release(Phase::Stopped);
            p.position_ms = 0;
            p.pending_ids.clear();
            left
        };
        self.record_listening(left);
        let soloist = self.spotify.player.read().await.clone();
        if let Some(n) = soloist {
            n.stop().await;
        }
        let local = self.local.player.read().await.clone();
        if let Some(local) = local
            && let Err(error) = local.stop().await
        {
            log::warn!("stopping local MPD: {error}");
        }
        self.changed(vec!["player"]);
    }
    async fn fail_inner(&self, error: String) {
        self.stop_inner().await;
        let current = {
            let mut p = self.player.lock().await;
            p.error = error;
            p.queue.current
        };
        self.gx_failed(current);
        self.changed(vec!["player"]);
    }
    pub async fn seek(&self, seconds: f64, relative: bool) -> Result<()> {
        let _control = self.control.lock().await;
        self.seek_inner(seconds, relative).await
    }

    pub async fn seek_id(&self, id: u32, seconds: f64) -> Result<()> {
        self.seek_target(PlayTarget::Id(id), seconds).await
    }

    pub async fn seek_position(&self, index: usize, seconds: f64) -> Result<()> {
        self.seek_target(PlayTarget::Position(index), seconds).await
    }

    async fn seek_target(&self, target: PlayTarget, seconds: f64) -> Result<()> {
        let _control = self.control.lock().await;
        let (id, position_ms, start_playback) = {
            let p = self.player.lock().await;
            let entry = p
                .queue
                .entries
                .get(target.index(&p.queue)?)
                .context(POSITION_OUT_OF_RANGE)?;
            (
                entry.id,
                seek_position_ms(seconds, 0, entry.track.duration_ms)?,
                p.is_stopped() || p.queue.current != Some(entry.id),
            )
        };
        if start_playback {
            return self.play_inner_at(PlayTarget::Id(id), position_ms).await;
        }
        self.seek_inner(seconds, false).await
    }

    async fn seek_inner(&self, seconds: f64, relative: bool) -> Result<()> {
        let (state, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.backend, p.request)
        };
        let duration = state.entry.as_ref().map_or(0, |e| e.track.duration_ms);
        let ms = seek_position_ms(
            seconds,
            if relative { state.position_ms } else { 0 },
            duration,
        )?;
        match backend {
            Some(Backend::Mpd) => {
                let local = self.local.player.read().await.clone();
                if let Some(local) = local {
                    local.seek(ms).await?;
                }
            }
            Some(Backend::Spotify) => {
                let soloist = self.spotify.player.read().await.clone();
                if let Some(n) = soloist {
                    n.seek(ms.min(u32::MAX as u64) as u32).await?;
                }
            }
            // A paused replacement has no backend until resume. Keep its seek
            // position without sending commands to the previously used player.
            None => {}
        }
        let mut p = self.player.lock().await;
        if p.backend == backend
            && p.request == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            p.set_position(ms);
        }
        drop(p);
        self.changed(vec!["player"]);
        Ok(())
    }
    /// Show the volume MPD would start with until a player in use reports one,
    /// unless the previous run used Spotify. Returns whether a volume is known.
    pub async fn seed_volume(&self) -> bool {
        let settled = |source| {
            matches!(
                source,
                VolumeSource::Current { .. } | VolumeSource::Restored { mpd: false, .. }
            )
        };
        if self.catalog.demo || settled(self.player.lock().await.volume_source) {
            return true;
        }
        let latest = self.catalog.local.volume().await;
        let mut p = self.player.lock().await;
        if let Some(volume) = latest
            && !settled(p.volume_source)
        {
            if p.volume_source == VolumeSource::Unknown {
                p.volume_source = VolumeSource::Idle;
            }
            let volume = p.start_volume().map_or(volume, |level| level.min(volume));
            if p.volume != volume {
                p.volume = volume;
                drop(p);
                self.changed(vec!["mixer"]);
            }
            return true;
        }
        p.volume_source != VolumeSource::Unknown
    }
    pub async fn volume(&self, value: i64, relative: bool) {
        let _control = self.control.lock().await;
        if relative && !self.seed_volume().await {
            self.player.lock().await.error =
                "Volume is unknown until playback starts; set an exact volume instead".into();
            self.changed(vec!["player"]);
            return;
        }
        let (volume, backend) = {
            let p = self.player.lock().await;
            let volume = value
                .saturating_add(if relative { i64::from(p.volume) } else { 0 })
                .clamp(0, 100) as u8;
            (volume, p.backend)
        };
        let result = if backend == Some(Backend::Mpd) {
            let local = self.local.player.read().await.clone();
            match local {
                Some(local) => local.volume(volume).await,
                None => Ok(()),
            }
        } else {
            let soloist = self.spotify.player.read().await.clone();
            match soloist {
                Some(soloist) if soloist.logged_in() => soloist.volume(volume).await,
                _ => Ok(()),
            }
        };
        let mut p = self.player.lock().await;
        p.set_volume(volume, Instant::now());
        if let Err(error) = result {
            p.error = error.to_string();
        }
        drop(p);
        self.changed(vec!["mixer"]);
    }
    pub async fn next(&self, previous: bool) -> Result<()> {
        let _control = self.control.lock().await;
        if !previous {
            self.player.lock().await.skipping = true;
        }
        let result = self.next_inner(previous).await;
        self.player.lock().await.skipping = false;
        self.report_control_result(result).await
    }

    async fn next_inner(&self, previous: bool) -> Result<()> {
        if self.player.lock().await.external {
            // Spotify owns a context started from a phone or restored session.
            // Keep its next/previous controls until the user selects an rspc entry.
            self.soloist().await?.skip(previous).await?;
            return Ok(());
        }
        let (next, old) = {
            let mut p = self.player.lock().await;
            let next = match p.queue.cursor() {
                Some(index) if !previous => p.next_target(index),
                // Nothing was selected yet, so begin with the first song.
                None if !previous => p.queue.entries.first().map(|_| PlayTarget::Position(0)),
                cursor => Some(p.previous_target(cursor.unwrap_or(0))),
            };
            (next, p.queue.current)
        };
        if let Some(target) = next {
            self.play_inner(target).await?;
        } else {
            self.stop_inner().await;
            self.gx_dry(true);
        }
        if !previous {
            self.finish_transition(old, false).await;
        }
        Ok(())
    }

    async fn finish_transition(&self, old: Option<u32>, reset_single: bool) {
        let (consumed, options_changed) = {
            let mut p = self.player.lock().await;
            let was_oneshot = p.queue.consume_oneshot;
            let consumed =
                (p.is_stopped() || p.queue.current != old) && p.queue.consume_finished(old);
            if reset_single {
                p.single = 0;
            }
            (
                consumed,
                reset_single || was_oneshot != p.queue.consume_oneshot,
            )
        };
        if consumed {
            self.queue_changed().await;
        }
        if options_changed {
            self.mark_dirty();
            self.changed(vec!["options"]);
        }
    }

    pub async fn clear_queue(&self) {
        let _control = self.control.lock().await;
        self.gx_abandon();
        self.stop_inner().await;
        {
            let mut player = self.player.lock().await;
            player.queue.entries.clear();
            player.queue.current = None;
            player.queue.changed();
        }
        self.queue_changed().await;
    }

    pub async fn edit_queue<T>(&self, edit: impl FnOnce(&mut Queue) -> Result<T>) -> Result<T> {
        let _control = self.control.lock().await;
        let (value, replaced, replacement, paused) = {
            let mut p = self.player.lock().await;
            let old = p.queue.current;
            let value = edit(&mut p.queue)?;
            let selected = old != p.queue.current;
            if selected {
                self.changed(vec!["player"]);
            }
            // Editing a stopped queue must not start anything.
            let replaced = selected && !p.is_stopped();
            let replacement = if replaced {
                let target = p.replacement();
                p.queue.current = target
                    .as_ref()
                    .and_then(|target| target.index(&p.queue).ok())
                    .map(|index| p.queue.entries[index].id);
                target
            } else {
                None
            };
            (value, replaced, replacement, p.phase == Phase::Paused)
        };
        let transition = if replaced {
            match replacement {
                Some(_) if paused => {
                    // Selecting a replacement must not briefly start audio.
                    // Resume will load it and apply any seek made while paused.
                    self.stop_inner().await;
                    self.player.lock().await.phase = Phase::Paused;
                    self.changed(vec!["player"]);
                    Ok(())
                }
                Some(target) => self.play_inner(target).await,
                None => {
                    self.stop_inner().await;
                    self.gx_dry(true);
                    Ok(())
                }
            }
        } else {
            Ok(())
        };
        if let Err(error) = &transition {
            self.fail_inner(format!("{error:#}")).await;
        }
        // Persist edits even when the replacement track cannot start.
        self.queue_changed().await;
        transition?;
        Ok(value)
    }
    pub async fn queue_changed(&self) {
        self.sync_pending().await;
        self.mark_dirty();
        self.changed(vec!["playlist"]);
    }
    async fn finish_queue(&self) -> Result<()> {
        let (single, repeat, index, current) = {
            let p = self.player.lock().await;
            (
                p.single,
                p.repeat,
                p.queue.cursor().unwrap_or(0),
                p.queue.current,
            )
        };
        if single != 0 {
            if repeat {
                self.play_inner(PlayTarget::Position(index)).await?;
            } else {
                self.stop_inner().await;
                self.finish_transition(current, single == 2).await;
            }
        } else {
            self.next_inner(false).await?;
        }
        Ok(())
    }
    fn record_listening(&self, left: Option<(crate::model::TrackInfo, u64, bool)>) {
        if let Some((track, ms, skipped)) = left {
            self.gx.listened(&track, ms, skipped);
        }
    }
    fn record_play(track: crate::model::TrackInfo) {
        tokio::task::spawn_blocking(move || crate::spotify::record(&track));
    }
    /// Status includes the catalog's notice, so tell listeners when it changes.
    fn announce_notice(&self) {
        let notice = self.catalog.notice();
        let mut announced = self.announced_notice.lock();
        if *announced != notice {
            *announced = notice;
            self.changed(vec!["player"]);
        }
    }
    pub async fn tick(&self) -> Result<()> {
        self.announce_notice();
        let crossfade = self.crossfade();
        match self.catalog.reload_settings().await {
            Ok(true) => self.changed(vec!["stored_playlist"]),
            Err(error) => log::warn!("{error:#}"),
            _ => {}
        }
        if self.crossfade() != crossfade {
            self.changed(vec!["options"]);
        }
        self.gx.configure(self.catalog.settings.lock().gx);
        if self.catalog.demo {
            let _control = self.control.lock().await;
            let s = self.playback().await;
            if s.playing
                && s.entry
                    .is_some_and(|e| s.position_ms >= e.track.duration_ms)
                && let Err(error) = self.finish_queue().await
            {
                self.fail_inner(format!("{error:#}")).await;
                return Err(error);
            }
        } else {
            let _control = self.control.lock().await;
            let loading = self.player.lock().await.phase.loading_since();
            if loading.is_some_and(|at| at.elapsed() > START_TIMEOUT) {
                self.fail_inner(format!(
                    "Audio did not start within {} seconds. Check rspc doctor; retry play to reconnect.",
                    START_TIMEOUT.as_secs()
                ))
                .await;
            } else if loading.is_some() {
                let soloist = self.spotify.player.read().await.clone();
                if let Some(soloist) = soloist
                    && let Err(error) = soloist.ask_again().await
                {
                    log::debug!("asking for a song again: {error:#}");
                }
            }
        }
        Ok(())
    }
    pub async fn shutdown_audio(&self) {
        let local = self.local.player.write().await.take();
        if let Some(local) = local {
            local.shutdown().await;
        }
        let soloist = self.spotify.player.write().await.take();
        if let Some(soloist) = soloist {
            soloist.shutdown().await;
        }
    }
    pub fn watch_local(&self) {
        self.catalog.local.watch(self.tx.clone());
    }
    pub async fn diagnostics(&self) -> String {
        let p = self.player.lock().await;
        let loading = p.is_loading();
        let error = super::protocol::clean(&p.error);
        let active = match p.backend {
            Some(Backend::Spotify) => "spotify",
            Some(Backend::Mpd) => "mpd",
            None => "none",
        };
        let queue_control = if p.external { "spotify" } else { "rspc" };
        let catalog_auth = crate::spotify::connection::description();
        let request = p.request.unwrap_or(0);
        let timing = p
            .last_spotify_start
            .map_or_else(String::new, |(setup, load)| {
                format!(
                    "last_spotify_setup_ms: {}\nlast_spotify_load_ms: {}\n",
                    setup.as_millis(),
                    load.as_millis()
                )
            });
        drop(p);
        let n = self.spotify.player.read().await;
        let detail = n
            .as_ref()
            .map(|n| n.diagnostics())
            .unwrap_or_else(|| "audio_engine: soloist\nlogged_in: 0\n".into());
        let local = self
            .local
            .player
            .read()
            .await
            .as_ref()
            .map(|p| p.diagnostics())
            .unwrap_or_else(|| "mpd_connected: 0\n".into());
        let requests = crate::spotify::client::diagnostics();
        let gx = self.gx.diagnostics();
        format!(
            "engine: rspc\nactive_source: {active}\nqueue_control: {queue_control}\ncatalog_auth: {catalog_auth}\nplayer_request: {request}\nloading: {}\n{timing}{}{local}{requests}{gx}error: {error}\n",
            u8::from(loading),
            detail
        )
    }
}

#[cfg(test)]
mod tests;
