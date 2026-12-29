//! Unified audio engine for Spotify (Soloist or in-process librespot), local
//! files, and HTTP streams.
mod local;
mod resample;
pub mod sink;
pub mod soloist;
mod spotify;

use crate::{
    config::{Normalization, PlayerSettings, SpotifyBackend},
    fields::Fields,
    model::TrackInfo,
    playback::{AudioUpdate, Backend},
};
use anyhow::{Context, Result};
use librespot_core::session::Session;
use local::LocalPlayback;
use sink::{OutputDevice, SharedMixer};
use soloist::SoloistPlayback;
use spotify::SpotifyPlayback;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::{OnceCell, mpsc};

pub fn probe_local_track(path: &Path) -> Option<TrackInfo> {
    local::probe_metadata(path)
}

pub fn read_local_artwork(path: &Path) -> Option<(String, Vec<u8>)> {
    local::read_embedded_artwork(path)
}

struct MixerOutput {
    mixer: Arc<SharedMixer>,
    local: LocalPlayback,
}

impl Drop for MixerOutput {
    fn drop(&mut self) {
        self.local.stop();
        self.mixer.shutdown();
    }
}

pub struct AudioEngine {
    output: OnceCell<MixerOutput>,
    audio_device: parking_lot::Mutex<Option<String>>,
    force_null: bool,
    spotify: parking_lot::Mutex<Option<SpotifyPlayback>>,
    fading_spotify: parking_lot::Mutex<Option<SpotifyPlayback>>,
    soloist: parking_lot::Mutex<Option<Arc<SoloistPlayback>>>,
    soloist_settings: parking_lot::Mutex<Option<PlayerSettings>>,
    soloist_connect: tokio::sync::Mutex<()>,
    active_backend: parking_lot::Mutex<Option<Backend>>,
    volume: AtomicU8,
    crossfade_secs: AtomicU8,
    tx: mpsc::UnboundedSender<AudioUpdate>,
}

