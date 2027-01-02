//! The player: it has the queue, and tells the audio engine what to play.
mod play;
mod player;
mod shuffle;

use super::{
    Subsystem,
    catalog::Catalog,
    gx::{self, Gx},
    options::{self, Mode, Options},
    queue::Queue,
    undo::Undo,
};
use crate::{
    audio::AudioEngine,
    fields::Fields,
    playback::{Backend, Direction, Updates},
    spotify::Account,
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, atomic::AtomicU64},
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, watch};

use player::Player;
pub use player::{Phase, PlayTarget};

const START_TIMEOUT: Duration = Duration::from_secs(30);
/// The overlap can also change in Spotify's apps.
const CHECK_OVERLAP: Duration = Duration::from_secs(15 * 60);
/// In milliseconds.
const RESTART_AFTER: u64 = 5000;

/// What the files contain. The queue is represented by what changes with it.
#[derive(PartialEq)]
struct Saved {
    queue: (u32, Option<u32>, Mode),
    options: Options,
}

pub struct Engine {
    pub catalog: Arc<Catalog>,
    pub player: Mutex<Player>,
    /// Counts the changes.
    pub events: watch::Sender<HashMap<Subsystem, u64>>,
    pub shutdown: watch::Sender<bool>,
    /// The number of interfaces and other clients.
    pub clients: watch::Sender<usize>,
    pub gx: Gx,
    pub(super) undo: parking_lot::Mutex<Undo>,
    announced_notice: parking_lot::Mutex<Option<String>>,
    pub(super) queue_path: PathBuf,
    saved: parking_lot::Mutex<Saved>,
    audio: AudioEngine,
    requests: AtomicU64,
    /// Whether songs overlap on the Spotify account, and when that was asked.
    overlap: parking_lot::Mutex<Option<(bool, Instant)>>,
    /// Held while something starts, stops or edits, so that this never overlaps.
    pub(super) control: Mutex<()>,
    /// Serializes queue and playlist undo/redo steps.
    pub(super) queue_undo: Mutex<()>,
    pub(super) playlist_undo: Mutex<()>,
}

/// A new value, or a step from the current one.
#[derive(Clone, Copy, Debug)]
pub enum Change<T> {
    To(T),
    By(T),
}

impl Engine {
    /// A player without sound that plays made-up songs.
    pub async fn demo(queue_path: PathBuf, updates: Updates) -> Result<Arc<Self>> {
        let catalog = Catalog::new(Account::demo(), None);
        let engine = Self::new(catalog, None, queue_path, updates).await?;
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
        updates: Updates,
    ) -> Result<Arc<Self>> {
        let queue = Queue::load(&queue_path)?;
        let options = Options::load(&options::path(&queue_path));
        catalog.remember(queue.entries.iter().map(|e| e.track.clone()).collect());
        let audio = AudioEngine::new(cfg!(test) || catalog.account.is_demo(), updates);
        audio.set_volume(options.volume.unwrap_or(100)).await?;
        let events = watch::Sender::default();
        let player = Player::new(queue, &options);
        Ok(Arc::new(Self {
            catalog: Arc::new(catalog),
            gx: Gx::new(gx_files, events.clone()),
            undo: parking_lot::Mutex::default(),
            events,
            shutdown: watch::Sender::new(false),
            clients: watch::Sender::new(0),
            announced_notice: parking_lot::Mutex::default(),
            queue_path,
            saved: parking_lot::Mutex::new(Saved {
                queue: player.queue.state(),
                options,
            }),
            player: Mutex::new(player),
            audio,
            requests: AtomicU64::new(0),
            overlap: parking_lot::Mutex::default(),
            control: Mutex::new(()),
            queue_undo: Mutex::new(()),
            playlist_undo: Mutex::new(()),
        }))
    }

    #[cfg(test)]
    pub(super) async fn offline(queue_path: PathBuf, updates: Updates) -> Result<Arc<Self>> {
        let catalog = Catalog::new(Account::spotify(None), None);
        Self::new(catalog, None, queue_path, updates).await
    }

    pub fn changed(&self, subsystems: impl IntoIterator<Item = Subsystem>) {
        self.events.send_modify(|changes| {
            for subsystem in subsystems {
                *changes.entry(subsystem).or_default() += 1;
            }
        });
    }

