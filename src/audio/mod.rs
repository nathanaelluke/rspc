//! Unified in-process audio engine for Spotify, local files, and HTTP streams.
mod local;
pub mod sink;
mod spotify;

use crate::{
    config::PlayerSettings,
    fields::Fields,
    playback::{AudioUpdate, Backend},
};
use anyhow::Result;
use librespot_core::session::Session;
use local::LocalPlayback;
use sink::SharedMixer;
use spotify::SpotifyPlayback;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};
use tokio::sync::mpsc;

pub struct AudioEngine {
    mixer: Arc<SharedMixer>,
    local: LocalPlayback,
    spotify: parking_lot::Mutex<Option<SpotifyPlayback>>,
    active_backend: parking_lot::Mutex<Option<Backend>>,
    crossfade_secs: AtomicU8,
    tx: mpsc::UnboundedSender<AudioUpdate>,
}

impl AudioEngine {
    pub fn open(
        audio_device: Option<&str>,
        force_null: bool,
        tx: mpsc::UnboundedSender<AudioUpdate>,
    ) -> Result<Arc<Self>> {
        let mixer = SharedMixer::open(audio_device, force_null)?;
        let local = LocalPlayback::new(Arc::clone(&mixer), tx.clone());
        Ok(Arc::new(Self {
            mixer,
            local,
            spotify: parking_lot::Mutex::new(None),
            active_backend: parking_lot::Mutex::new(None),
            crossfade_secs: AtomicU8::new(0),
            tx,
        }))
    }

    #[cfg(test)]
    pub fn volume(&self) -> u8 {
        self.mixer.volume()
    }

    pub fn set_volume(&self, value: u8) {
        self.mixer.set_volume(value);
    }

    pub fn crossfade(&self) -> u8 {
        self.crossfade_secs.load(Ordering::Relaxed)
    }

    pub fn set_crossfade(&self, seconds: u8) {
        self.crossfade_secs
            .store(seconds.min(crate::config::MAX_CROSSFADE), Ordering::Relaxed);
    }

    pub fn format(&self) -> String {
        match *self.active_backend.lock() {
            Some(Backend::Mpd) => self.local.format(),
            Some(Backend::Spotify) => "audio: 44100:f:2\n".into(),
            None => String::new(),
        }
    }

    pub fn play_local(
        &self,
        uri: &str,
        request: u64,
        position_ms: u64,
        music_dir: Option<PathBuf>,
        use_crossfade: bool,
    ) -> Result<()> {
        if let Some(sp) = self.spotify.lock().as_ref() {
            sp.stop();
        }
        let fade = if use_crossfade { self.crossfade() } else { 0 };
        let generation = self.mixer.begin_track(fade);
        self.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Mpd);
        self.local
            .load(uri, request, generation, position_ms, music_dir)
    }

    pub fn play_spotify(
        &self,
        session: Session,
        settings: &PlayerSettings,
        uri: &str,
        request: u64,
        position_ms: u64,
        use_crossfade: bool,
    ) -> Result<()> {
        self.local.stop();
        let fade = if use_crossfade { self.crossfade() } else { 0 };
        let generation = self.mixer.begin_track(fade);
        self.mixer.set_paused(false);
        *self.active_backend.lock() = Some(Backend::Spotify);
        let mut guard = self.spotify.lock();
        if guard.as_ref().is_none_or(SpotifyPlayback::is_invalid) {
            *guard = Some(SpotifyPlayback::new(
                session,
                settings,
                Arc::clone(&self.mixer),
                self.tx.clone(),
            ));
        }
        guard
            .as_ref()
            .expect("initialized above")
            .load(uri, request, generation, position_ms)
    }

    pub fn preload_spotify(&self, uri: &str) {
        if let Some(sp) = self.spotify.lock().as_ref()
            && !sp.is_invalid()
        {
            sp.preload(uri);
        }
    }

    pub fn pause(&self) {
        self.mixer.set_paused(true);
        if *self.active_backend.lock() == Some(Backend::Spotify)
            && let Some(sp) = self.spotify.lock().as_ref()
        {
            sp.pause();
        }
    }

    pub fn resume(&self) {
        self.mixer.set_paused(false);
        if *self.active_backend.lock() == Some(Backend::Spotify)
            && let Some(sp) = self.spotify.lock().as_ref()
        {
            sp.play();
        }
    }

    pub fn stop(&self) {
        self.local.stop();
        if let Some(sp) = self.spotify.lock().as_ref() {
            sp.stop();
        }
        self.mixer.clear();
        self.mixer.set_paused(false);
        *self.active_backend.lock() = None;
    }

    pub fn seek(&self, position_ms: u64) -> Result<()> {
        match *self.active_backend.lock() {
            Some(Backend::Mpd) => self.local.seek(position_ms),
            Some(Backend::Spotify) => {
                if let Some(sp) = self.spotify.lock().as_ref() {
                    self.mixer.clear();
                    sp.seek(position_ms);
                    return Ok(());
                }
                anyhow::bail!("Spotify player is not active")
            }
            None => anyhow::bail!("nothing is playing"),
        }
    }

    pub fn diagnostics(&self, fields: &mut Fields) {
        fields.add("audio_backend", self.mixer.backend_name());
        fields.add("audio_device", self.mixer.device_label());
        fields.add("crossfade_secs", self.crossfade());
        let sp_ready = self
            .spotify
            .lock()
            .as_ref()
            .is_some_and(|sp| !sp.is_invalid());
        fields.add("spotify_audio_ready", u8::from(sp_ready));
    }

    pub fn shutdown(&self) {
        self.local.stop();
        if let Some(sp) = self.spotify.lock().take() {
            sp.shutdown();
        }
        self.mixer.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_test_wav(path: &std::path::Path, frames: usize) {
        // Minimal 16-bit stereo 44.1 kHz PCM WAV file.
        let data_bytes = (frames * 4) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16_u32.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
        out.extend_from_slice(&2_u16.to_le_bytes()); // stereo
        out.extend_from_slice(&44_100_u32.to_le_bytes());
        out.extend_from_slice(&(44_100_u32 * 4).to_le_bytes());
        out.extend_from_slice(&4_u16.to_le_bytes());
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let s = ((i as f32 * 0.05).sin() * 8000.0) as i16;
            out.extend_from_slice(&s.to_le_bytes());
            out.extend_from_slice(&s.to_le_bytes());
        }
        std::fs::write(path, out).unwrap();
    }

    #[tokio::test]
    async fn local_wav_decodes_and_ends_cleanly_on_null_sink() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        // 100 ms WAV file.
        write_test_wav(&wav, 4410);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let audio = AudioEngine::open(None, true, tx).unwrap();
        audio.set_volume(75);
        assert_eq!(audio.volume(), 75);
        audio
            .play_local(&format!("mpd:{}", wav.display()), 1, 0, None, false)
            .unwrap();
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
        audio.shutdown();
    }
}