impl AudioEngine {
    pub fn open(
        audio_device: Option<&str>,
        force_null: bool,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            output: OnceCell::new(),
            audio_device: parking_lot::Mutex::new(audio_device.map(str::to_owned)),
            force_null,
            spotify: parking_lot::Mutex::new(None),
            fading_spotify: parking_lot::Mutex::new(None),
            soloist: parking_lot::Mutex::new(None),
            soloist_settings: parking_lot::Mutex::new(None),
            soloist_connect: tokio::sync::Mutex::new(()),
            active_backend: parking_lot::Mutex::new(None),
            volume: AtomicU8::new(100),
            crossfade_secs: AtomicU8::new(0),
            tx,
        }))
    }

    /// Apply updated `spotify.*` player settings from a live config reload.
    pub async fn apply_player_settings(&self, settings: &PlayerSettings, playing: bool) {
        {
            let mut dev = self.audio_device.lock();
            if *dev != settings.audio_device {
                *dev = settings.audio_device.clone();
                if let Some(output) = self.output.get() {
                    output
                        .mixer
                        .set_output_device(settings.audio_device.clone());
                }
            }
        }
        let spotify_active = playing && *self.active_backend.lock() == Some(Backend::Spotify);
        if !spotify_active {
            let soloist_changed = self
                .soloist_settings
                .lock()
                .as_ref()
                .is_some_and(|prev| !prev.same_soloist_config(settings));
            if soloist_changed || !Self::use_soloist(settings) {
                self.close_soloist().await;
            }
            if Self::use_soloist(settings) {
                self.drop_librespot();
            }
        }
    }

    pub fn use_soloist(settings: &PlayerSettings) -> bool {
        match settings.backend {
            SpotifyBackend::Soloist => true,
            SpotifyBackend::Librespot => false,
            SpotifyBackend::Auto => !cfg!(test) && soloist::is_ready(),
        }
    }

    async fn mixer_output(&self) -> Result<&MixerOutput> {
        self.output
            .get_or_try_init(|| async {
                let device = self.audio_device.lock().clone();
                let force_null = self.force_null;
                let tx = self.tx.clone();
                let output = tokio::task::spawn_blocking(move || {
                    let mixer = SharedMixer::open(device.as_deref(), force_null)?;
                    let local = LocalPlayback::new(Arc::clone(&mixer), tx);
                    Ok::<_, anyhow::Error>(MixerOutput { mixer, local })
                })
                .await
                .context("opening audio output failed")??;
                output.mixer.set_volume(self.volume.load(Ordering::Relaxed));
                Ok(output)
            })
            .await
    }

    #[cfg(test)]
    pub fn volume(&self) -> u8 {
        self.volume.load(Ordering::Relaxed)
    }

    pub async fn set_volume(&self, value: u8) -> Result<()> {
        let clamped = value.min(100);
        if *self.active_backend.lock() == Some(Backend::Spotify) {
            let soloist = self.soloist.lock().clone();
            if let Some(soloist) = soloist {
                soloist.set_volume(clamped).await?;
            }
        }
        self.set_initial_volume(clamped);
        Ok(())
    }

    pub fn set_initial_volume(&self, value: u8) {
        let clamped = value.min(100);
        self.volume.store(clamped, Ordering::Relaxed);
        if let Some(output) = self.output.get() {
            output.mixer.set_volume(clamped);
        }
    }

    pub fn crossfade(&self) -> u8 {
        self.crossfade_secs.load(Ordering::Relaxed)
    }

    pub fn set_crossfade(&self, seconds: u8) {
        self.crossfade_secs
            .store(seconds.min(crate::config::MAX_CROSSFADE), Ordering::Relaxed);
    }

    /// Whether the currently active stream plays through [`SharedMixer`] and
    /// therefore supports equal-power mixer crossfading.
    pub fn supports_mixer_crossfade(&self) -> bool {
        match *self.active_backend.lock() {
            Some(Backend::Spotify) => self.soloist.lock().is_none(),
            _ => true,
        }
    }

    pub(crate) fn release_if_relinquished(&self, request: u64) -> bool {
        let mut active = self.active_backend.lock();
        if *active == Some(Backend::Spotify)
            && self
                .soloist
                .lock()
                .as_ref()
                .is_some_and(|s| s.relinquished(request))
        {
            *active = None;
            return true;
        }
        false
    }

    pub fn format(&self) -> String {
        match *self.active_backend.lock() {
            Some(Backend::Mpd) => self
                .output
                .get()
                .map(|o| o.local.format())
                .unwrap_or_default(),
            Some(Backend::Spotify) => "audio: 44100:f:2\n".into(),
            None => String::new(),
        }
    }

    // Take the handles out of their slots before joining the player threads.
    fn stop_fading_spotify(&self) {
        let old = self.fading_spotify.lock().take();
        drop(old);
    }

    fn fade_spotify(&self) {
        let outgoing = self.spotify.lock().take();
        if let Some(sp) = outgoing {
            sp.detach_for_fade();
            let old = self.fading_spotify.lock().replace(sp);
            drop(old);
        }
    }

    fn drop_librespot(&self) {
        self.stop_fading_spotify();
        let old = self.spotify.lock().take();
        drop(old);
    }

    async fn stop_soloist(&self) {
        let soloist = self.soloist.lock().clone();
        if let Some(soloist) = soloist
            && let Err(error) = soloist.stop().await
        {
            log::warn!("Soloist stop failed, shutting down: {error:#}");
            self.close_soloist().await;
        }
    }

    async fn close_soloist(&self) {
        let old = self.soloist.lock().take();
        *self.soloist_settings.lock() = None;
        if let Some(old) = old {
            old.shutdown().await;
        }
    }

    /// Tear down cached Spotify playback handles (e.g. after `rspc login --logout`).
    pub async fn reset_spotify(&self) {
        self.drop_librespot();
        self.close_soloist().await;
        if *self.active_backend.lock() == Some(Backend::Spotify) {
            if let Some(output) = self.output.get() {
                output.mixer.clear();
            }
            *self.active_backend.lock() = None;
        }
    }

    pub async fn outputs(&self) -> Vec<OutputDevice> {
        let active = self.audio_device.lock().clone();
        let force_null = self.force_null;
        if force_null {
            return sink::enumerate_outputs(active.as_deref(), true);
        }
        tokio::task::spawn_blocking(move || sink::enumerate_outputs(active.as_deref(), false))
            .await
            .unwrap_or_else(|_| sink::enumerate_outputs(None, true))
    }

    /// Switch the active audio output by MPD output ID.
    /// Returns `None` if `id` does not match any enumerated output.
    pub async fn select_output(&self, id: u32, enable: Option<bool>) -> Option<Option<String>> {
        let outputs = self.outputs().await;
        let target = outputs.into_iter().find(|o| o.id == id)?;
        let next_device = match enable {
            Some(false) => {
                if target.enabled && target.id != 0 {
                    None
                } else {
                    self.audio_device.lock().clone()
                }
            }
            Some(true) => (target.id != 0).then_some(target.name),
            None => {
                if target.enabled && target.id != 0 {
                    None
                } else {
                    (target.id != 0).then_some(target.name)
                }
            }
        };
        {
            let mut dev = self.audio_device.lock();
            if *dev != next_device {
                *dev = next_device.clone();
                if let Some(output) = self.output.get() {
                    output.mixer.set_output_device(next_device.clone());
                }
            }
        }
        Some(next_device)
    }

    pub async fn play_local(
        &self,
        uri: &str,
        request: u64,
        position_ms: u64,
        music_dir: Option<PathBuf>,
        crossfade_secs: Option<u8>,
        normalization: Option<Normalization>,
    ) -> Result<()> {
        let uri_owned = uri.to_owned();
        let prepared = tokio::task::spawn_blocking(move || {
            LocalPlayback::prepare(&uri_owned, music_dir.as_deref())
        })
        .await
        .context("opening local audio failed")??;
        let output = self.mixer_output().await?;
        self.stop_soloist().await;
        let fade = crossfade_secs.unwrap_or(0);
        self.stop_fading_spotify();
        let generation = if fade > 0 {
            self.fade_spotify();
            output.mixer.begin_crossfade(fade)
        } else {
            let generation = output.mixer.begin_hard_cut();
            if let Some(sp) = self.spotify.lock().as_ref() {
                sp.stop();
            }
            generation
        };
        output.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Mpd);
        output.local.start_prepared(
            prepared,
            request,
            generation,
            position_ms,
            fade > 0,
            normalization,
        )
    }

    pub async fn play_spotify_soloist(
        &self,
        settings: &PlayerSettings,
        uri: &str,
        request: u64,
        position_ms: u64,
    ) -> Result<()> {
        if let Some(output) = self.output.get() {
            output.local.stop();
            output.mixer.begin_hard_cut();
        }
        self.drop_librespot();
        let soloist = self.ensure_soloist(settings).await?;
        let volume = self.volume.load(Ordering::Relaxed);
        *self.active_backend.lock() = Some(Backend::Spotify);
        soloist.load(uri, request, position_ms, volume).await
    }

    async fn ensure_soloist(&self, settings: &PlayerSettings) -> Result<Arc<SoloistPlayback>> {
        let same_settings = self
            .soloist_settings
            .lock()
            .as_ref()
            .is_none_or(|prev| prev.same_soloist_config(settings));
        if same_settings
            && let Some(existing) = self.soloist.lock().as_ref()
            && !existing.is_invalid()
        {
            return Ok(Arc::clone(existing));
        }
        let _guard = self.soloist_connect.lock().await;
        let same_settings = self
            .soloist_settings
            .lock()
            .as_ref()
            .is_none_or(|prev| prev.same_soloist_config(settings));
        if same_settings
            && let Some(existing) = self.soloist.lock().as_ref()
            && !existing.is_invalid()
        {
            return Ok(Arc::clone(existing));
        }
        // A disconnected or reconfigured process may still hold the data directory lock.
        self.close_soloist().await;
        let vol = self.volume.load(Ordering::Relaxed);
        let connected = Arc::new(SoloistPlayback::connect(settings, vol, self.tx.clone()).await?);
        *self.soloist.lock() = Some(Arc::clone(&connected));
        *self.soloist_settings.lock() = Some(settings.clone());
        Ok(connected)
    }

    pub async fn play_spotify_librespot(
        &self,
        session: Session,
        settings: &PlayerSettings,
        uri: &str,
        request: u64,
        position_ms: u64,
        crossfade_secs: Option<u8>,
    ) -> Result<()> {
        // Validate the URI before altering active/fading mixer state.
        librespot_core::SpotifyUri::from_uri(uri)
            .with_context(|| format!("invalid Spotify URI: {uri}"))?;
        let output = self.mixer_output().await?;
        self.close_soloist().await;
        let fade = crossfade_secs.unwrap_or(0);
        self.stop_fading_spotify();
        let generation = if fade > 0 {
            output.local.handoff_to_fading();
            self.fade_spotify();
            output.mixer.begin_crossfade(fade)
        } else {
            output.local.stop();
            output.mixer.begin_hard_cut()
        };
        output.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Spotify);
        let mut guard = self.spotify.lock();
        if let Some(sp) = guard.as_ref()
            && !sp.is_invalid()
            && sp.same_session(&session)
            && sp.normalization() == settings.normalization
        {
            return sp.load(uri, request, generation, position_ms);
        }
        let sp = SpotifyPlayback::new(
            session,
            settings,
            Arc::clone(&output.mixer),
            self.tx.clone(),
        );
        let result = sp.load(uri, request, generation, position_ms);
        let old = guard.replace(sp);
        drop(guard);
        drop(old);
        result
    }

    pub fn preload_spotify(&self, uri: &str) {
        if let Some(sp) = self.spotify.lock().as_ref()
            && !sp.is_invalid()
        {
            sp.preload(uri);
        }
    }

    pub async fn pause(&self) -> Result<()> {
        self.set_paused(true).await
    }

    pub async fn resume(&self) -> Result<()> {
        self.set_paused(false).await
    }

    async fn set_paused(&self, paused: bool) -> Result<()> {
        if *self.active_backend.lock() == Some(Backend::Spotify) {
            let soloist = self.soloist.lock().clone();
            if let Some(soloist) = soloist {
                return if paused {
                    soloist.pause().await
                } else {
                    soloist.resume().await
                };
            }
            if let Some(sp) = self.spotify.lock().as_ref() {
                if paused {
                    sp.pause();
                } else {
                    sp.play();
                }
            }
        }
        if let Some(output) = self.output.get() {
            output.mixer.set_paused(paused);
        }
        Ok(())
    }

    pub async fn stop(&self) {
        if let Some(output) = self.output.get() {
            output.local.stop();
            output.mixer.clear();
            output.mixer.set_paused(false);
        }
        self.stop_fading_spotify();
        self.stop_soloist().await;
        if let Some(sp) = self.spotify.lock().as_ref() {
            sp.stop();
        }
        *self.active_backend.lock() = None;
    }

    pub async fn seek(&self, position_ms: u64) -> Result<()> {
        self.stop_fading_spotify();
        let active = *self.active_backend.lock();
        match active {
            Some(Backend::Mpd) => self
                .output
                .get()
                .context("no local output")?
                .local
                .seek(position_ms),
            Some(Backend::Spotify) => {
                let soloist = self.soloist.lock().clone();
                if let Some(soloist) = soloist {
                    return soloist.seek(position_ms).await;
                }
                if let Some(sp) = self.spotify.lock().as_ref() {
                    let generation = self
                        .output
                        .get()
                        .context("no Spotify output")?
                        .mixer
                        .clear();
                    sp.seek(generation, position_ms);
                    return Ok(());
                }
                anyhow::bail!("Spotify player is not active")
            }
            None => anyhow::bail!("nothing is playing"),
        }
    }

    pub fn diagnostics(&self, fields: &mut Fields) {
        if let Some(output) = self.output.get() {
            fields.add("audio_backend", output.mixer.backend_name());
            fields.add("audio_device", output.mixer.device_label());
        } else {
            fields.add("audio_backend", "unopened");
            let dev = self.audio_device.lock().clone();
            fields.add("audio_device", dev.as_deref().unwrap_or("default"));
        }
        fields.add("crossfade_secs", self.crossfade());
        let spotify_backend = if let Some(soloist) = self.soloist.lock().as_ref() {
            if soloist.is_invalid() {
                "soloist_stopped"
            } else if soloist.logged_in() {
                "soloist"
            } else {
                "soloist_unpaired"
            }
        } else if self
            .spotify
            .lock()
            .as_ref()
            .is_some_and(|sp| !sp.is_invalid())
        {
            "librespot"
        } else if soloist::is_ready() {
            "soloist_ready"
        } else {
            "librespot_ready"
        };
        fields.add("spotify_playback", spotify_backend);
    }

    pub async fn shutdown(&self) {
        if let Some(output) = self.output.get() {
            output.local.stop();
            output.mixer.shutdown();
        }
        self.drop_librespot();
        self.close_soloist().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::sink::{ResamplerState, SAMPLE_RATE, SpotifySink};
    use librespot_playback::{audio_backend::Sink, convert::Converter, decoder::AudioPacket};
    use std::sync::atomic::AtomicU64;

    pub(super) fn write_test_wav(path: &std::path::Path, frames: usize, freq: f32) {
        let data_bytes = (frames * 4) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&2_u16.to_le_bytes());
        out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        out.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
        out.extend_from_slice(&4_u16.to_le_bytes());
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f32 / SAMPLE_RATE as f32;
            let s = ((t * freq * std::f32::consts::TAU).sin() * 12_000.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, out).unwrap();
    }

    impl AudioEngine {
        pub(crate) fn install_test_soloist(&self) -> Arc<SoloistPlayback> {
            let player = Arc::new(SoloistPlayback::test_player());
            *self.soloist.lock() = Some(player.clone());
            *self.soloist_settings.lock() = None;
            player
        }
    }

    #[tokio::test]
    async fn soloist_plays_without_opening_a_mixer_or_device() {
        let settings = PlayerSettings {
            backend: SpotifyBackend::Soloist,
            audio_device: Some("pipewire-only-test-device".into()),
            ..Default::default()
        };
        let audio = AudioEngine::open(
            settings.audio_device.as_deref(),
            false,
            mpsc::unbounded_channel().0,
        )
        .unwrap();
        let player = audio.install_test_soloist();
        audio
            .play_spotify_soloist(&settings, "spotify:track:one", 1, 0)
            .await
            .unwrap();
        assert!(!audio.supports_mixer_crossfade());
        assert!(audio.output.get().is_none());
        audio.shutdown().await;
        player.assert_shutdown();
        assert!(audio.output.get().is_none());
    }

    #[tokio::test]
    async fn rejected_soloist_stop_reaps_child_before_local_playback() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("local.wav");
        write_test_wav(&wav, 4410, 440.0);
        let audio = AudioEngine::open(None, true, mpsc::unbounded_channel().0).unwrap();
        let player = audio.install_test_soloist();
        audio
            .play_spotify_soloist(&PlayerSettings::default(), "spotify:track:one", 1, 0)
            .await
            .unwrap();
        audio
            .play_local(&format!("mpd:{}", wav.display()), 2, 0, None, None, None)
            .await
            .unwrap();
        player.assert_shutdown();
        assert!(audio.soloist.lock().is_none());
        assert_eq!(*audio.active_backend.lock(), Some(Backend::Mpd));
        audio.shutdown().await;
    }

    #[tokio::test]
    async fn local_wav_decodes_and_ends_cleanly_on_null_sink() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        write_test_wav(&wav, 4410, 440.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio.set_volume(75).await.unwrap();
        assert_eq!(audio.volume(), 75);
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, None, None)
            .await
            .unwrap();
        assert_eq!(audio.output.get().unwrap().mixer.volume(), 75);
        let mut saw_playing = false;
        let mut saw_ended = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !saw_ended {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let Ok(Some(update)) = tokio::time::timeout(remaining, rx.recv()).await {
                match update.event {
                    crate::playback::AudioEvent::State {
                        request: 1,
                        playing: true,
                        ..
                    } => saw_playing = true,
                    crate::playback::AudioEvent::Ended { request: 1 } => saw_ended = true,
                    other => panic!("unexpected event: {other:?}"),
                }
            }
        }
        assert!(saw_playing, "expected Playing state event");
        assert!(saw_ended, "expected Ended event");
        audio.shutdown().await;
    }

    #[tokio::test]
    async fn seeking_a_paused_local_track_applies_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("long.wav");
        write_test_wav(&wav, SAMPLE_RATE as usize * 4, 440.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, None, None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(u) = rx.recv().await {
                if matches!(
                    u.event,
                    crate::playback::AudioEvent::State { playing: true, .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        audio.pause().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        audio.seek(2000).await.unwrap();
        let got_seek = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(u) = rx.recv().await {
                if matches!(
                    u.event,
                    crate::playback::AudioEvent::Position {
                        request: 1,
                        position: 2000
                    }
                ) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(
            got_seek,
            "paused local track must respond to seek immediately"
        );
        audio.shutdown().await;
    }

    #[test]
    fn equal_power_crossfade_waits_for_incoming_audio_before_ramping() {
        let mixer = SharedMixer::new_manual();
        let gen1 = mixer.begin_hard_cut();
        assert!(mixer.push_f32(gen1, &vec![0.5_f32; SAMPLE_RATE as usize * 2]));
        let gen2 = mixer.begin_crossfade(1);
        // Simulate incoming track still buffering (0 samples pushed to gen2 yet).
        let mut buffering = vec![0.0_f32; 4000];
        mixer.pull_stereo_44100(&mut buffering);
        // Outgoing track stays at full +0.5 with no dip while waiting for incoming PCM.
        assert!(
            (buffering[buffering.len() - 2] - 0.5).abs() < 1e-4,
            "outgoing should not dip while incoming buffers, got {}",
            buffering[buffering.len() - 2]
        );

        // Now incoming audio arrives: top up gen1 within ring capacity and push gen2.
        assert!(mixer.push_f32(gen1, &vec![0.5_f32; 4000]));
        assert!(mixer.push_f32(gen2, &vec![-0.5_f32; SAMPLE_RATE as usize * 2 + 400]));
        let mut start = vec![0.0_f32; 200];
        mixer.pull_stereo_44100(&mut start);
        assert!(
            start[0] > 0.45,
            "fade should start smoothly from +0.5, got {}",
            start[0]
        );

        let mut rest = vec![0.0_f32; SAMPLE_RATE as usize * 2];
        mixer.pull_stereo_44100(&mut rest);
        assert!(
            (rest[rest.len() - 2] + 0.5).abs() < 0.05,
            "fade should finish at incoming -0.5, got {}",
            rest[rest.len() - 2]
        );
        assert!(!mixer.push_f32(gen1, &[0.5_f32; 4]));
    }

    #[test]
    fn spotify_sink_accepts_samples_after_clear_and_generation_update() {
        let mixer = SharedMixer::new_manual();
        let gen1 = mixer.begin_hard_cut();
        let sink_gen = Arc::new(AtomicU64::new(gen1));
        let mut sink = SpotifySink::new(Arc::clone(&mixer), Arc::clone(&sink_gen));
        let mut converter = Converter::new(None);
        sink.write(AudioPacket::Samples(vec![0.25_f64; 200]), &mut converter)
            .unwrap();
        assert!(mixer.buffered_ms() > 0);

        let gen2 = mixer.clear();
        assert_ne!(gen1, gen2);
        sink_gen.store(gen2, Ordering::Release);
        sink.write(AudioPacket::Samples(vec![0.75_f64; 200]), &mut converter)
            .unwrap();
        let mut out = vec![0.0_f32; 4];
        mixer.pull_stereo_44100(&mut out);
        assert!(
            (out[0] - 0.75).abs() < 1e-4,
            "post-seek sample got {}",
            out[0]
        );
    }

    #[test]
    fn resampler_48khz_pulls_in_one_batch_and_preserves_dc() {
        let mixer = SharedMixer::new_manual();
        let generation = mixer.begin_hard_cut();
        assert!(mixer.push_f32(generation, &vec![0.6_f32; 4096]));

        let mut resampler = ResamplerState::new(48_000);
        let mut out = Vec::new();
        resampler.fill_stereo(&mixer, 512, &mut out);
        assert_eq!(out.len(), 1024);
        for &s in &out[20..] {
            assert!((s - 0.6).abs() < 0.01, "expected ~0.6, got {s}");
        }
    }

    #[test]
    fn probe_local_track_reads_wav_duration_and_title() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("My Song.wav");
        write_test_wav(&wav, SAMPLE_RATE as usize * 2, 440.0);
        let info = probe_local_track(&wav).expect("WAV metadata probed");
        assert_eq!(info.name, "My Song");
        assert!((info.duration_ms as i64 - 2000).abs() <= 5);
    }

    #[test]
    fn input_sinc_resampler_handles_96khz_cleanly() {
        let mut resampler = resample::SincResampler::new();
        let mut out = Vec::new();
        let input = vec![0.4_f32; 4096];
        resampler.process_interleaved(&input, 2, 96_000, SAMPLE_RATE, 1.0, &mut out);
        assert!(!out.is_empty());
        for &s in &out[32..out.len() - 32] {
            assert!((s - 0.4).abs() < 0.01, "expected ~0.4, got {s}");
        }
    }

    #[tokio::test]
    async fn seeking_near_eof_while_draining_restarts_without_ending() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("short_drain.wav");
        // 600 ms fits entirely inside the 1.5 s ring, so the decoder enters wait_drained quickly.
        write_test_wav(&wav, (SAMPLE_RATE as usize * 6) / 10, 440.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, None, None)
            .await
            .unwrap();
        // Wait for Playing, then let the decoder hit EOF and enter wait_drained.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(u) = rx.recv().await {
                if matches!(
                    u.event,
                    crate::playback::AudioEvent::State { playing: true, .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        audio.seek(0).await.unwrap();

        let mut saw_seek = false;
        let mut saw_ended = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline && !saw_ended {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let Ok(Some(u)) = tokio::time::timeout(rem, rx.recv()).await {
                match u.event {
                    crate::playback::AudioEvent::Position {
                        request: 1,
                        position: 0,
                    } => saw_seek = true,
                    crate::playback::AudioEvent::Ended { request: 1 } => {
                        assert!(
                            saw_seek,
                            "track ended prematurely instead of restarting seek"
                        );
                        saw_ended = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(
            saw_seek,
            "expected Position(0) from seek during wait_drained"
        );
        assert!(
            saw_ended,
            "expected track to finish after restarted playback"
        );
        audio.shutdown().await;
    }

    #[tokio::test]
    async fn crossfade_end_to_end_between_two_real_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.wav");
        let second = dir.path().join("second.wav");
        write_test_wav(&first, SAMPLE_RATE as usize * 2, 330.0);
        write_test_wav(&second, SAMPLE_RATE as usize / 3, 660.0);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio
            .play_local(&format!("mpd:{}", first.display()), 1, 0, None, None, None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while let Some(u) = rx.recv().await {
                if matches!(
                    u.event,
                    crate::playback::AudioEvent::State {
                        request: 1,
                        playing: true,
                        ..
                    }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();

        // Crossfade into the second track over 1 second.
        audio
            .play_local(
                &format!("mpd:{}", second.display()),
                2,
                0,
                None,
                Some(1),
                None,
            )
            .await
            .unwrap();
        let mut req2_playing = false;
        let mut req2_ended = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline && !req2_ended {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let Ok(Some(u)) = tokio::time::timeout(rem, rx.recv()).await {
                match u.event {
                    crate::playback::AudioEvent::Ended { request: 1 } => {
                        panic!("outgoing crossfaded track must not emit Ended");
                    }
                    crate::playback::AudioEvent::State {
                        request: 2,
                        playing: true,
                        ..
                    } => req2_playing = true,
                    crate::playback::AudioEvent::Ended { request: 2 } => req2_ended = true,
                    crate::playback::AudioEvent::Error(e) => panic!("unexpected error: {e}"),
                    _ => {}
                }
            }
        }
        assert!(req2_playing, "expected incoming crossfade track to play");
        assert!(req2_ended, "expected incoming crossfade track to finish");
        audio.shutdown().await;
    }

    #[test]
    fn shared_mixer_drop_joins_driver_thread_cleanly() {
        let mixer = SharedMixer::open(None, true).unwrap();
        let generation = mixer.begin_hard_cut();
        assert!(mixer.push_f32(generation, &[0.1_f32; 256]));
        // Drop directly without calling shutdown(); must join cleanly without leaking.
        drop(mixer);
    }

    #[tokio::test]
    async fn http_stream_stop_cancels_cleanly_without_error() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("stream.wav");
        write_test_wav(&wav, SAMPLE_RATE as usize * 3, 440.0);
        let body = std::fs::read(&wav).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req);
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(hdr.as_bytes());
                for chunk in body.chunks(4096) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio
            .play_local(&format!("http://{addr}/live.wav"), 1, 0, None, None, None)
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while let Some(u) = rx.recv().await {
                if matches!(
                    u.event,
                    crate::playback::AudioEvent::State {
                        request: 1,
                        playing: true,
                        ..
                    }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        audio.stop().await;
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        while let Ok(u) = rx.try_recv() {
            assert!(
                !matches!(u.event, crate::playback::AudioEvent::Error(_)),
                "stopping HTTP stream must not emit an error: {:?}",
                u.event
            );
        }
        audio.shutdown().await;
        let _ = server.join();
    }
}
