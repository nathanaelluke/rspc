//! Core playback engine coordinating queue, backends, and clients.
mod events;
mod player;
mod shuffle;
mod start;

use super::{
    Subsystem,
    catalog::Catalog,
    gx::{self, Gx},
    options::{self, Mode, Options},
    queue::{POSITION_OUT_OF_RANGE, Queue},
};
use crate::{
    fields::Fields,
    playback::{AudioUpdate, Backend, Direction},
    soloist::Soloist,
    spotify::Account,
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
use player::{LeftSong, Player, Source, VolumeSource};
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
    /// Held while the connection is opened or closed.
    starting: Mutex<()>,
    /// The number of the last request.
    request: AtomicU64,
}

/// What is already on the disk.
pub(super) struct Saved {
    pub queue_path: PathBuf,
    queue_changed: AtomicBool,
    options_changed: AtomicBool,
    options: parking_lot::Mutex<Options>,
}

pub struct Engine {
    pub catalog: Arc<Catalog>,
    pub player: Mutex<Player>,
    pub events: watch::Sender<HashMap<Subsystem, u64>>,
    pub shutdown: watch::Sender<bool>,
    pub started: Instant,
    /// Number of connected frontends.
    pub clients: watch::Sender<usize>,
    announced_notice: parking_lot::Mutex<Option<String>>,
    pub(super) saved: Saved,
    pub(super) spotify: SpotifyAudio,
    local: LocalAudio,
    pub(super) control: Mutex<()>,
    pub gx: Gx,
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

/// A new value, or a step from the current one.
#[derive(Clone, Copy, Debug)]
pub enum Change<T> {
    To(T),
    By(T),
}

fn seek_position_ms(seconds: f64, start_ms: u64, duration_ms: u64) -> Result<u64> {
    ensure!(seconds.is_finite(), "no such time in the song");
    ensure!(duration_ms > 0, "you cannot seek in this stream");
    Ok((seconds * 1000.0 + start_ms as f64).clamp(0.0, duration_ms as f64) as u64)
}

impl Engine {
    /// An engine with a small library that only exists in memory. It plays no
    /// sound.
    pub async fn demo(
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let catalog = Catalog::new(Account::demo(), None);
        let engine = Self::new(catalog, None, queue_path, tx).await?;
        let mut player = engine.player.lock().await;
        if player.queue.entries.is_empty() {
            player.queue.add(crate::spotify::demo::tracks(), 0)?;
        }
        drop(player);
        Ok(engine)
    }
    pub async fn new(
        catalog: Catalog,
        gx_files: Option<gx::Files>,
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let queue = Queue::load(&queue_path)?;
        let options = Options::load(&options::path(&queue_path));
        catalog
            .remember(queue.entries.iter().map(|e| e.track.clone()).collect())
            .await;
        let catalog = Arc::new(catalog);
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
                source: Source::Nobody,
                setup_time: Duration::ZERO,
                last_spotify_start: None,
                dismissed: None,
                shuffle: None,
                skipping: false,
                song_left: false,
                volume_source: match options.volume {
                    Some(level) => VolumeSource::Restored {
                        level,
                        mpd: options.mpd_volume,
                    },
                    None => VolumeSource::Unknown,
                },
            }),
            gx: Gx::new(gx_files, events.clone()),
            events,
            shutdown,
            started: Instant::now(),
            clients: watch::Sender::new(0),
            announced_notice: parking_lot::Mutex::new(None),
            saved: Saved {
                queue_path,
                queue_changed: AtomicBool::new(false),
                options_changed: AtomicBool::new(false),
                options: parking_lot::Mutex::new(options),
            },
            spotify: Default::default(),
            local: Default::default(),
            control: Mutex::new(()),
            tx,
            crossfade: Default::default(),
        }))
    }
    /// An engine that is signed out and has no files.
    #[cfg(test)]
    pub(super) async fn offline(
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let catalog = Catalog::new(Account::spotify(None), None);
        Self::new(catalog, None, queue_path, tx).await
    }
    #[cfg(test)]
    pub(super) fn expect_soloist(&self, epoch: u64) {
        self.spotify.epoch.store(epoch, Ordering::Relaxed);
    }
    pub fn changed(&self, subsystems: impl IntoIterator<Item = Subsystem>) {
        self.events.send_modify(|changes| {
            for subsystem in subsystems {
                if matches!(subsystem, Subsystem::Options | Subsystem::Mixer) {
                    self.saved.options_changed.store(true, Ordering::Relaxed);
                }
                *changes.entry(subsystem).or_default() += 1;
            }
        });
    }
    pub fn mark_dirty(&self) {
        self.saved.queue_changed.store(true, Ordering::Relaxed);
        self.saved.options_changed.store(true, Ordering::Relaxed);
    }
    pub async fn flush(&self) -> Result<()> {
        // The queue has to be saved even if this fails.
        let gx = self.gx.flush().await;
        if self.saved.queue_changed.swap(false, Ordering::Relaxed) {
            let queue = self.player.lock().await.queue.clone();
            let path = self.saved.queue_path.clone();
            let result = tokio::task::spawn_blocking(move || queue.save(&path))
                .await
                .context("the queue could not be saved")
                .and_then(|result| result);
            if result.is_err() {
                self.saved.queue_changed.store(true, Ordering::Relaxed);
            }
            result?;
        }
        if self.saved.options_changed.swap(false, Ordering::Relaxed) {
            let options = self.player.lock().await.options();
            if *self.saved.options.lock() != options {
                let path = options::path(&self.saved.queue_path);
                let latest = options.clone();
                let result = tokio::task::spawn_blocking(move || latest.save(&path))
                    .await
                    .context("the playback settings could not be saved")
                    .and_then(|result| result);
                if result.is_err() {
                    self.saved.options_changed.store(true, Ordering::Relaxed);
                }
                result?;
                *self.saved.options.lock() = options;
            }
        }
        gx
    }
    pub async fn clear_error(&self) {
        self.player.lock().await.error.clear();
        self.catalog.clear_notice();
        self.changed([Subsystem::Player]);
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
    pub(super) async fn running_soloist(&self) -> Option<Arc<Soloist>> {
        let soloist = self.spotify.player.read().await.clone();
        soloist.filter(|soloist| !soloist.invalid())
    }
    /// Soloist, which is started if it does not run.
    async fn soloist(&self) -> Result<Arc<Soloist>> {
        if let Some(soloist) = self.running_soloist().await {
            return Ok(soloist);
        }
        let _guard = self.spotify.starting.lock().await;
        if let Some(soloist) = self.running_soloist().await {
            return Ok(soloist);
        }
        // Its files stay locked until it has exited.
        let old = self.spotify.player.write().await.take();
        if let Some(old) = old {
            old.shutdown().await;
        }
        let epoch = self.spotify.epoch.fetch_add(1, Ordering::Relaxed) + 1;
        let options = self.catalog.settings.lock().player.clone();
        let soloist = Arc::new(Soloist::connect(epoch, &options, self.tx.clone()).await?);
        *self.spotify.player.write().await = Some(Arc::clone(&soloist));
        Ok(soloist)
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
        let _guard = self.local.starting.lock().await;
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
        let old = self.local.player.write().await.take();
        if let Some(old) = old {
            old.shutdown().await;
        }
        let player =
            super::local::Player::connect(self.catalog.local.settings(), self.tx.clone()).await?;
        *self.local.player.write().await = Some(Arc::clone(&player));
        Ok(player)
    }
    pub async fn sync_pending(&self) {
        let mut player = self.player.lock().await;
        let p = &mut *player;
        if p.random && !p.is_stopped() && !p.is_external() && p.queue.cursor().is_some() {
            let shuffle = p.shuffle.get_or_insert_with(Shuffle::default);
            shuffle.sync(&p.queue, p.repeat);
            if p.single == Mode::Off {
                p.pending_ids = shuffle.pending().to_vec();
                return;
            }
        } else {
            p.shuffle = None;
        }
        let ids = match p.queue.cursor().filter(|_| !p.is_stopped()) {
            None => Vec::new(),
            Some(index) if p.single != Mode::Off => {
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
    pub async fn prepare_audio(&self) -> Result<()> {
        self.soloist().await.map(|_| ())
    }
    pub async fn login_spotify(&self) -> Result<String> {
        let _control = self.control.lock().await;
        ensure!(
            !self.catalog.account.is_demo(),
            "The demo has no Spotify login"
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
        let result = self.start(target, 0).await;
        self.report_control_result(result).await
    }

    async fn report_control_result(&self, result: Result<()>) -> Result<()> {
        if let Err(error) = &result {
            self.player.lock().await.error = format!("{error:#}");
            self.changed([Subsystem::Player]);
        }
        result
    }
    pub async fn pause(&self, paused: Option<bool>) -> Result<()> {
        let _control = self.control.lock().await;
        let result = self.set_paused(paused).await;
        self.report_control_result(result).await
    }

    async fn set_paused(&self, paused: Option<bool>) -> Result<()> {
        let (state, index, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.queue.cursor(), p.backend(), p.request())
        };
        let pause = paused.unwrap_or(state.playing);
        if state.stopped || backend.is_none() {
            if pause {
                return Ok(());
            }
            // Stopped playback has the position zero.
            return self
                .start(PlayTarget::Position(index.unwrap_or(0)), state.position_ms)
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
                if let Some(soloist) = soloist {
                    if pause {
                        soloist.pause().await?
                    } else {
                        soloist.play().await?
                    }
                }
            }
        }
        let mut p = self.player.lock().await;
        if p.backend() == backend
            && p.request() == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            let position_ms = p.playback().position_ms;
            p.set_position(position_ms);
            p.set_playing(!pause);
        }
        drop(p);
        self.changed([Subsystem::Player]);
        Ok(())
    }
    pub async fn stop(&self) {
        let _control = self.control.lock().await;
        self.stop_playing().await;
        self.gx.playback_taken_over();
    }
    // The caller serializes playback transitions with the control lock.
    async fn stop_playing(&self) {
        let left = {
            let mut p = self.player.lock().await;
            let already_left = p.song_left;
            let left = p.leave_song();
            if !already_left
                && !p.is_stopped()
                && let Some(at) = p.queue.cursor()
            {
                p.dismissed = p.queue.entries[at].track.uri.clone();
            }
            p.release(Phase::Stopped);
            p.position_ms = 0;
            p.pending_ids.clear();
            left
        };
        self.record_listening(left);
        let soloist = self.spotify.player.read().await.clone();
        if let Some(soloist) = soloist {
            soloist.stop().await;
        }
        let local = self.local.player.read().await.clone();
        if let Some(local) = local
            && let Err(error) = local.stop().await
        {
            log::warn!("stopping local MPD: {error}");
        }
        self.changed([Subsystem::Player]);
    }
    async fn fail(&self, error: String) {
        self.stop_playing().await;
        let current = {
            let mut p = self.player.lock().await;
            p.error = error;
            p.queue.current
        };
        self.gx.song_failed(current);
        self.changed([Subsystem::Player]);
    }
    pub async fn seek(&self, to: Change<f64>) -> Result<()> {
        let _control = self.control.lock().await;
        self.seek_current(to).await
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
            return self.start(PlayTarget::Id(id), position_ms).await;
        }
        self.seek_current(Change::To(seconds)).await
    }

    async fn seek_current(&self, to: Change<f64>) -> Result<()> {
        let (state, backend, request) = {
            let p = self.player.lock().await;
            (p.playback(), p.backend(), p.request())
        };
        let duration = state.entry.as_ref().map_or(0, |e| e.track.duration_ms);
        let ms = match to {
            Change::To(seconds) => seek_position_ms(seconds, 0, duration)?,
            Change::By(seconds) => seek_position_ms(seconds, state.position_ms, duration)?,
        };
        match backend {
            Some(Backend::Mpd) => {
                let local = self.local.player.read().await.clone();
                if let Some(local) = local {
                    local.seek(ms).await?;
                }
            }
            Some(Backend::Spotify) => {
                let soloist = self.spotify.player.read().await.clone();
                if let Some(soloist) = soloist {
                    soloist.seek(ms.min(u32::MAX as u64) as u32).await?;
                }
            }
            // A paused replacement has no backend until resume. Keep its seek
            // position without sending commands to the previously used player.
            None => {}
        }
        let mut p = self.player.lock().await;
        if p.backend() == backend
            && p.request() == request
            && p.queue.current == state.entry.as_ref().map(|entry| entry.id)
        {
            p.set_position(ms);
        }
        drop(p);
        self.changed([Subsystem::Player]);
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
        if self.catalog.account.is_demo() || settled(self.player.lock().await.volume_source) {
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
                self.changed([Subsystem::Mixer]);
            }
            return true;
        }
        p.volume_source != VolumeSource::Unknown
    }
    pub async fn volume(&self, to: Change<i64>) {
        let _control = self.control.lock().await;
        if matches!(to, Change::By(_)) && !self.seed_volume().await {
            self.player.lock().await.error =
                "The volume is not known before the first song plays; set an exact one instead"
                    .into();
            self.changed([Subsystem::Player]);
            return;
        }
        let (volume, backend) = {
            let p = self.player.lock().await;
            let volume = match to {
                Change::To(volume) => volume,
                Change::By(step) => step.saturating_add(p.volume.into()),
            };
            (volume.clamp(0, 100) as u8, p.backend())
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
        match result {
            Ok(()) => {
                p.set_volume(volume, Instant::now());
                drop(p);
                self.changed([Subsystem::Mixer]);
            }
            Err(error) => {
                p.error = error.to_string();
                drop(p);
                self.changed([Subsystem::Mixer, Subsystem::Player]);
            }
        }
    }
    pub async fn skip(&self, direction: Direction) -> Result<()> {
        let _control = self.control.lock().await;
        if direction == Direction::Next {
            self.player.lock().await.skipping = true;
        }
        let result = self.change_song(direction).await;
        self.player.lock().await.skipping = false;
        self.report_control_result(result).await
    }

    async fn change_song(&self, direction: Direction) -> Result<()> {
        if self.player.lock().await.is_external() {
            // Spotify owns a context started from a phone or restored session.
            // Keep its next/previous controls until the user selects an rspc entry.
            self.soloist().await?.skip(direction).await?;
            return Ok(());
        }
        let (next, old) = {
            let mut p = self.player.lock().await;
            let next = match (direction, p.queue.cursor()) {
                (Direction::Next, Some(index)) => p.next_target(index),
                // Nothing was selected yet, so begin with the first song.
                (Direction::Next, None) => p.queue.entries.first().map(|_| PlayTarget::Position(0)),
                (Direction::Previous, cursor) => Some(p.previous_target(cursor.unwrap_or(0))),
            };
            (next, p.queue.current)
        };
        if let Some(target) = next {
            self.start(target, 0).await?;
        } else {
            self.stop_playing().await;
            self.gx.queue_ended();
        }
        if direction == Direction::Next {
            self.consume(old).await;
        }
        Ok(())
    }

    /// Remove the song that was played, if the user wants that.
    async fn consume(&self, played: Option<u32>) {
        let (consumed, mode_changed) = {
            let mut p = self.player.lock().await;
            let mode = p.queue.consume;
            let left = p.is_stopped() || p.queue.current != played;
            let consumed = left && p.queue.consume_finished(played);
            (consumed, mode != p.queue.consume)
        };
        if consumed {
            self.queue_changed().await;
        }
        if mode_changed {
            self.modes_changed(consumed);
        }
    }
    pub(super) fn modes_changed(&self, queue_dirty: bool) {
        if queue_dirty {
            self.mark_dirty();
        } else {
            self.saved.options_changed.store(true, Ordering::Relaxed);
        }
        self.changed([Subsystem::Options]);
    }

    pub async fn clear_queue(&self) {
        let _control = self.control.lock().await;
        self.gx.queue_cleared();
        self.stop_playing().await;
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
        let (value, replaced, replacement, paused, left) = {
            let mut p = self.player.lock().await;
            let old = p.queue.current;
            let old_playback = p.playback();
            let old_uri = old_playback
                .entry
                .as_ref()
                .and_then(|entry| entry.track.uri.clone());
            let old_left = (!p.is_stopped() && !p.is_loading()).then(|| {
                old_playback.entry.map(|entry| LeftSong {
                    track: entry.track,
                    position_ms: old_playback.position_ms,
                    skipped: false,
                })
            });
            let value = edit(&mut p.queue)?;
            let selected = old != p.queue.current;
            if selected {
                self.changed([Subsystem::Player]);
            }
            // Editing a stopped queue must not start anything.
            let replaced = selected && !p.is_stopped();
            let paused = p.phase == Phase::Paused;
            let (replacement, left) = if replaced {
                let target = p.replacement();
                p.queue.current = target
                    .as_ref()
                    .and_then(|target| target.index(&p.queue).ok())
                    .map(|index| p.queue.entries[index].id);
                // Detach the deleted song before stop_playing/start so leave_song
                // does not attribute its elapsed play time to the replacement,
                // without altering `phase` (which preserves active shuffle state).
                p.dismissed = old_uri;
                p.song_left = true;
                (target, old_left.flatten())
            } else {
                (None, None)
            };
            (value, replaced, replacement, paused, left)
        };
        self.record_listening(left);
        let transition = if replaced {
            match replacement {
                Some(_) if paused => {
                    // Selecting a replacement must not briefly start audio.
                    // Resume will load it and apply any seek made while paused.
                    self.stop_playing().await;
                    self.player.lock().await.phase = Phase::Paused;
                    self.changed([Subsystem::Player]);
                    Ok(())
                }
                Some(target) => self.start(target, 0).await,
                None => {
                    self.stop_playing().await;
                    self.gx.queue_ended();
                    Ok(())
                }
            }
        } else {
            Ok(())
        };
        if let Err(error) = &transition {
            self.fail(format!("{error:#}")).await;
        }
        // Persist edits even when the replacement track cannot start.
        self.queue_changed().await;
        transition?;
        Ok(value)
    }
    pub async fn queue_changed(&self) {
        self.sync_pending().await;
        self.mark_dirty();
        self.changed([Subsystem::Playlist]);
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
        if single == Mode::Off {
            return self.change_song(Direction::Next).await;
        }
        if repeat {
            return self.start(PlayTarget::Position(index), 0).await;
        }
        self.stop_playing().await;
        if single == Mode::Oneshot {
            self.player.lock().await.single = Mode::Off;
            self.modes_changed(false);
        }
        self.consume(current).await;
        Ok(())
    }
    fn record_listening(&self, left: Option<LeftSong>) {
        if let Some(song) = left {
            self.gx
                .listened(&song.track, song.position_ms, song.skipped);
        }
    }
    fn record_play(&self, track: crate::model::TrackInfo) {
        let catalog = Arc::clone(&self.catalog);
        tokio::task::spawn_blocking(move || catalog.account.record(&track));
    }
    /// Status includes the catalog's notice, so tell listeners when it changes.
    fn announce_notice(&self) {
        let notice = self.catalog.notice();
        let mut announced = self.announced_notice.lock();
        if *announced != notice {
            *announced = notice;
            self.changed([Subsystem::Player]);
        }
    }
    pub async fn tick(&self) -> Result<()> {
        self.announce_notice();
        let crossfade = self.crossfade();
        match self.catalog.reload_settings().await {
            Ok(true) => self.changed([Subsystem::StoredPlaylist]),
            Err(error) => log::warn!("{error:#}"),
            _ => {}
        }
        if self.crossfade() != crossfade {
            self.changed([Subsystem::Options]);
        }
        self.gx.configure(self.catalog.settings.lock().gx);
        if self.catalog.account.is_demo() {
            let _control = self.control.lock().await;
            let s = self.playback().await;
            if s.playing
                && s.entry
                    .is_some_and(|e| s.position_ms >= e.track.duration_ms)
                && let Err(error) = self.finish_queue().await
            {
                self.fail(format!("{error:#}")).await;
                return Err(error);
            }
        } else {
            let loading = self.player.lock().await.phase.loading_since();
            if loading.is_none() {
                return Ok(());
            }
            let _control = self.control.lock().await;
            let loading = self.player.lock().await.phase.loading_since();
            if loading.is_some_and(|at| at.elapsed() > START_TIMEOUT) {
                self.fail(format!(
                    "The song did not start within {} seconds. Play it again to reconnect, or look at rspc doctor.",
                    START_TIMEOUT.as_secs()
                ))
                .await;
            } else if loading.is_some() {
                let soloist = self.spotify.player.read().await.clone();
                if let Some(soloist) = soloist
                    && let Err(error) = soloist.request_again().await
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
    /// Everything that `rspc doctor` and the launcher want to know.
    pub async fn diagnostics(&self) -> String {
        let mut fields = Fields::default();
        fields.add("engine", "rspc");
        fields.add("catalog_auth", crate::spotify::connection::description());
        {
            let p = self.player.lock().await;
            let source = match p.backend() {
                Some(Backend::Spotify) => "spotify",
                Some(Backend::Mpd) => "mpd",
                None => "none",
            };
            fields.add("active_source", source);
            let control = if p.is_external() { "spotify" } else { "rspc" };
            fields.add("queue_control", control);
            fields.add("player_request", p.request().unwrap_or(0));
            fields.add("loading", u8::from(p.is_loading()));
            if let Some(start) = p.last_spotify_start {
                fields.add("last_spotify_setup_ms", start.setup.as_millis());
                fields.add("last_spotify_load_ms", start.load.as_millis());
            }
            fields.add("error", &p.error);
        }
        if let Some(soloist) = self.spotify.player.read().await.as_ref() {
            soloist.diagnostics(&mut fields);
        }
        let mpd_configured = !self.catalog.local.settings().address.is_empty();
        fields.add("mpd_configured", u8::from(mpd_configured));
        if let Some(local) = self.local.player.read().await.as_ref() {
            local.diagnostics(&mut fields);
        }
        crate::spotify::client::diagnostics(&mut fields);
        self.gx.diagnostics(&mut fields);
        fields.into_text()
    }
}

#[cfg(test)]
mod tests;
