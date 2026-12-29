//! Core playback engine coordinating queue, unified in-process audio, and clients.
mod events;
mod player;
mod runtime;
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
    playback::{AudioUpdate, Direction},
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
use player::{Player, Source};
use shuffle::Shuffle;

const START_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct Saved {
    pub queue_path: PathBuf,
    pub(super) queue_changed: AtomicBool,
    pub(super) options_changed: AtomicBool,
    pub(super) options: parking_lot::Mutex<Options>,
}

pub struct Engine {
    pub catalog: Arc<Catalog>,
    pub player: Mutex<Player>,
    pub events: watch::Sender<HashMap<Subsystem, u64>>,
    pub shutdown: watch::Sender<bool>,
    pub started: Instant,
    /// Number of connected frontends.
    pub clients: watch::Sender<usize>,
    pub(super) announced_notice: parking_lot::Mutex<Option<String>>,
    pub(super) saved: Saved,
    pub(super) audio: parking_lot::Mutex<Option<Arc<AudioEngine>>>,
    pub(super) request: AtomicU64,
    crossfade_override: AtomicU8,
    pub(super) has_crossfade_override: AtomicBool,
    pub(super) control: Mutex<()>,
    pub gx: Gx,
    pub(super) tx: mpsc::UnboundedSender<AudioUpdate>,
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

    /// Lazily open the shared audio engine off the async worker pool so audio
    /// device initialization never stalls Tokio. Caller holds `control`.
    pub(super) async fn audio(&self, volume: u8) -> Result<Arc<AudioEngine>> {
        if let Some(audio) = self.audio.lock().as_ref() {
            return Ok(Arc::clone(audio));
        }
        let device = self.catalog.settings.lock().player.audio_device.clone();
        let force_null = cfg!(test) || self.catalog.account.is_demo();
        let tx = self.tx.clone();
        let crossfade = self.crossfade().unwrap_or(0);
        let audio = tokio::task::spawn_blocking(move || {
            let audio = AudioEngine::open(device.as_deref(), force_null, tx)?;
            audio.set_initial_volume(volume.min(100));
            audio.set_crossfade(crossfade);
            Ok::<_, anyhow::Error>(audio)
        })
        .await
        .context("opening audio output failed")??;
        let selected = self
            .audio
            .lock()
            .get_or_insert_with(|| Arc::clone(&audio))
            .clone();
        if !Arc::ptr_eq(&selected, &audio) {
            audio.shutdown().await;
        }
        Ok(selected)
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
        let audio = self.audio.lock().clone();
        if let Some(audio) = audio {
            if pause {
                audio.pause().await;
            } else {
                audio.resume().await;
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

    pub(super) async fn stop_playing(&self) {
        let left = {
            let mut p = self.player.lock().await;
            let left = p.leave_song();
            p.release(Phase::Stopped);
            p.position_ms = 0;
            p.pending_ids.clear();
            left
        };
        self.record_listening(left);
        let audio = self.audio.lock().clone();
        if let Some(audio) = audio {
            audio.stop().await;
        }
        self.changed([Subsystem::Player]);
    }

    pub(super) async fn fail(&self, error: String) {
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
        if backend.is_some() && !self.catalog.account.is_demo() {
            let audio = self.audio.lock().clone();
            if let Some(audio) = audio {
                audio.seek(ms).await?;
            }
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
        let audio = self.audio.lock().clone();
        if let Some(audio) = audio {
            audio.set_volume(volume).await;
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

    pub(super) async fn change_song_with(
        &self,
        direction: Direction,
        crossfade: Option<u8>,
    ) -> Result<()> {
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
}

#[cfg(test)]
mod tests;
