//! Makes the sound of songs: Spotify through Soloist or librespot, local files, and
//! web streams. Soloist has its own output. The others share a mixer.
mod local;
mod mixer;
mod resample;
pub mod soloist;
mod spotify;
#[cfg(test)]
mod tests;

use crate::{
    config::{PlayerSettings, SpotifyBackend},
    fields::Fields,
    playback::{Backend, Updates},
};
use anyhow::{Context, Result};
use librespot_core::{SpotifyUri, session::Session};
use local::{LocalPlayer, Start};
use mixer::Mixer;
use parking_lot::Mutex;
use soloist::SoloistPlayer;
use spotify::SpotifyPlayer;
use std::{path::PathBuf, sync::Arc};

pub use local::{cover, info};

/// Callers make sure that only one method runs at a time.
pub struct AudioEngine {
    mixer: Arc<Mixer>,
    local: LocalPlayer,
    librespot: Mutex<Option<SpotifyPlayer>>,
    /// Plays the end of the last song.
    fading: Mutex<Option<SpotifyPlayer>>,
    /// Started with these settings.
    soloist: Mutex<Option<(PlayerSettings, Arc<SoloistPlayer>)>>,
    backend: Mutex<Option<Backend>>,
    updates: Updates,
}

impl AudioEngine {
    pub fn new(silent: bool, updates: Updates) -> Self {
        let mixer = Mixer::new(None, silent);
        Self {
            local: LocalPlayer::new(Arc::clone(&mixer), updates.clone()),
            mixer,
            librespot: Mutex::default(),
            fading: Mutex::default(),
            soloist: Mutex::default(),
            backend: Mutex::default(),
            updates,
        }
    }

    /// Whether these settings play Spotify through Soloist.
    pub fn use_soloist(settings: &PlayerSettings) -> bool {
        match settings.backend {
            SpotifyBackend::Soloist => true,
            SpotifyBackend::Librespot => false,
            SpotifyBackend::Auto => !cfg!(test) && soloist::is_ready(),
        }
    }

    /// Apply other settings. A Spotify song that plays keeps the old ones.
    pub async fn configure(&self, settings: &PlayerSettings, playing: bool) {
        self.mixer.use_device(settings.audio_device.clone());
        if playing && self.plays(Backend::Spotify) {
            return;
        }
        let same = matches!(&*self.soloist.lock(), Some((old, _)) if old == settings);
        if !same {
            self.close_soloist().await;
        }
        if Self::use_soloist(settings) {
            self.close_librespot();
        }
    }

    fn plays(&self, backend: Backend) -> bool {
        *self.backend.lock() == Some(backend)
    }

    /// Soloist, if it is what plays.
    fn active_soloist(&self) -> Option<Arc<SoloistPlayer>> {
        if !self.plays(Backend::Spotify) {
            return None;
        }
        let soloist = self.soloist.lock();
        soloist.as_ref().map(|(_, player)| Arc::clone(player))
    }

    /// Soloist owns its output, so its songs cannot fade into others.
    pub fn can_crossfade(&self) -> bool {
        self.active_soloist().is_none()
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

    fn close_librespot(&self) {
        // Closing waits for a thread, which must not happen inside the lock.
        for slot in [&self.fading, &self.librespot] {
            let player = slot.lock().take();
            drop(player);
        }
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
        self.close_librespot();
        self.close_soloist().await;
        if self.plays(Backend::Spotify) {
            self.mixer.cut();
            self.release();
        }
    }

    /// Something else plays on Soloist, which rspc must not control.
    pub fn release(&self) {
        *self.backend.lock() = None;
    }

    /// Let the mixer switch to a new song, and return the number for its samples.
    fn switch(&self, backend: Backend, crossfade: u8) -> u64 {
        let old = self.fading.lock().take();
        drop(old);
        let generation = if crossfade > 0 {
            self.local.fade_out();
            let librespot = self.librespot.lock().take();
            if let Some(librespot) = &librespot {
                librespot.fade_out();
            }
            *self.fading.lock() = librespot;
            self.mixer.crossfade(crossfade)
        } else {
            self.local.stop();
            if backend == Backend::Mpd
                && let Some(librespot) = &*self.librespot.lock()
            {
                librespot.stop();
            }
            self.mixer.cut()
        };
        self.mixer.set_paused(false);
        *self.backend.lock() = Some(backend);
        generation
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
        let start = Start {
            request,
            generation: self.switch(Backend::Mpd, crossfade),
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
        self.close_librespot();
        let soloist = self.soloist(settings).await?;
        *self.backend.lock() = Some(Backend::Spotify);
        soloist.load(uri, request, position, self.volume()).await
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

    pub async fn play_librespot(
        &self,
        settings: &PlayerSettings,
        session: Session,
        uri: &str,
        request: u64,
        position: u64,
        crossfade: u8,
    ) -> Result<()> {
        let song = SpotifyUri::from_uri(uri)?;
        self.open_mixer().await?;
        self.close_soloist().await;
        let generation = self.switch(Backend::Spotify, crossfade);
        let normalization = settings.normalization;
        let player = self.librespot.lock().take();
        let player = player
            .filter(|player| player.fits(&session, normalization))
            .unwrap_or_else(|| {
                let (mixer, updates) = (Arc::clone(&self.mixer), self.updates.clone());
                SpotifyPlayer::new(session, normalization, mixer, updates)
            });
        player.load(song, request, generation, position);
        *self.librespot.lock() = Some(player);
        Ok(())
    }

    /// Load a song in advance. Soloist does that by itself.
    pub fn preload(&self, uri: &str) {
        if let Some(player) = &*self.librespot.lock() {
            player.preload(uri);
        }
    }

    pub async fn set_paused(&self, paused: bool) -> Result<()> {
        if let Some(soloist) = self.active_soloist() {
            return soloist.set_paused(paused).await;
        }
        if self.plays(Backend::Spotify)
            && let Some(player) = &*self.librespot.lock()
        {
            player.set_paused(paused);
        }
        self.mixer.set_paused(paused);
        Ok(())
    }

    pub async fn stop(&self) {
        self.stop_soloist().await;
        self.switch(Backend::Mpd, 0);
        self.release();
    }

    pub async fn seek(&self, position: u64) -> Result<()> {
        if let Some(soloist) = self.active_soloist() {
            return soloist.seek(position).await;
        }
        let old = self.fading.lock().take();
        drop(old);
        if self.plays(Backend::Mpd) {
            self.local.seek(position);
        } else if let Some(player) = &*self.librespot.lock() {
            player.seek(position);
        }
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
            None if self.librespot.lock().is_some() => "librespot",
            None if Self::use_soloist(settings) => "soloist_ready",
            None => "librespot_ready",
        };
        fields.add("spotify_playback", player);
    }

    pub async fn shutdown(&self) {
        self.local.stop();
        self.close_librespot();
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
