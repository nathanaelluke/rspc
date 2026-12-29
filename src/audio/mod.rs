//! Makes the sound of songs: Spotify through Soloist, which has its own
//! output, and local files and web streams through a mixer.
mod local;
mod mixer;
mod resample;
pub mod soloist;
#[cfg(test)]
mod tests;

use crate::{config::PlayerSettings, fields::Fields, playback::Updates};
use anyhow::{Context, Result};
use local::{LocalPlayer, Start};
use mixer::Mixer;
use parking_lot::Mutex;
use soloist::SoloistPlayer;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

pub use local::{cover, info};

/// Callers make sure that only one method runs at a time.
pub struct AudioEngine {
    mixer: Arc<Mixer>,
    local: LocalPlayer,
    /// Started with these settings.
    soloist: Mutex<Option<(PlayerSettings, Arc<SoloistPlayer>)>>,
    /// Soloist plays our song, not a local one or that of another device.
    soloist_plays: AtomicBool,
    updates: Updates,
}

impl AudioEngine {
    pub fn new(silent: bool, updates: Updates) -> Self {
        let mixer = Mixer::new(None, silent);
        Self {
            local: LocalPlayer::new(Arc::clone(&mixer), updates.clone()),
            mixer,
            soloist: Mutex::default(),
            soloist_plays: AtomicBool::new(false),
            updates,
        }
    }

    /// Apply other settings. A Spotify song that plays keeps the old ones.
    pub async fn configure(&self, settings: &PlayerSettings, playing: bool) {
        self.mixer.use_device(settings.audio_device.clone());
        if playing && self.soloist_plays.load(Relaxed) {
            return;
        }
        let same = matches!(&*self.soloist.lock(), Some((old, _)) if old == settings);
        if !same {
            self.close_soloist().await;
        }
    }

    /// Soloist, if it is what plays.
    fn active_soloist(&self) -> Option<Arc<SoloistPlayer>> {
        if !self.soloist_plays.load(Relaxed) {
            return None;
        }
        let soloist = self.soloist.lock();
        soloist.as_ref().map(|(_, player)| Arc::clone(player))
    }

    pub fn volume(&self) -> u8 {
        self.mixer.volume()
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        if let Some(soloist) = self.active_soloist() {
            soloist.set_volume(volume).await?;
        }
        self.mixer.set_volume(volume);
        Ok(())
    }

    async fn close_soloist(&self) {
        let soloist = self.soloist.lock().take();
        if let Some((_, soloist)) = soloist {
            soloist.shutdown().await;
        }
    }

    async fn stop_soloist(&self) {
        let soloist = self.soloist.lock().clone();
        if let Some((_, soloist)) = soloist
            && let Err(error) = soloist.stop().await
        {
            log::warn!("Soloist does not stop, so it is closed: {error:#}");
            self.close_soloist().await;
        }
    }

    /// Forget the Spotify login.
    pub async fn close_spotify(&self) {
        self.close_soloist().await;
        self.release();
    }

    /// Something else plays on Soloist, which rspc must not control.
    pub fn release(&self) {
        self.soloist_plays.store(false, Relaxed);
    }

    async fn open_mixer(&self) -> Result<()> {
        let mixer = Arc::clone(&self.mixer);
        let opened = tokio::task::spawn_blocking(move || mixer.open()).await;
        opened?.context("cannot open the audio device")
    }

    pub async fn play_local(
        &self,
        settings: &PlayerSettings,
        music_directory: Option<PathBuf>,
        uri: &str,
        request: u64,
        position: u64,
        crossfade: u8,
    ) -> Result<()> {
        let uri = uri.to_owned();
        let prepare = move || local::prepare(&uri, music_directory);
        let prepared = tokio::task::spawn_blocking(prepare).await??;
        self.open_mixer().await?;
        self.stop_soloist().await;
        self.release();
        let generation = if crossfade > 0 {
            self.local.fade_out();
            self.mixer.crossfade(crossfade)
        } else {
            self.local.stop();
            self.mixer.cut()
        };
        self.mixer.set_paused(false);
        let start = Start {
            request,
            generation,
            position,
            normalization: settings.normalization,
        };
        self.local.play(prepared, start);
        Ok(())
    }

    pub async fn play_soloist(
        &self,
        settings: &PlayerSettings,
        uri: &str,
        request: u64,
        position: u64,
    ) -> Result<()> {
        self.local.stop();
        self.mixer.cut();
        let soloist = self.soloist(settings).await?;
        self.soloist_plays.store(true, Relaxed);
        soloist.load(uri, request, position, self.volume()).await
    }

    /// Let the Spotify song of this request fade into another one.
    pub async fn queue_next(&self, request: u64, uri: &str) -> Result<()> {
        match self.active_soloist() {
            Some(soloist) => soloist.queue_next(request, uri).await,
            None => Ok(()),
        }
    }

    async fn soloist(&self, settings: &PlayerSettings) -> Result<Arc<SoloistPlayer>> {
        if let Some((old, player)) = &*self.soloist.lock()
            && old == settings
            && !player.is_closed()
        {
            return Ok(Arc::clone(player));
        }
        // Two processes cannot use the same folder.
        self.close_soloist().await;
        let player = SoloistPlayer::start(settings, self.volume(), self.updates.clone()).await?;
        let player = Arc::new(player);
        *self.soloist.lock() = Some((settings.clone(), Arc::clone(&player)));
        Ok(player)
    }

    pub async fn set_paused(&self, paused: bool) -> Result<()> {
        if let Some(soloist) = self.active_soloist() {
            return soloist.set_paused(paused).await;
        }
        self.mixer.set_paused(paused);
        Ok(())
    }

    pub async fn stop(&self) {
        self.stop_soloist().await;
        self.release();
        self.local.stop();
        self.mixer.cut();
    }

    pub async fn seek(&self, position: u64) -> Result<()> {
        if let Some(soloist) = self.active_soloist() {
            return soloist.seek(position).await;
        }
        self.local.seek(position);
        Ok(())
    }

    pub fn diagnostics(&self, settings: &PlayerSettings, fields: &mut Fields) {
        let backend = if self.mixer.silent { "null" } else { "cpal" };
        fields.add("audio_backend", backend);
        let device = settings.audio_device.as_deref();
        fields.add("audio_device", device.unwrap_or("default"));
        let player = match &*self.soloist.lock() {
            Some((_, soloist)) if soloist.is_closed() => "soloist_stopped",
            Some((_, soloist)) if soloist.is_logged_in() => "soloist",
            Some(_) => "soloist_unpaired",
            None if soloist::binary().is_none() => "soloist_missing",
            None if soloist::has_credentials() => "soloist_ready",
            None => "soloist_unpaired",
        };
        fields.add("spotify_playback", player);
    }

    pub async fn shutdown(&self) {
        self.local.stop();
        self.close_soloist().await;
        let mixer = Arc::clone(&self.mixer);
        let _ = tokio::task::spawn_blocking(move || mixer.close()).await;
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.local.stop();
        self.mixer.close();
    }
}