    /// Show a problem without stopping.
    pub(super) async fn show_error<T>(&self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.player.lock().await.error = format!("{error:#}");
            self.changed([Subsystem::Player]);
        }
        result
    }

    pub async fn play(&self, index: usize) -> Result<()> {
        self.play_target(PlayTarget::Position(index)).await
    }

    pub async fn play_id(&self, id: u32) -> Result<()> {
        self.play_target(PlayTarget::Id(id)).await
    }

    async fn play_target(&self, target: PlayTarget) -> Result<()> {
        let _control = self.control.lock().await;
        self.show_error(self.start(target, 0, 0).await).await
    }

    /// Pause or resume, or change between the two.
    pub async fn pause(&self, pause: Option<bool>) -> Result<()> {
        let _control = self.control.lock().await;
        let result = async {
            let (pause, source, position) = {
                let player = self.player.lock().await;
                let sounds = player.phase.is_playing()
                    || player.phase.is_loading() && !player.pause_requested;
                (pause.unwrap_or(sounds), player.source, player.position())
            };
            if source.is_some() {
                self.audio.set_paused(pause).await?;
                let mut player = self.player.lock().await;
                if player.source == source {
                    let position = player.position();
                    player.set_position(position);
                    player.request_pause(pause);
                }
                drop(player);
                self.changed([Subsystem::Player]);
            } else if !pause {
                let index = self.player.lock().await.queue.cursor().unwrap_or(0);
                self.start(PlayTarget::Position(index), position, 0).await?;
            }
            Ok(())
        };
        self.show_error(result.await).await
    }

    pub async fn stop(&self) {
        let _control = self.control.lock().await;
        self.stop_playing().await;
        self.gx.playback_taken_over();
    }

    /// Go to another song, or back to the start of one that has played for a while.
    pub async fn skip(&self, direction: Direction) -> Result<()> {
        let _control = self.control.lock().await;
        let restart = {
            let player = self.player.lock().await;
            player.duration() > 0 && player.position() > RESTART_AFTER
        };
        if direction == Direction::Previous && restart {
            let result = self.seek_now(Change::To(0.0)).await;
            return self.show_error(result).await;
        }
        self.player.lock().await.skipping = direction == Direction::Next;
        let result = self.change_song(direction, 0).await;
        self.player.lock().await.skipping = false;
        self.show_error(result).await
    }

    /// Go to a time in seconds.
    pub async fn seek(&self, to: Change<f64>) -> Result<()> {
        let _control = self.control.lock().await;
        self.seek_now(to).await
    }

    async fn seek_now(&self, to: Change<f64>) -> Result<()> {
        let (source, position, duration) = {
            let player = self.player.lock().await;
            (player.source, player.position(), player.duration())
        };
        let seconds = match to {
            Change::To(seconds) => seconds,
            Change::By(seconds) => position as f64 / 1000.0 + seconds,
        };
        ensure!(seconds.is_finite(), "no such time in the song");
        ensure!(duration > 0, "you cannot seek in this stream");
        let position = ((seconds * 1000.0).max(0.0) as u64).min(duration);
        if source.is_some() {
            self.audio.seek(position).await?;
        }
        let mut player = self.player.lock().await;
        if player.source == source {
            player.set_position(position);
        }
        drop(player);
        self.changed([Subsystem::Player]);
        Ok(())
    }

    pub fn volume(&self) -> u8 {
        self.audio.volume()
    }

    pub async fn set_volume(&self, to: Change<i64>) {
        let _control = self.control.lock().await;
        let volume = match to {
            Change::To(volume) => volume,
            Change::By(step) => step.saturating_add(self.volume().into()),
        };
        let result = self.audio.set_volume(volume.clamp(0, 100) as u8).await;
        if self.show_error(result).await.is_ok() {
            self.changed([Subsystem::Mixer]);
        }
    }

    pub async fn set_mode(&self, name: &str, mode: Mode) {
        let _control = self.control.lock().await;
        let mut player = self.player.lock().await;
        match name {
            "repeat" => player.repeat = mode != Mode::Off,
            "random" => player.random = mode != Mode::Off,
            "single" => player.single = mode,
            _ => player.queue.consume = mode,
        }
        player.plan();
        drop(player);
        self.changed([Subsystem::Options]);
    }

    pub async fn queue_changed(&self) {
        self.player.lock().await.plan();
        self.changed([Subsystem::Playlist]);
    }

    pub async fn clear_queue(&self) {
        let _control = self.control.lock().await;
        self.gx.queue_cleared();
        self.stop_playing().await;
        {
            let queue = &mut self.player.lock().await.queue;
            queue.entries.clear();
            queue.current = None;
            queue.changed();
        }
        self.queue_changed().await;
    }

    /// Change the queue. If the current song is gone, continue with another one.
    pub async fn edit_queue<T>(&self, edit: impl FnOnce(&mut Queue) -> Result<T>) -> Result<T> {
        let _control = self.control.lock().await;
        let mut player = self.player.lock().await;
        let old = player.queue.current;
        let left = player.left_song();
        let value = edit(&mut player.queue)?;
        let mut result = Ok(());
        if player.queue.current == old || player.phase == Phase::Stopped {
            drop(player);
        } else {
            let paused = player.phase == Phase::Paused || player.pause_requested;
            let target = player.replacement();
            let index = target.and_then(|target| target.index(&player.queue).ok());
            player.queue.current = index.map(|index| player.queue.entries[index].id);
            player.song_left = true;
            drop(player);
            if let Some(song) = left {
                self.gx.listened(&song.track, song.position, false);
            }
            if let Some(target) = target.filter(|_| !paused) {
                result = self.start(target, 0, 0).await;
            } else {
                self.stop_playing().await;
                if target.is_some() {
                    self.player.lock().await.phase = Phase::Paused;
                } else {
                    self.gx.queue_ended();
                }
            }
            self.changed([Subsystem::Player]);
        }
        if let Err(error) = &result {
            self.fail(format!("{error:#}")).await;
        }
        self.queue_changed().await;
        result.map(|()| value)
    }

    /// Save what has changed.
    pub async fn flush(&self) -> Result<()> {
        let gx = self.gx.flush().await;
        let (state, options, queue) = {
            let player = self.player.lock().await;
            let state = player.queue.state();
            let changed = self.saved.lock().queue != state;
            let queue = changed.then(|| player.queue.clone());
            (state, player.options(self.volume()), queue)
        };
        if let Some(queue) = queue {
            let path = self.queue_path.clone();
            let saved = tokio::task::spawn_blocking(move || queue.save(&path)).await;
            saved?.context("the queue could not be saved")?;
            self.saved.lock().queue = state;
        }
        if self.saved.lock().options != options {
            options
                .save(&options::path(&self.queue_path))
                .context("the playback settings could not be saved")?;
            self.saved.lock().options = options;
        }
        gx
    }

    /// Use the settings from the config, unless they are still the same.
    pub async fn reload_settings(&self) {
        let changes = self.catalog.reload_settings().await;
        let changes = changes.unwrap_or_else(|error| {
            // The interface explains problems in the config. Music must still play.
            log::warn!("the config is not used until it is fixed: {error:#}");
            Default::default()
        });
        if changes.rules || changes.mpd {
            self.changed([Subsystem::StoredPlaylist]);
        }
        let (player, gx) = {
            let settings = self.catalog.settings.lock();
            (settings.player.clone(), settings.gx)
        };
        self.gx.configure(gx);
        if changes.player {
            let playing = self.player.lock().await.phase.is_playing();
            self.audio.configure(&player, playing).await;
        }
    }

    /// Use another Spotify login, or none.
    pub async fn reload_auth(&self) {
        if self.catalog.account.is_demo() {
            return;
        }
        let _control = self.control.lock().await;
        self.clear_playlist_undo().await;
        if self.player.lock().await.backend() == Some(Backend::Spotify) {
            self.stop_playing().await;
        }
        self.audio.close_spotify().await;
        self.catalog.account.disconnect().await;
        self.catalog.reload_auth();
        self.gx.reload();
        self.changed([
            Subsystem::Database,
            Subsystem::StoredPlaylist,
            Subsystem::Player,
        ]);
    }

    pub async fn shutdown_audio(&self) {
        self.audio.shutdown().await;
    }

    pub async fn diagnostics(&self) -> String {
        let mut fields = Fields::default();
        fields.add("engine", "rspc");
        fields.add("catalog_auth", self.catalog.account.auth_description());
        {
            let player = self.player.lock().await;
            let source = match player.backend() {
                Some(Backend::Spotify) => "spotify",
                Some(Backend::Mpd) => "mpd",
                None => "none",
            };
            fields.add("active_source", source);
            fields.add("loading", u8::from(player.phase.is_loading()));
            fields.add("error", &player.error);
        }
        {
            let settings = self.catalog.settings.lock();
            self.audio.diagnostics(&settings.player, &mut fields);
            fields.add("crossfade_secs", settings.crossfade);
        }
        let mpd = &self.catalog.local;
        fields.add("mpd_configured", u8::from(mpd.is_configured()));
        fields.add("mpd_connected", u8::from(mpd.is_connected().await));
        self.gx.diagnostics(&mut fields);
        fields.into_text()
    }
}

#[cfg(test)]
mod tests;
