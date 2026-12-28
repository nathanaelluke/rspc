//! Core playback engine coordinating queue, unified in-process audio, and clients.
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
    audio::AudioEngine,
    fields::Fields,
    playback::{AudioUpdate, Backend, Direction},
    spotify::Account,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc, watch};

pub use player::Phase;
pub use player::Playback;
use player::{LeftSong, Player, Source};
use shuffle::Shuffle;

const START_TIMEOUT: Duration = Duration::from_secs(30);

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
    pub(super) audio: parking_lot::Mutex<Option<Arc<AudioEngine>>>,
    pub(super) request: AtomicU64,
    crossfade_override: AtomicU8,
    has_crossfade_override: AtomicBool,
    pub(super) control: Mutex<()>,
    pub gx: Gx,
    tx: mpsc::UnboundedSender<AudioUpdate>,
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
    /// An engine with an in-memory demo library (silent playback).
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
        let initial_volume = options.volume.unwrap_or(100).min(100);
        Ok(Arc::new(Self {
            catalog,
            player: Mutex::new(Player {
                queue,
                repeat: options.repeat,
                random: options.random,
                single: options.single,
                phase: Phase::Stopped,
                volume: initial_volume,
                position_ms: 0,
                last_tick: Instant::now(),
                pending_ids: Vec::new(),
                error: String::new(),
                source: Source::Nobody,
                shuffle: None,
                skipping: false,
                song_left: false,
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
            audio: parking_lot::Mutex::new(None),
            request: AtomicU64::new(0),
            crossfade_override: AtomicU8::new(0),
            has_crossfade_override: AtomicBool::new(false),
            control: Mutex::new(()),
            tx,
        }))
    }

    #[cfg(test)]
    pub(super) async fn offline(
        queue_path: PathBuf,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let catalog = Catalog::new(Account::spotify(None), None);
        Self::new(catalog, None, queue_path, tx).await
    }

    /// Lazily open the shared audio engine. Uses the headless null sink in
    /// unit tests, demo mode, or when `RSPC_AUDIO_BACKEND=null`.
    pub(super) fn audio(&self) -> Result<Arc<AudioEngine>> {
        let mut slot = self.audio.lock();
        if let Some(audio) = slot.as_ref() {
            return Ok(Arc::clone(audio));
        }
        let device = self.catalog.settings.lock().player.audio_device.clone();
        let force_null = cfg!(test) || self.catalog.account.is_demo();
        let audio = AudioEngine::open(device.as_deref(), force_null, self.tx.clone())?;
        let volume = self.saved.options.lock().volume.unwrap_or(100).min(100);
        audio.set_volume(volume);
        audio.set_crossfade(self.crossfade().unwrap_or(0));
        *slot = Some(Arc::clone(&audio));
        Ok(audio)
    }

    pub fn crossfade(&self) -> Option<u8> {
        if self.has_crossfade_override.load(Ordering::Relaxed) {
            Some(self.crossfade_override.load(Ordering::Relaxed))
        } else {
            self.catalog.settings.lock().crossfade
        }
    }

    pub fn set_crossfade(&self, seconds: u8) {
        let clamped = seconds.min(crate::config::MAX_CROSSFADE);
        self.crossfade_override.store(clamped, Ordering::Relaxed);
        self.has_crossfade_override.store(true, Ordering::Relaxed);
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.set_crossfade(clamped);
        }
        self.changed([Subsystem::Options]);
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

    pub fn audio_format(&self) -> String {
        self.audio
            .lock()
            .as_ref()
            .map(|a| a.format())
            .unwrap_or_default()
    }

    pub async fn playback(&self) -> Playback {
        self.player.lock().await.playback()
    }

    pub async fn sync_pending(&self) {
        let mut player = self.player.lock().await;
        let p = &mut *player;
        if p.random && !p.is_stopped() && p.queue.cursor().is_some() {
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
            return self
                .start(PlayTarget::Position(index.unwrap_or(0)), state.position_ms)
                .await;
        }
        if let Some(audio) = self.audio.lock().as_ref() {
            if pause {
                audio.pause();
            } else {
                audio.resume();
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

    async fn stop_playing(&self) {
        let left = {
            let mut p = self.player.lock().await;
            let left = p.leave_song();
            p.release(Phase::Stopped);
            p.position_ms = 0;
            p.pending_ids.clear();
            left
        };
        self.record_listening(left);
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.stop();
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
        if backend.is_some()
            && !self.catalog.account.is_demo()
            && let Some(audio) = self.audio.lock().as_ref()
        {
            audio.seek(ms)?;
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

    pub async fn volume(&self, to: Change<i64>) {
        let _control = self.control.lock().await;
        let volume = {
            let mut p = self.player.lock().await;
            let volume = match to {
                Change::To(volume) => volume,
                Change::By(step) => step.saturating_add(p.volume.into()),
            }
            .clamp(0, 100) as u8;
            p.volume = volume;
            volume
        };
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.set_volume(volume);
        }
        self.changed([Subsystem::Mixer]);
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
        self.change_song_with(direction, None).await
    }

    async fn change_song_with(&self, direction: Direction, crossfade: Option<u8>) -> Result<()> {
        let (next, old) = {
            let mut p = self.player.lock().await;
            let next = match (direction, p.queue.cursor()) {
                (Direction::Next, Some(index)) => p.next_target(index),
                (Direction::Next, None) => p.queue.entries.first().map(|_| PlayTarget::Position(0)),
                (Direction::Previous, cursor) => Some(p.previous_target(cursor.unwrap_or(0))),
            };
            (next, p.queue.current)
        };
        if let Some(target) = next {
            match crossfade {
                Some(secs) if secs > 0 => self.start_crossfade(target, secs).await?,
                _ => self.start(target, 0).await?,
            }
        } else {
            self.stop_playing().await;
            self.gx.queue_ended();
        }
        if direction == Direction::Next {
            self.consume(old).await;
        }
        Ok(())
    }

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
            let replaced = selected && !p.is_stopped();
            let paused = p.phase == Phase::Paused;
            let (replacement, left) = if replaced {
                let target = p.replacement();
                p.queue.current = target
                    .as_ref()
                    .and_then(|target| target.index(&p.queue).ok())
                    .map(|index| p.queue.entries[index].id);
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
        self.finish_queue_with(None).await
    }

    async fn finish_queue_with(&self, crossfade: Option<u8>) -> Result<()> {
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
            return self.change_song_with(Direction::Next, crossfade).await;
        }
        if repeat {
            return match crossfade {
                Some(secs) if secs > 0 => {
                    self.start_crossfade(PlayTarget::Position(index), secs)
                        .await
                }
                _ => self.start(PlayTarget::Position(index), 0).await,
            };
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
        let config_crossfade = self.catalog.settings.lock().crossfade;
        match self.catalog.reload_settings().await {
            Ok(true) => self.changed([Subsystem::StoredPlaylist]),
            Err(error) => log::warn!("{error:#}"),
            _ => {}
        }
        if self.catalog.settings.lock().crossfade != config_crossfade {
            self.has_crossfade_override.store(false, Ordering::Relaxed);
        }
        let next_crossfade = self.crossfade();
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.set_crossfade(next_crossfade.unwrap_or(0));
        }
        if next_crossfade != crossfade {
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
            let fade_secs = next_crossfade.unwrap_or(0);
            let should_crossfade = if fade_secs > 0 {
                let p = self.player.lock().await;
                let pb = p.playback();
                let fade_ms = u64::from(fade_secs) * 1000;
                let has_next = p
                    .queue
                    .cursor()
                    .and_then(|idx| p.next_song_position(idx))
                    .is_some();
                pb.playing
                    && !p.is_loading()
                    && has_next
                    && pb.entry.as_ref().is_some_and(|e| {
                        e.track.duration_ms > fade_ms + 2000
                            && pb.position_ms >= e.track.duration_ms.saturating_sub(fade_ms)
                    })
            } else {
                false
            };
            if should_crossfade {
                let _control = self.control.lock().await;
                let still_due = {
                    let p = self.player.lock().await;
                    let pb = p.playback();
                    let fade_ms = u64::from(fade_secs) * 1000;
                    pb.playing
                        && !p.is_loading()
                        && pb.entry.as_ref().is_some_and(|e| {
                            e.track.duration_ms > fade_ms + 2000
                                && pb.position_ms >= e.track.duration_ms.saturating_sub(fade_ms)
                        })
                };
                if still_due && let Err(error) = self.finish_queue_with(Some(fade_secs)).await {
                    self.fail(format!("{error:#}")).await;
                    return Err(error);
                }
                return Ok(());
            }
            let loading = self.player.lock().await.phase.loading_since();
            if loading.is_none() {
                return Ok(());
            }
            let _control = self.control.lock().await;
            let loading = self.player.lock().await.phase.loading_since();
            if loading.is_some_and(|at| at.elapsed() > START_TIMEOUT) {
                self.fail(format!(
                    "The song did not start within {} seconds. Play it again or check rspc doctor.",
                    START_TIMEOUT.as_secs()
                ))
                .await;
            }
        }
        Ok(())
    }

    pub async fn shutdown_audio(&self) {
        if let Some(audio) = self.audio.lock().take() {
            audio.shutdown();
        }
    }

    /// Apply a live Spotify login or logout without restarting the daemon.
    pub async fn reload_auth(&self) {
        if self.catalog.account.is_demo() {
            return;
        }
        let _control = self.control.lock().await;
        let playing_spotify = self.player.lock().await.backend() == Some(Backend::Spotify);
        if playing_spotify {
            self.stop_playing().await;
        }
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.reset_spotify();
        }
        crate::spotify::connection::reset().await;
        let next_dir = super::catalog::directory();
        self.catalog.reload_auth(Some(next_dir)).await;
        self.changed([
            Subsystem::Database,
            Subsystem::StoredPlaylist,
            Subsystem::Player,
        ]);
    }

    pub fn watch_local(&self) {
        self.catalog.local.watch(self.tx.clone());
    }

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
            fields.add("player_request", p.request().unwrap_or(0));
            fields.add("loading", u8::from(p.is_loading()));
            fields.add("error", &p.error);
        }
        if let Some(audio) = self.audio.lock().as_ref() {
            audio.diagnostics(&mut fields);
        } else {
            fields.add(
                "audio_backend",
                if self.catalog.account.is_demo() {
                    "null"
                } else {
                    "idle"
                },
            );
            fields.add(
                "audio_device",
                self.catalog
                    .settings
                    .lock()
                    .player
                    .audio_device
                    .as_deref()
                    .unwrap_or("default"),
            );
            fields.add("crossfade_secs", self.crossfade().unwrap_or(0));
        }
        let mpd_configured = !self.catalog.local.settings().address.is_empty();
        fields.add("mpd_configured", u8::from(mpd_configured));
        let mpd_connected = self.catalog.local.is_connected().await;
        fields.add("mpd_connected", u8::from(mpd_connected));
        crate::spotify::client::diagnostics(&mut fields);
        self.gx.diagnostics(&mut fields);
        fields.into_text()
    }
}

#[cfg(test)]
mod tests;
